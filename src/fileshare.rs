//! ホストのローカルファイルを参加者へ配信する。
//!
//! - ホスト: 同じ iroh の接続で、参加者が開いた双方向ストリームごとに
//!   「どのファイルの何バイト目から」という要求を受け、そのバイト列を返す
//! - 参加者: 127.0.0.1 に小さな HTTP サーバーを立て、mpv にはその URL を渡す。
//!   mpv（ffmpeg）の Range 要求をホストへの要求に変換して中継する。
//!   シークすると ffmpeg が新しい Range で要求し直すので、そのままシークもできる
//!
//! セキュリティ上の方針:
//! - ホストが出すのは「いま共有中のファイル」だけ。パスは受け取らず、epoch で指定させる
//! - 参加を受け付けた（Join 済みの）相手にだけ出す
//! - 参加者側の HTTP サーバーは 127.0.0.1 だけで待ち受け、推測できない秘密のパスを付ける
//!   （同じマシンの他のユーザーに使わせない）

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// 要求・応答のヘッダー行の上限
const MAX_HEAD: usize = 4096;
/// HTTP リクエストヘッダーの上限
const MAX_HTTP_HEAD: usize = 16 * 1024;
const COPY_BUF: usize = 256 * 1024;
/// 1 人の参加者が同時に開けるファイル要求の数（ホストの回線とファイルを独り占めさせない）。
/// mpv は普通 1 本ずつ、シーク直後に一瞬 2 本になる程度
const MAX_REQUESTS_PER_PEER: usize = 4;

// ─────────────────────────── ストリーム上のプロトコル ───────────────────────────

/// 参加者 → ホスト: ストリームの最初の 1 行
#[derive(Serialize, Deserialize, Debug)]
struct Request {
    /// どの動画か（Msg::Load の epoch）
    epoch: u64,
    start: u64,
    /// ここまで（含まない）。None なら最後まで
    end: Option<u64>,
}

/// ホスト → 参加者: 最初の 1 行。ok ならその後にバイト列が続く
#[derive(Serialize, Deserialize, Debug)]
struct Response {
    #[serde(default)]
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// `\n` までの 1 行を読む（長すぎたらエラー）
async fn read_line<R: AsyncBufReadExt + Unpin>(r: &mut R) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    (&mut *r).take(MAX_HEAD as u64 + 1).read_until(b'\n', &mut buf).await?;
    if buf.last() != Some(&b'\n') {
        bail!("bad header");
    }
    Ok(buf)
}

async fn write_json<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, v: &T) -> Result<()> {
    let mut line = serde_json::to_vec(v)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    Ok(())
}

// ─────────────────────────── ホスト側 ───────────────────────────

/// いま参加者に出しているファイル
#[derive(Debug, Clone)]
pub struct Offer {
    pub path: PathBuf,
    pub epoch: u64,
}

/// ホストの配信状態。Session が更新し、配信タスクが読む
#[derive(Default)]
pub struct ServeState {
    pub offer: Option<Offer>,
    /// 参加を受け付けた接続（PeerId）
    pub members: HashSet<u64>,
}

pub type Serve = Arc<Mutex<ServeState>>;

/// ホスト: 1 つの接続で、制御用ストリームの後に開かれるストリームをファイル要求として扱う
pub async fn serve_conn(conn: Connection, peer: u64, serve: Serve) {
    let limit = Arc::new(tokio::sync::Semaphore::new(MAX_REQUESTS_PER_PEER));
    while let Ok((send, recv)) = conn.accept_bi().await {
        // 上限に達していたら、どれかが終わるまで次の要求は待たせる
        let Ok(permit) = limit.clone().acquire_owned().await else { return };
        let serve = serve.clone();
        tokio::spawn(async move {
            let _ = serve_one(peer, send, recv, serve).await;
            drop(permit);
        });
    }
}

