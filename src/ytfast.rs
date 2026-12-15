//! YouTube の再生開始を速くする。
//!
//! mpv の ytdl_hook は動画ごとに yt-dlp を起動し直し、毎回 JS チャレンジを
//! 一から解く（合計約 15 秒）。ここでは yt-dlp を読み込んだ Python を常駐させ、
//! JS チャレンジの要らないクライアントで解決し（約 2〜3 秒、だめなら既定のクライアントで約 9 秒）、
//! 開けることを確かめた URL を mpv に直接渡す。使えないとき・失敗したときは呼び出し側が ytdl_hook に任せる。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};

const SCRIPT: &str = include_str!("ytfast.py");

pub fn is_youtube(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let host = u.host_str().unwrap_or("").trim_start_matches("www.").trim_start_matches("m.");
    matches!(host, "youtube.com" | "music.youtube.com" | "youtu.be" | "youtube-nocookie.com")
}

/// 解決結果
#[derive(Debug, Deserialize)]
pub struct Resolved {
    pub title: String,
    pub video: String,
    pub audio: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub seconds: f64,
}

#[derive(Clone, Debug)]
enum State {
    Starting,
    Ready,
    Failed(String),
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// 常駐している解決ヘルパー
pub struct Resolver {
    tx: mpsc::UnboundedSender<String>,
    state: watch::Receiver<State>,
    pending: Pending,
    next_id: AtomicU64,
    _child: Mutex<Child>,
}

fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    // 旧名のころの版が作ったキャッシュを消すためのもの（新しくは作らない）なので旧名のまま
    base.join("mpvsync").join("yt-dlp")
}

/// プロセスで 1 つだけ共有するヘルパー。GUI は起動直後に作っておく（読み込みを先に済ませる）
static SHARED: Mutex<Option<Arc<Resolver>>> = Mutex::new(None);

/// 共有ヘルパーを返す。まだ無いか、終了していれば起動する。tokio のランタイム内で呼ぶこと
pub fn shared() -> Result<Arc<Resolver>> {
    let mut g = SHARED.lock().unwrap();
    if let Some(r) = g.as_ref().filter(|r| !matches!(*r.state.borrow(), State::Failed(_))) {
        return Ok(r.clone());
    }
    let r = Resolver::start()?;
    *g = Some(r.clone());
    Ok(r)
}

impl Resolver {
    /// ヘルパーを起動する（読み込みは裏で進む）。python3 が無ければ Err
    pub fn start() -> Result<Arc<Self>> {
        let dir = cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        let mut c = Command::new("python3");
        c.arg("-I").arg("-c").arg(SCRIPT).arg(&dir);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        #[cfg(target_os = "linux")]
        unsafe {
            c.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut child = c.spawn().context("could not start python3")?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() {
                    break;
                }
            }
        });

        let (state_tx, state) = watch::channel(State::Starting);
        let pending: Pending = Arc::default();
        {
            let pending = pending.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if let Some(ready) = v.get("ready").and_then(Value::as_bool) {
                        let _ = state_tx.send(if ready {
                            State::Ready
                        } else {
                            State::Failed(v["error"].as_str().unwrap_or("unknown error").to_owned())
                        });
                        continue;
                    }
                    let Some(id) = v.get("id").and_then(Value::as_u64) else { continue };
                    let Some(reply) = pending.lock().unwrap().remove(&id) else { continue };
                    let r = if v["ok"].as_bool() == Some(true) {
                        Ok(v)
                    } else {
                        Err(v["error"].as_str().unwrap_or("unknown error").to_owned())
                    };
                    let _ = reply.send(r);
                }
                // 終了した: 待っている依頼はすべて失敗にする
                let _ = state_tx.send(State::Failed("the helper exited".into()));
                pending.lock().unwrap().clear();
            });
        }
        Ok(Arc::new(Self { tx, state, pending, next_id: AtomicU64::new(1), _child: Mutex::new(child) }))
    }

    /// URL を解決する。format は yt-dlp の形式指定、cookies は --cookies-from-browser の値
    pub async fn resolve(&self, url: &str, format: &str, cookies: Option<&str>) -> Result<Resolved> {
        let v = self.request(json!({ "url": url, "format": format, "cookies_from_browser": cookies })).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// yt-dlp に専用の対応があるサイトか（何でも試す generic は含めない）
    pub async fn supports(&self, url: &str) -> Result<bool> {
        let v = self.request(json!({ "op": "supports", "url": url })).await?;
        v["supported"].as_bool().context("bad reply from the helper")
    }

    async fn request(&self, mut req: Value) -> Result<Value> {
        // 読み込み完了を待つ（たいてい起動直後に済んでいる）
        let mut state = self.state.clone();
        let ready = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match state.borrow_and_update().clone() {
                    State::Ready => return Ok(()),
                    State::Failed(e) => return Err(anyhow!(e)),
                    State::Starting => {}
                }
                if state.changed().await.is_err() {
                    return Err(anyhow!("the helper exited"));
                }
            }
        })
        .await;
        match ready {
            Ok(r) => r?,
            Err(_) => bail!("the helper did not start in time"),
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, reply_tx);
        req["id"] = id.into();
        self.tx.send(req.to_string()).map_err(|_| anyhow!("the helper exited"))?;
        match tokio::time::timeout(Duration::from_secs(60), reply_rx).await {
            Ok(Ok(r)) => r.map_err(|e| anyhow!(e)),
            Ok(Err(_)) => bail!("the helper exited"),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("timed out")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_youtube() {
        for u in [
            "https://www.youtube.com/watch?v=x",
            "https://youtu.be/x",
            "https://m.youtube.com/watch?v=x",
            "https://music.youtube.com/watch?v=x",
        ] {
            assert!(is_youtube(u), "{u}");
        }
        for u in ["https://notyoutube.com/x", "https://www.bilibili.com/video/BV1", "/home/a/youtube.com.mkv"] {
            assert!(!is_youtube(u), "{u}");
        }
    }

    /// 実際に YouTube へアクセスする（cargo test -- --ignored）
    #[tokio::test]
    #[ignore]
    async fn resolve_live() {
        let r = Resolver::start().unwrap();
        let v = r.resolve("https://www.youtube.com/watch?v=jNQXAC9IVRw", "bestvideo+bestaudio/best", None).await.unwrap();
        assert!(v.video.starts_with("https://"));
        assert!(!v.title.is_empty());
    }
}