async fn serve_one(peer: u64, mut send: SendStream, recv: RecvStream, serve: Serve) -> Result<()> {
    let mut recv = BufReader::new(recv);
    let req: Request = match tokio::time::timeout(Duration::from_secs(10), read_line(&mut recv)).await {
        Ok(Ok(l)) => serde_json::from_slice(&l)?,
        _ => return Ok(()),
    };
    let _ = recv.into_inner().stop(0u32.into());

    let offer = {
        let s = serve.lock().unwrap();
        if !s.members.contains(&peer) {
            None
        } else {
            s.offer.clone()
        }
    };
    let refuse = |e: &str| Response { size: 0, error: Some(e.into()) };
    let Some(offer) = offer else {
        write_json(&mut send, &refuse("the host is not streaming a file")).await?;
        return Ok(send.finish()?);
    };
    if offer.epoch != req.epoch {
        write_json(&mut send, &refuse("the host has switched to another video")).await?;
        return Ok(send.finish()?);
    }
    let mut file = match tokio::fs::File::open(&offer.path).await {
        Ok(f) => f,
        Err(_) => {
            write_json(&mut send, &refuse("the host could not read the file")).await?;
            return Ok(send.finish()?);
        }
    };
    let size = file.metadata().await?.len();
    let start = req.start.min(size);
    let end = req.end.unwrap_or(size).clamp(start, size);
    write_json(&mut send, &Response { size, error: None }).await?;
    if end > start {
        file.seek(std::io::SeekFrom::Start(start)).await?;
        let mut body = BufReader::with_capacity(COPY_BUF, file.take(end - start));
        // 参加者がシークすると途中でストリームが止められる。そのときは書き込みエラーで終わる
        tokio::io::copy_buf(&mut body, &mut send).await?;
    }
    Ok(send.finish()?)
}

// ─────────────────────────── 参加者側 ───────────────────────────

/// ホストとの今の接続を返す（再接続で入れ替わるので、要求のたびに取り直す）
pub type HostConn = Arc<dyn Fn() -> Option<Connection> + Send + Sync>;

/// 参加者: mpv に渡す URL を受け付けるローカルの HTTP サーバー
pub struct Proxy {
    port: u16,
    secret: String,
}

impl Proxy {
    pub async fn start(host: HostConn) -> Result<Arc<Self>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.context("could not start the local file proxy")?;
        let port = listener.local_addr()?.port();
        // 推測できないパス（同じマシンの他のユーザーに使わせない）
        let secret = data_encoding::HEXLOWER.encode(&iroh::SecretKey::generate().to_bytes()[..16]);
        let prefix = format!("/{secret}/");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (host, prefix) = (host.clone(), prefix.clone());
                tokio::spawn(async move {
                    let _ = handle_http(tcp, &prefix, host).await;
                });
            }
        });
        Ok(Arc::new(Self { port, secret }))
    }

    /// mpv に渡す URL。末尾のファイル名は mpv の表示と形式の判定用
    pub fn url(&self, epoch: u64, name: &str) -> String {
        format!("http://127.0.0.1:{}/{}/{epoch}/{}", self.port, self.secret, percent_encode(name))
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// HTTP の Range ヘッダー（bytes=a- / bytes=a-b）。終わりは含まない値で返す
fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let r = v.trim().strip_prefix("bytes=")?;
    if r.contains(',') {
        return None; // 複数範囲は使われないので非対応
    }
    let (a, b) = r.split_once('-')?;
    let start = a.trim().parse().ok()?;
    let end = match b.trim() {
        "" => None,
        b => Some(b.parse::<u64>().ok()?.checked_add(1)?),
    };
    if end.is_some_and(|e| e <= start) {
        return None;
    }
    Some((start, end))
}

/// GET/HEAD と、パスの epoch、Range を取り出す
struct HttpReq {
    head: bool,
    epoch: u64,
    range: Option<(u64, Option<u64>)>,
}

fn parse_http(raw: &str, prefix: &str) -> Result<HttpReq, &'static str> {
    let mut lines = raw.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let head = match first.next() {
        Some("GET") => false,
        Some("HEAD") => true,
        _ => return Err("405 Method Not Allowed"),
    };
    let path = first.next().unwrap_or_default();
    let rest = path.strip_prefix(prefix).ok_or("404 Not Found")?;
    let epoch = rest.split('/').next().and_then(|e| e.parse().ok()).ok_or("404 Not Found")?;
    let mut range = None;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.trim().eq_ignore_ascii_case("range") {
                range = Some(parse_range(v).ok_or("416 Range Not Satisfiable")?);
            }
        }
    }
    Ok(HttpReq { head, epoch, range })
}

async fn http_error(tcp: &mut TcpStream, status: &str, msg: &str) -> Result<()> {
    let body = format!("{msg}\n");
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tcp.write_all(resp.as_bytes()).await?;
    Ok(())
}

/// mpv からの 1 つの HTTP 接続（1 リクエストで閉じる）
async fn handle_http(mut tcp: TcpStream, prefix: &str, host: HostConn) -> Result<()> {
    // リクエストヘッダーを読む
    let mut raw = Vec::new();
    let mut chunk = [0u8; 2048];
    let read_head = async {
        while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tcp.read(&mut chunk).await?;
            if n == 0 || raw.len() + n > MAX_HTTP_HEAD {
                bail!("bad request");
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(10), read_head).await.map_err(|_| anyhow!("timeout"))??;
    let req = match parse_http(&String::from_utf8_lossy(&raw), prefix) {
        Ok(r) => r,
        Err(status) => return http_error(&mut tcp, status, "bad request").await,
    };

    let Some(conn) = host() else {
        return http_error(&mut tcp, "503 Service Unavailable", "not connected to the host").await;
    };
    let (start, end) = req.range.unwrap_or((0, None));
    let opened = async {
        let (mut send, recv) = conn.open_bi().await?;
        // HEAD は中身を取らない
        let end = if req.head { Some(start) } else { end };
        write_json(&mut send, &Request { epoch: req.epoch, start, end }).await?;
        send.finish()?;
        let mut recv = BufReader::with_capacity(COPY_BUF, recv);
        let resp: Response = serde_json::from_slice(&read_line(&mut recv).await?)?;
        anyhow::Ok((recv, resp))
    };
    let (mut recv, resp) = match tokio::time::timeout(Duration::from_secs(20), opened).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return http_error(&mut tcp, "502 Bad Gateway", &format!("{e:#}")).await,
        Err(_) => return http_error(&mut tcp, "504 Gateway Timeout", "the host did not answer").await,
    };
    if let Some(e) = resp.error {
        return http_error(&mut tcp, "404 Not Found", &e).await;
    }

    let size = resp.size;
    if req.range.is_some() && start >= size && size > 0 {
        let _ = recv.get_mut().stop(0u32.into());
        let r = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        tcp.write_all(r.as_bytes()).await?;
        return Ok(());
    }
    let end = end.unwrap_or(size).min(size);
    let len = end.saturating_sub(start);
    let status = if req.range.is_some() {
        format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{size}", end.max(start + 1) - 1)
    } else {
        "200 OK".to_owned()
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\n\
         Content-Length: {len}\r\nConnection: close\r\n\r\n"
    );
    tcp.write_all(head.as_bytes()).await?;
    if req.head {
        return Ok(());
    }
    // mpv がシークなどで接続を閉じたら、ホストにも送るのをやめてもらう
    if tokio::io::copy_buf(&mut (&mut recv).take(len), &mut tcp).await.is_err() {
        let _ = recv.get_mut().stop(0u32.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-"), Some((0, None)));
        assert_eq!(parse_range(" bytes=10-19"), Some((10, Some(20))));
        assert_eq!(parse_range("bytes=-5"), None);
        assert_eq!(parse_range("bytes=5-4"), None);
        assert_eq!(parse_range("bytes=0-1,5-6"), None);
        assert_eq!(parse_range("items=0-1"), None);
    }

    #[test]
    fn http_requests() {
        let p = "/abc/";
        let r = parse_http("GET /abc/7/movie%20x.mkv HTTP/1.1\r\nRange: bytes=100-\r\n\r\n", p).unwrap();
        assert!(!r.head);
        assert_eq!(r.epoch, 7);
        assert_eq!(r.range, Some((100, None)));
        // 秘密のパスが違えば断る
        assert!(parse_http("GET /zzz/7/x HTTP/1.1\r\n\r\n", p).is_err());
        assert!(parse_http("POST /abc/7/x HTTP/1.1\r\n\r\n", p).is_err());
        assert!(parse_http("HEAD /abc/1/x HTTP/1.1\r\n\r\n", p).unwrap().head);
    }

    #[test]
    fn urls_are_encoded() {
        assert_eq!(percent_encode("ep 01/é.mkv"), "ep%2001%2F%C3%A9.mkv");
    }
}
