//! 同期再生のコア。CLI / GUI の両方から使う。
//!
//! 動画は各自が mpv(+yt-dlp) で直接再生し、ネットワークには
//! 再生/停止/シーク/速度/位置/チャットだけを流す。通信は iroh (QUIC, NAT越え+リレー)。
//! トポロジはホスト中心のスター型（ホストが中継・時刻基準・待ち合わせの判断）。
//!
//! フロントエンドとは [`Event`]（コア→UI）と [`Cmd`]（UI→コア）でやりとりする。
//! UI に出す文字列は英語で統一している（コメントは日本語）。
//!
//! セキュリティ上の方針:
//! - ネットワークから来た URL は http/https だけ開く（mpv の特殊なプロトコルを使わせない）
//! - ローカルファイルはパスを送らず、ファイル名とサイズだけ送る（受け手は自分のフォルダから探し、
//!   なければホストから配信してもらう。配信は fileshare.rs）
//! - 1 行の長さ・メッセージの頻度・名前やチャットの長さ・人数・送信待ちに上限をつける
//! - ホストから来た URL がローカルや LAN を指していたら、既定では開かない
//! - mpv の画面に出す文字列はプロパティ展開されないようにエスケープする

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Builder, Connection, ConnectionError, VarInt};
use iroh::{Endpoint, EndpointAddr, EndpointId, endpoint::presets};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::ytfast::{self, Resolver};
use crate::fileshare::{self, Offer, Proxy, Serve};
use crate::{bilibili, browser, room, scan};

/// 接続の識別子（旧名 mpvsync のまま）。互換性の確認は Join / Hello の `proto` で行う
/// （ここを変えると古い版とは「接続失敗」としか出なくなるので変えない）
const ALPN: &[u8] = b"mpvsync/0";
/// プロトコルのバージョン。メッセージの意味が変わったら上げる
const PROTO: u32 = 2;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// これ以上ずれたらシークで合わせる（秒）
const SEEK_THRESHOLD: f64 = 1.0;
/// これ以下のずれは無視（秒）
const DEADBAND: f64 = 0.08;
/// 再生速度補正の上限（±5%）
const MAX_SPEED_ADJ: f64 = 0.05;
/// 読み込み中の人をこれ以上は待たない
const BUFFER_WAIT_MAX: Duration = Duration::from_secs(30);
/// ホストからの Pong がこれだけ無ければ切れたとみなして再接続
const PONG_TIMEOUT: Duration = Duration::from_secs(10);
/// ホストがルームを閉じたときの QUIC クローズコード（参加者は再接続しない）
const CLOSE_ROOM_ENDED: u32 = 1;
/// 受信する 1 行（1 メッセージ）の上限
const MAX_LINE: usize = 64 * 1024;
const MAX_NAME: usize = 32;
const MAX_CHAT: usize = 500;
/// 1 人あたりのメッセージ頻度の上限（バースト / 毎秒）
const RATE_BURST: f64 = 30.0;
const RATE_PER_SEC: f64 = 10.0;
/// ルームの人数の上限（ホストを除く）。参加者一覧が 1 行の上限を超えないようにもする
const MAX_MEMBERS: usize = 50;
/// Join 前の接続も含めた、同時に受け付ける接続の上限
const MAX_CONNECTIONS: usize = MAX_MEMBERS * 2;
/// 接続してからこの時間内に参加しなければ切る（空き枠を埋められないように）
const JOIN_TIMEOUT: Duration = Duration::from_secs(15);
/// ブラウザで見つけた候補を開いてから、映像が出るのを待つ時間
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);
/// 1 つの接続の送信待ちの上限。受け取らない相手でメモリが増え続けないようにする
const SEND_QUEUE: usize = 4096;

// ─────────────────────────── フロントエンドとの境界 ───────────────────────────

/// セッションの設定（CLI の引数 / GUI の入力欄）
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Opts {
    /// チャットで表示する名前
    pub name: String,
    /// yt-dlp にブラウザの cookie を使わせる (firefox, chromium など)
    pub cookies_from_browser: Option<String>,
    /// bilibili の SESSDATA cookie（1080p 以上用）
    #[serde(skip)]
    pub sessdata: Option<String>,
    /// bilibili の CDN ホストを強制
    pub cdn: Option<String>,
    /// HTTP の Referer（参加者にも共有される）
    pub referer: Option<String>,
    /// mpv に渡す追加引数
    pub mpv_args: Vec<String>,
    /// 共有されたローカルファイルを探すフォルダ（既定のフォルダに加えて）
    pub media_dirs: Vec<String>,
    /// リレー経由だけで通信し、他の参加者に IP アドレスを見せない
    pub relay_only: bool,
    /// ホスト: 参加者にも動画の切り替えを許す
    pub allow_guest_load: bool,
    /// ホスト: 参加者が同じファイルを持っていなければ、ローカルファイルの中身を配信する
    pub stream_files: bool,
    /// ネットワークから来た、localhost や LAN（192.168.x.x など）を指す URL も開く
    pub allow_private_urls: bool,
    /// YouTube を常駐 yt-dlp で解決して速く再生を始める（失敗したら mpv の ytdl_hook に任せる）
    pub fast_youtube: bool,
    /// 他の方法で開けないページを、隠れた Chromium で開いて動画を探す
    pub browser: bool,
    /// そのブラウザのウィンドウを表示する（自分で再生ボタンを押す必要があるサイト用）
    pub show_browser: bool,
    /// 画質の上限（縦の画素数）。None なら最高画質。各自が自分の回線に合わせて選ぶ
    pub max_height: Option<u32>,
    /// mpv の端末出力を拾って Event::MpvLog に流す（GUI 用）
    #[serde(skip)]
    pub capture_mpv_log: bool,
}

/// コア → UI
#[derive(Clone, Debug)]
pub enum Event {
    /// 状況や警告のメッセージ
    Log(String),
    /// 誰かの操作や参加・退出（mpv の画面にも出している）
    Notice(String),
    /// mpv 自身の出力
    MpvLog(String),
    /// ホスト: 参加用のコード。direct は IP アドレス入りの長いチケット（DNS を使わない予備）
    Ticket { code: String, direct: String },
    /// 再生するもの（URL かファイル名）が決まった / 変わった
    Playing(String),
    Chat { name: String, text: String, mine: bool },
    /// 参加者の一覧（先頭がホスト）
    Members(Vec<String>),
    /// 1 秒ごとの再生状態
    Status(Status),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Status {
    pub loaded: bool,
    pub pos: f64,
    pub duration: Option<f64>,
    pub paused: bool,
    /// みんなで共有している再生速度（ずれ補正の分は含まない）
    pub speed: f64,
    /// 参加者側のみ（秒）
    pub rtt: f64,
    /// 自分を含む人数
    pub people: usize,
    /// 誰かの読み込みを待って止まっている
    pub waiting: bool,
    /// 参加者側: ホストとつながっているか（false なら再接続中）
    pub connected: bool,
    /// mpv のウィンドウを閉じている（ルームには残っている）
    pub player_closed: bool,
}

/// UI → コア
#[derive(Clone, Debug)]
pub enum Cmd {
    Chat(String),
    /// 動画を切り替える（参加者からはホストへの依頼になる）
    Load(String),
    /// 閉じた mpv をもう一度開いて、今の動画の続きから見る
    OpenPlayer,
    /// 表示名を変える（参加者はホストに頼む。重複すれば番号がつく）
    Rename(String),
    /// 画質の上限を変える。今の動画が yt-dlp などで開くものなら、その画質で読み込み直す
    SetQuality(Option<u32>),
    Quit,
}

/// イベントの送り先。UI ごとに表示方法を決める
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

fn log(ui: &Sink, s: impl Into<String>) {
    ui(Event::Log(s.into()));
}

pub fn fmt_time(t: f64) -> String {
    let t = t.max(0.0) as u64;
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// 制御文字を除き、長さを制限する（ネットワークから来た文字列用）
fn clean(s: &str, max_chars: usize) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

// ─────────────────────────── 再生するもの ───────────────────────────

/// 共有する「再生するもの」。ローカルファイルはパスを送らない
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Source {
    Url {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        referer: Option<String>,
    },
    /// 各自が自分のフォルダから同じ名前のファイルを探す。
    /// stream ならホストが中身を配信している（見つからない人はそれを再生する）
    File {
        name: String,
        size: u64,
        #[serde(default)]
        stream: bool,
    },
}

impl Source {
    fn label(&self) -> String {
        match self {
            Source::Url { url, .. } => clean(url, 300),
            Source::File { name, stream: false, .. } => format!("{} (local file)", clean(name, 200)),
            Source::File { name, stream: true, .. } => format!("{} (local file, streamed by the host)", clean(name, 200)),
        }
    }

    /// ネットワークから来たものを開いてよいか。allow_private でなければ、
    /// 自分の PC や LAN の中を指す URL は開かない（他人に家の中の機器へアクセスさせない）
    fn check_remote(&self, allow_private: bool) -> Result<()> {
        match self {
            Source::Url { url, .. } => {
                let u = reqwest::Url::parse(url).context("invalid URL")?;
                if !matches!(u.scheme(), "http" | "https") {
                    bail!("refusing to open a non-http(s) URL from the network: {}", clean(url, 100));
                }
                if !allow_private && is_private_url(&u) {
                    bail!(
                        "refusing to open a link to a local or LAN address from the network: {} \
                         (allow it with --allow-private-urls / \"Allow LAN links\")",
                        clean(url, 100)
                    );
                }
            }
            Source::File { name, .. } => {
                if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
                    bail!("invalid file name from the network");
                }
            }
        }
        Ok(())
    }
}

/// URL が自分の PC・LAN・VPN の中を指しているか（IP アドレスの直書きとローカル用のドメイン名）。
/// 普通のドメイン名が内部の IP に解決される場合（DNS リバインディング）までは防げない
fn is_private_url(u: &reqwest::Url) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    fn v4(ip: Ipv4Addr) -> bool {
        let [a, b, ..] = ip.octets();
        ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_broadcast()
            || (a == 100 && (64..128).contains(&b)) // CGNAT・Tailscale
    }
    // http(s) の URL は解析時に IP の変な書き方（0x7f000001 など）も 127.0.0.1 に正規化される
    let Some(host) = u.host_str() else { return true };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => v4(ip),
        Ok(IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(m) => v4(m),
            None => {
                let s = ip.segments()[0];
                ip.is_loopback() || ip.is_unspecified() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
            }
        },
        Err(_) => {
            let d = host.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || [".localhost", ".local", ".lan", ".home.arpa", ".internal"].iter().any(|s| d.ends_with(s))
        }
    }
}

/// 自分が指定した文字列を Source にする。ローカルファイルなら本当のパスも返す
fn local_source(input: &str, referer: Option<String>) -> (Source, Option<PathBuf>) {
    let s = input.trim();
    let p = Path::new(s.strip_prefix("file://").unwrap_or(s));
    if !s.contains("://") || s.starts_with("file://") {
        if let Ok(meta) = std::fs::metadata(p) {
            if meta.is_file() {
                let path = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                return (Source::File { name, size: meta.len(), stream: false }, Some(path));
            }
        }
    }
    (Source::Url { url: s.to_owned(), referer }, None)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// 共有されたファイルを探すフォルダ
fn media_dirs(opts: &Opts) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = opts
        .media_dirs
        .iter()
        .map(|d| match (d.strip_prefix("~/"), home()) {
            (Some(rest), Some(h)) => h.join(rest),
            _ => PathBuf::from(d),
        })
        .collect();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    if let Some(h) = home() {
        for d in ["Videos", "Movies", "Downloads", "Desktop"] {
            dirs.push(h.join(d));
        }
    }
    dirs
}

/// フォルダを浅く（3 階層まで）探して、名前が同じファイルを見つける。サイズが同じものを優先
fn find_file(dirs: &[PathBuf], name: &str, size: u64) -> Option<(PathBuf, bool)> {
    let mut by_name = None;
    let mut budget = 20_000usize;
    let mut stack: Vec<(PathBuf, usize)> = dirs.iter().rev().map(|d| (d.clone(), 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            budget = budget.checked_sub(1)?;
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() && depth < 3 && !e.file_name().to_string_lossy().starts_with('.') {
                stack.push((e.path(), depth + 1));
            } else if ft.is_file() && e.file_name() == name {
                if e.metadata().is_ok_and(|m| m.len() == size) {
                    return Some((e.path(), true));
                }
                by_name.get_or_insert((e.path(), false));
            }
        }
    }
    by_name
}

// ─────────────────────────── プロトコル ───────────────────────────

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Msg {
    /// 参加者→ホスト: 最初に送る自己紹介
    Join { proto: u32, version: String, name: String },
    /// ホスト→参加者: 参加を受け付けた。いま再生しているもの
    Hello {
        /// 旧版のホストは送ってこない（0 になる）
        #[serde(default)]
        proto: u32,
        #[serde(default)]
        version: String,
        /// 旧版にはない（バージョン違いとして扱う）
        #[serde(default)]
        source: Option<Source>,
        /// 動画を切り替えるたびに増える番号
        #[serde(default)]
        epoch: u64,
        /// ホストが決めた表示名（重複したら番号がつく）
        #[serde(default)]
        you: String,
    },
    /// ホスト→参加者: 参加を断る
    Reject { reason: String },
    /// ホスト→参加者: お知らせ（依頼を断ったときなど）
    Info { text: String },
    /// ホスト→全員: 参加者の一覧（先頭がホスト）
    Members { names: Vec<String> },
    /// 動画の切り替え。参加者→ホストは依頼（epoch は無視される）
    Load {
        source: Source,
        epoch: u64,
        #[serde(default)]
        by: String,
    },
    /// 一時停止/再開（そのときの位置つき）
    Pause {
        paused: bool,
        pos: f64,
        #[serde(default)]
        by: String,
    },
    Seek {
        pos: f64,
        #[serde(default)]
        by: String,
    },
    /// 共有の再生速度
    Speed {
        speed: f64,
        #[serde(default)]
        by: String,
    },
    /// ホストの定期ハートビート（時刻基準）
    Sync {
        pos: f64,
        paused: bool,
        speed: f64,
        epoch: u64,
        /// ホストが今の動画を読み込み済みか（false なら pos は使えない）
        ready: bool,
        /// 読み込みを待っている人の名前（空でなければ全員止まる）
        wait: Vec<String>,
    },
    /// 参加者→ホスト: 自分が読み込み中か
    Buffering { on: bool },
    /// 参加者→ホスト: 表示名を変えたい（旧版のホストは知らないメッセージとして無視する）
    Rename { name: String },
    /// ホスト→参加者: 変更後の表示名（重複していれば番号つき）
    Renamed { you: String },
    Chat { name: String, text: String },
    /// 参加者が RTT を測るため / 生存確認
    Ping { t: u64 },
    Pong { t: u64 },
}

fn debug() -> bool {
    std::env::var_os("SAMMEN_DEBUG").or_else(|| std::env::var_os("MPVSYNC_DEBUG")).is_some()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

// ───────────────────────────── mpv ─────────────────────────────

#[derive(Debug)]
enum MpvEv {
    Pause(bool),
    Time(f64),
    Duration(f64),
    Speed(f64),
    /// キャッシュ不足で止まっている（paused-for-cache）
    CacheWait(bool),
    FileLoaded,
    /// シーク開始
    SeekStart,
    /// シーク等の後に再生が再開した
    Restart,
    /// Restart 後に問い合わせた位置
    SeekDone(f64),
    /// ファイルを開けなかった
    LoadFailed(String),
    /// 映像・音声が実際にデコードできているか
    HasVideo(bool),
    HasAudio(bool),
    /// 終わりまで来て止まった
    Eof(bool),
    Quit,
}

const REQ_SEEK_POS: u64 = 42;

#[derive(Clone)]
struct Mpv {
    tx: UnboundedSender<String>,
}

impl Mpv {
    /// mpv を閉じている間の代わり（送ったコマンドは捨てられる）
    fn closed() -> Self {
        Self { tx: mpsc::unbounded_channel().0 }
    }
    fn cmd(&self, v: Value) {
        let _ = self.tx.send(json!({ "command": v }).to_string());
    }
    fn cmd_req(&self, v: Value, id: u64) {
        let _ = self.tx.send(json!({ "command": v, "request_id": id }).to_string());
    }
    fn set_pause(&self, p: bool) {
        self.cmd(json!(["set_property", "pause", p]));
    }
    fn seek(&self, pos: f64) {
        self.cmd(json!(["seek", pos, "absolute"]));
    }
    fn set_speed(&self, s: f64) {
        self.cmd(json!(["set_property", "speed", s]));
    }
    /// show-text は ${...} を展開するので、$ を $$ にして文字どおり表示する
    fn osd(&self, text: &str) {
        self.cmd(json!(["show-text", text.replace('$', "$$"), 4000]));
    }
    /// ファイル単位のオプションつきで開く（次のファイルでは元に戻る）
    fn load(&self, m: &Media) {
        self.cmd(json!({
            "name": "loadfile",
            "url": m.target,
            "flags": "replace",
            "options": m.options,
        }));
    }
}

// 注意: ファイル単位で "ytdl": "no" を渡してはいけない。mpv は ytdl オプションが変わると
// ytdl_hook スクリプトを読み込み直し、次のファイル（YouTube など）の時点で間に合わず
// 「unrecognized file format」で失敗する。直リンクは ytdl_hook が最初に手を出す対象
// （youtube.com など）ではないので、指定しなくてもそのまま開かれる
/// mpv に渡す直前の形（bilibili は CDN の直リンクに解決済み）
#[derive(Debug)]
struct Media {
    target: String,
    options: Map<String, Value>,
    /// YouTube の常駐ヘルパーで解決した直リンク（開けなければ mpv の yt-dlp でやり直す）
    via_ytfast: bool,
    /// 開いているブラウザを通して再生する（再生が終わるまで閉じてはいけない）
    via_browser: bool,
}

/// URL を mpv で開ける形にする。bilibili の解決があるので時間がかかることがある
async fn prepare_url(
    url: &str,
    referer: Option<&str>,
    opts: &Opts,
    ui: &Sink,
    yt: Option<&Resolver>,
) -> Result<Media> {
    if let Some(yt) = yt.filter(|_| ytfast::is_youtube(url)) {
        match prepare_youtube(yt, url, referer, opts).await {
            Ok((m, msg)) => {
                log(ui, msg);
                return Ok(m);
            }
            Err(e) => log(ui, format!("[youtube] fast start unavailable ({e:#}); using mpv's yt-dlp")),
        }
    }
    let mut o = Map::new();
    let mut set = |k: &str, v: &str| {
        o.insert(k.into(), Value::String(v.into()));
    };
    // bilibili は yt-dlp だと 412 で弾かれるので、自前で CDN の直リンクに解決する
    if bilibili::is_bilibili(url) {
        let b = bilibili::resolve(url, opts.sessdata.as_deref(), opts.cdn.as_deref())
            .await
            .context("could not get the bilibili stream URL")?;
        log(ui, format!("[bilibili] {}", b.info));
        set("referrer", bilibili::REFERER);
        set("user-agent", bilibili::UA);
        set("force-media-title", &b.title);
        // 切断時に再接続（外部音声ファイルにも効く）
        set("stream-lavf-o", "reconnect=1,reconnect_streamed=1,reconnect_delay_max=5");
        // 小さい音声ストリームを早めにバッファしておく
        set("cache", "yes");
        set("demuxer-max-bytes", "200MiB");
        if let Some(a) = &b.audio {
            set("audio-files-append", a);
        }
        return Ok(Media { target: b.video, options: o, via_ytfast: false, via_browser: false });
    }
    if let Some(r) = referer {
        set("referrer", r);
        set("ytdl-raw-options-append", &format!("referer={r}"));
    }
    // mpv の yt-dlp で開く場合も同じ画質上限にする
    if opts.max_height.is_some() {
        set("ytdl-format", &ytdl_format(opts));
    }
    Ok(Media { target: url.to_owned(), options: o, via_ytfast: false, via_browser: false })
}

/// mpv のキー・値リストの値。カンマなどが入っていても 1 つの値になるように長さを付ける
fn kv(key: &str, value: &str) -> String {
    format!("{key}=%{}%{value}", value.len())
}

/// ブラウザで見つけた候補を mpv に渡す形にする
fn browser_media(p: &browser::Plan, title: &str, cookies: &Path) -> Media {
    use browser::Mode;
    let mut o = Map::new();
    let mut set = |k: &str, v: &str| {
        o.insert(k.into(), Value::String(v.into()));
    };
    let title = clean(title, 300);
    if !title.is_empty() {
        set("force-media-title", &title);
    }
    // HLS のセグメントが .jpg などの名前でも開けるように、ffmpeg の拡張子の検査を切る
    set("demuxer-lavf-o", "extension_picky=0,allowed_segment_extensions=ALL");
    if let Some(b) = &p.hls_bitrate {
        set("hls-bitrate", b);
    }
    if let Some(a) = &p.audio {
        set("audio-files-append", a);
    }
    if p.mode != Mode::Browser {
        // ブラウザが実際に送った値を使う
        let cookies = cookies.to_string_lossy();
        set("referrer", &p.referer);
        set("user-agent", &p.user_agent);
        set("cookies", "yes");
        set("cookies-file", &cookies);
        if let Some(origin) = &p.origin {
            set("http-header-fields", &format!("Origin: {origin}"));
        }
        if p.mode == Mode::Direct {
            // 開けなかったときに ytdl_hook が横から拾うと、中身のないものが「開けた」ことになり、
            // 次の候補へ進めない（照合されるのは https:// を除いた URL）。ytdl=no は使えない（上の注意）ので、このホストだけ対象から外す
            if let Some(host) = reqwest::Url::parse(&p.video).ok().as_ref().and_then(|u| u.host_str()) {
                let pattern: String = host
                    .chars()
                    .flat_map(|c| (!c.is_ascii_alphanumeric()).then_some('%').into_iter().chain([c]))
                    .collect();
                set("script-opts-append", &format!("ytdl_hook-exclude=^{pattern}"));
            }
        }
        if p.mode == Mode::Ytdl {
            let mut raw = vec![kv("cookies", &cookies), kv("referer", &p.referer), kv("user-agent", &p.user_agent)];
            if let Some(origin) = &p.origin {
                raw.push(kv("add-header", &format!("Origin:{origin}")));
            }
            set("ytdl-raw-options", &raw.join(","));
        }
    }
    // ytdl:// を付けると、mpv が自分で開こうとせず最初から yt-dlp に渡す
    let target = if p.mode == Mode::Ytdl { format!("ytdl://{}", p.video) } else { p.video.clone() };
    Media { target, options: o, via_ytfast: false, via_browser: p.mode == Mode::Browser }
}

/// 候補の説明（ログ用）
fn plan_label(p: &browser::Plan) -> String {
    let how = match p.mode {
        browser::Mode::Direct => "",
        browser::Mode::Browser => ", through the browser",
        browser::Mode::Ytdl => ", through yt-dlp",
    };
    format!("{}{how}", p.desc)
}

/// 先にブラウザで探すべきページか。yt-dlp に専用の対応がないサイトでは、yt-dlp や HTML の検索が
/// 広告などの別の動画を拾って「開けた」ことになりやすいので、実際の通信を見る方が確か
async fn wants_browser_first(url: &str, referer: Option<&str>) -> bool {
    if ytfast::is_youtube(url) || bilibili::is_bilibili(url) || !scan::is_page(url, referer).await {
        return false;
    }
    let Ok(yt) = ytfast::shared() else { return false };
    matches!(yt.supports(url).await, Ok(false))
}

/// 選べる画質の上限
pub const QUALITIES: &[u32] = &[2160, 1440, 1080, 720, 480, 360];

/// yt-dlp の形式指定。--ytdl-format を自分で渡していればそれを優先する
fn ytdl_format(opts: &Opts) -> String {
    if let Some(f) = opts.mpv_args.iter().rev().find_map(|a| a.strip_prefix("--ytdl-format=")) {
        return f.to_owned();
    }
    match opts.max_height {
        // 上限以下が無い動画でも再生できるよう、最後に best を残す
        Some(h) => format!("bestvideo[height<={h}]+bestaudio/best[height<={h}]/best"),
        None => "bestvideo+bestaudio/best".to_owned(),
    }
}

/// YouTube を常駐ヘルパーで解決し、直接 URL で mpv に渡す形にする
async fn prepare_youtube(yt: &Resolver, url: &str, referer: Option<&str>, opts: &Opts) -> Result<(Media, String)> {
    // 自分で yt-dlp のオプションを渡している人の設定は、ytdl_hook でないと反映できない
    if opts.mpv_args.iter().any(|a| a.starts_with("--ytdl-raw-options")) {
        bail!("custom --ytdl-raw-options are set");
    }
    let r = yt.resolve(url, &ytdl_format(opts), opts.cookies_from_browser.as_deref()).await?;
    // mpv には https の直リンクだけを渡す（file:// や mpv 独自のプロトコルを開かせない）
    let https = |u: &str| reqwest::Url::parse(u).is_ok_and(|u| u.scheme() == "https");
    if !https(&r.video) || r.audio.as_deref().is_some_and(|a| !https(a)) {
        bail!("unexpected stream URL");
    }
    let mut o = Map::new();
    let mut set = |k: &str, v: &str| {
        o.insert(k.into(), Value::String(v.into()));
    };
    set("force-media-title", &clean(&r.title, 300));
    if let Some(a) = &r.audio {
        set("audio-files-append", a);
    }
    if let Some(ua) = r.headers.get("User-Agent") {
        set("user-agent", ua);
    }
    // 速いクライアント（visionos など）の直リンクは、終わりを指定しない Range（bytes=0-）を
    // 403 で断る。mpv に 10 MB ずつ区切って取らせる（yt-dlp も同じ大きさで区切っている）
    set("curl-max-request-size", "10MiB");
    if let Some(rf) = referer {
        set("referrer", rf);
    }
    let msg = format!("[youtube] ready in {:.1}s ({})", r.seconds, r.format);
    Ok((Media { target: r.video, options: o, via_ytfast: true, via_browser: false }, msg))
}

/// ホストが配信しているファイルを、参加者のローカル HTTP サーバー経由で開く
fn streamed(proxy: &Proxy, epoch: u64, name: &str) -> Media {
    let mut o = Map::new();
    let mut set = |k: &str, v: &str| {
        o.insert(k.into(), Value::String(v.into()));
    };
    set("force-media-title", &clean(name, 300));
    // ホストとの接続が切れても、つながり直したら続きから読む
    set("stream-lavf-o", "reconnect=1,reconnect_streamed=1,reconnect_on_http_error=5xx,reconnect_delay_max=5");
    set("cache", "yes");
    Media { target: proxy.url(epoch, name), options: o, via_ytfast: false, via_browser: false }
}

/// Source を mpv で開ける形にする。local は自分が指定したファイルの本当のパス。
/// proxy は参加者がホストの配信を受けるためのもの（epoch はどの動画か）
async fn prepare(
    source: Source,
    local: Option<PathBuf>,
    opts: Opts,
    ui: Sink,
    yt: Option<Arc<Resolver>>,
    proxy: Option<(Arc<Proxy>, u64)>,
) -> Result<Media> {
    match source {
        Source::Url { url, referer } => prepare_url(&url, referer.as_deref(), &opts, &ui, yt.as_deref()).await,
        Source::File { name, size, stream } => {
            let proxy = proxy.filter(|_| stream);
            let path = match local {
                Some(p) => p,
                None => {
                    let dirs = media_dirs(&opts);
                    let n = name.clone();
                    let found = tokio::task::spawn_blocking(move || find_file(&dirs, &n, size)).await?;
                    match (found, proxy) {
                        (Some((p, true)), _) => p,
                        (Some((p, false)), Some((proxy, epoch))) => {
                            log(&ui, format!("{} differs from the host's copy; streaming it from the host", p.display()));
                            return Ok(streamed(&proxy, epoch, &name));
                        }
                        (None, Some((proxy, epoch))) => {
                            log(&ui, "You don't have this file; streaming it from the host");
                            return Ok(streamed(&proxy, epoch, &name));
                        }
                        (Some((p, false)), None) => {
                            log(&ui, format!("[warn] found {} but its size differs from the host's copy", p.display()));
                            p
                        }
                        (None, None) => bail!(
                            "\"{}\" was not found and the host is not streaming it. Put the same file in \
                             ~/Videos or ~/Downloads, or add its folder under Media folders (--media-dir)",
                            clean(&name, 200)
                        ),
                    }
                }
            };
            log(&ui, format!("Playing local file {}", path.display()));
            Ok(Media { target: path.to_string_lossy().into_owned(), options: Map::new(), via_ytfast: false, via_browser: false })
        }
    }
}

/// 終了時に IPC ソケットを消す
struct SockGuard(PathBuf);

impl Drop for SockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// IPC ソケットの置き場所。/tmp は他のユーザーも書けるので、自分専用の XDG_RUNTIME_DIR を優先する
fn sock_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    // 強制終了などで残った、もう動いていないプロセスのソケットを片付ける
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // 旧名（mpvsync-）のころのものも
            let pid = name
                .strip_prefix("sammen-")
                .or_else(|| name.strip_prefix("mpvsync-"))
                .and_then(|r| r.strip_suffix(".sock"));
            if pid.is_some_and(|p| p.parse::<u32>().is_ok() && !Path::new("/proc").join(p).exists()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    dir.join(format!("sammen-{}.sock", std::process::id()))
}

/// mpv を（ファイルなしで）起動して IPC につなぐ
async fn spawn_mpv(opts: &Opts, ui: &Sink) -> Result<(Mpv, UnboundedReceiver<MpvEv>, Child, SockGuard)> {
    let sock = sock_path();
    let _ = std::fs::remove_file(&sock);
    let guard = SockGuard(sock.clone());

    let mut c = Command::new("mpv");
    c.arg(format!("--input-ipc-server={}", sock.display()))
        .arg("--force-window=yes")
        .arg("--keep-open=yes")
        .arg("--pause")
        .arg("--idle=yes")
        .arg("--title=sammen - ${media-title}");
    if let Some(b) = &opts.cookies_from_browser {
        c.arg(format!("--ytdl-raw-options-append=cookies-from-browser={b}"));
    }
    if opts.capture_mpv_log {
        // mpv は状況によって stdout と stderr のどちらにもメッセージを出す
        c.arg("--quiet").arg("--msg-color=no").stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    c.args(&opts.mpv_args);
    // 端末のキー入力はチャット用なので mpv には渡さない
    c.stdin(Stdio::null());
    c.kill_on_drop(true);
    // GUI が強制終了されても mpv が残らないように、親が死んだら mpv も終わらせる
    #[cfg(target_os = "linux")]
    unsafe {
        c.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = c.spawn().context("could not start mpv (install mpv and yt-dlp)")?;

    if let Some(out) = child.stdout.take() {
        forward_mpv_log(out, ui.clone());
    }
    if let Some(err) = child.stderr.take() {
        forward_mpv_log(err, ui.clone());
    }

    // ソケットができるまで待つ
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(&sock).await {
            stream = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stream = stream.ok_or_else(|| anyhow!("could not connect to mpv's IPC socket"))?;
    let (rd, mut wr) = stream.into_split();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(line) = cmd_rx.recv().await {
            if wr.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                break;
            }
        }
    });

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let ev = match v.get("event").and_then(Value::as_str) {
                Some("property-change") => match (v["name"].as_str(), &v["data"]) {
                    (Some("pause"), Value::Bool(b)) => Some(MpvEv::Pause(*b)),
                    (Some("paused-for-cache"), Value::Bool(b)) => Some(MpvEv::CacheWait(*b)),
                    (Some("playback-time"), d) => d.as_f64().map(MpvEv::Time),
                    (Some("duration"), d) => d.as_f64().map(MpvEv::Duration),
                    (Some("speed"), d) => d.as_f64().map(MpvEv::Speed),
                    (Some("video-params/w"), d) => Some(MpvEv::HasVideo(d.is_number())),
                    (Some("audio-params/samplerate"), d) => Some(MpvEv::HasAudio(d.is_number())),
                    (Some("eof-reached"), d) => Some(MpvEv::Eof(d.as_bool() == Some(true))),
                    _ => None,
                },
                Some("file-loaded") => Some(MpvEv::FileLoaded),
                Some("seek") => Some(MpvEv::SeekStart),
                Some("playback-restart") => Some(MpvEv::Restart),
                Some("end-file") if v["reason"].as_str() == Some("error") => Some(MpvEv::LoadFailed(
                    v["file_error"].as_str().unwrap_or("unknown").to_owned(),
                )),
                Some("shutdown") => Some(MpvEv::Quit),
                Some(_) => None,
                None if v["request_id"].as_u64() == Some(REQ_SEEK_POS) => {
                    v["data"].as_f64().map(MpvEv::SeekDone)
                }
                None => None,
            };
            if let Some(ev) = ev {
                if ev_tx.send(ev).is_err() {
                    break;
                }
            }
        }
        let _ = ev_tx.send(MpvEv::Quit);
    });

    let mpv = Mpv { tx: cmd_tx };
    mpv.cmd(json!(["observe_property", 1, "pause"]));
    mpv.cmd(json!(["observe_property", 2, "playback-time"]));
    mpv.cmd(json!(["observe_property", 3, "duration"]));
    mpv.cmd(json!(["observe_property", 4, "speed"]));
    mpv.cmd(json!(["observe_property", 5, "paused-for-cache"]));
    mpv.cmd(json!(["observe_property", 6, "video-params/w"]));
    mpv.cmd(json!(["observe_property", 7, "audio-params/samplerate"]));
    mpv.cmd(json!(["observe_property", 8, "eof-reached"]));
    Ok((mpv, ev_rx, child, guard))
}

/// mpv の端末出力を 1 行ずつ UI へ流す
fn forward_mpv_log(r: impl AsyncRead + Unpin + Send + 'static, ui: Sink) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            let l = l.trim();
            if !l.is_empty() {
                ui(Event::MpvLog(l.to_owned()));
            }
        }
    });
}

// ─────────────────────────── ネットワーク ───────────────────────────

type PeerId = u64;
const HOST_PEER: PeerId = 0;

#[derive(Debug)]
enum NetEv {
    Msg(PeerId, Msg),
    /// 接続が切れた。ended はホストがルームを閉じたとき
    Left { id: PeerId, ended: bool },
}

struct Peer {
    tx: mpsc::Sender<Msg>,
    conn: Connection,
    /// 同じ PeerId に別の接続が入ったときに、古い接続の後始末と区別する
    generation: u64,
}

#[derive(Clone, Default)]
struct Peers(Arc<Mutex<HashMap<PeerId, Peer>>>);

impl Peers {
    fn send(&self, id: PeerId, m: Msg) {
        if let Some(p) = self.0.lock().unwrap().get(&id) {
            p.push(m);
        }
    }
    fn broadcast_except(&self, except: Option<PeerId>, m: &Msg) {
        for (id, p) in self.0.lock().unwrap().iter() {
            if Some(*id) != except {
                p.push(m.clone());
            }
        }
    }
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn remote(&self, id: PeerId) -> Option<EndpointId> {
        self.0.lock().unwrap().get(&id).map(|p| p.conn.remote_id())
    }
    /// 送信待ちを流し終えてからストリームを閉じる（Reject を届けるため）
    fn finish(&self, id: PeerId) {
        self.0.lock().unwrap().remove(&id);
    }
    /// すぐに接続を切る（Left は出さない）
    fn close(&self, id: PeerId, code: u32, reason: &[u8]) {
        if let Some(p) = self.0.lock().unwrap().remove(&id) {
            p.conn.close(code.into(), reason);
        }
    }
    /// 接続を切り、後始末（Left）は受信側に任せる
    fn disconnect(&self, id: PeerId, reason: &[u8]) {
        if let Some(p) = self.0.lock().unwrap().get(&id) {
            p.conn.close(0u32.into(), reason);
        }
    }
    fn close_all(&self, code: u32, reason: &[u8]) {
        for (_, p) in self.0.lock().unwrap().drain() {
            p.conn.close(code.into(), reason);
        }
    }
}

impl Peer {
    /// 送信待ちに積む。受け取らない相手で溢れたら切る（Left は受信側が出す）
    fn push(&self, m: Msg) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(m) {
            self.conn.close(0u32.into(), b"too slow");
        }
    }
}

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 1本の双方向ストリームを JSON Lines の Msg 送受信として回す
fn run_stream<R, W>(
    id: PeerId,
    conn: Connection,
    recv: R,
    mut send: W,
    peers: Peers,
    net_tx: UnboundedSender<NetEv>,
    ui: Sink,
) -> mpsc::Sender<Msg>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Msg>(SEND_QUEUE);
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    peers.0.lock().unwrap().insert(id, Peer { tx: tx.clone(), conn: conn.clone(), generation });
    tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            let mut line = serde_json::to_string(&m).unwrap();
            line.push('\n');
            if send.write_all(line.as_bytes()).await.is_err() {
                return;
            }
        }
        let _ = send.shutdown().await;
    });
    tokio::spawn(async move {
        let mut r = BufReader::new(recv);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            // 1 行が長すぎる相手は切る（メモリを使い切らせる攻撃の対策）
            match (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if buf.last() != Some(&b'\n') {
                if buf.len() > MAX_LINE {
                    log(&ui, "[warn] a peer sent an oversized message; disconnecting it");
                    conn.close(0u32.into(), b"message too large");
                }
                break;
            }
            match serde_json::from_slice::<Msg>(&buf) {
                Ok(m) => {
                    let _ = net_tx.send(NetEv::Msg(id, m));
                }
                Err(e) => log(&ui, format!("[warn] unknown message (different version?): {e}")),
            }
        }
        // 自分の世代のときだけ片付ける（再接続で入れ替わっていれば何もしない）
        let mine = {
            let mut map = peers.0.lock().unwrap();
            if map.get(&id).is_some_and(|p| p.generation == generation) {
                map.remove(&id);
                true
            } else {
                false
            }
        };
        if mine {
            let ended = matches!(
                conn.close_reason(),
                Some(ConnectionError::ApplicationClosed(c)) if c.error_code == VarInt::from_u32(CLOSE_ROOM_ENDED)
            );
            let _ = net_tx.send(NetEv::Left { id, ended });
        }
    });
    tx
}

fn encode_ticket(addr: &EndpointAddr) -> String {
    let bytes = serde_json::to_vec(addr).unwrap();
    data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
}

fn decode_ticket(s: &str) -> Result<EndpointAddr> {
    // 「mpvsync join <チケット>」ごと貼られても受け付ける
    let s = s.trim();
    let s = s.rsplit(char::is_whitespace).next().unwrap_or(s);
    let bytes = data_encoding::BASE32_NOPAD
        .decode(s.to_uppercase().as_bytes())
        .context("not a valid room code or ticket")?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// ルームコードかチケットとして読める文字列か（GUI で URL と見分けるため）
pub fn is_ticket(s: &str) -> bool {
    room::parse(s).is_some() || decode_ticket(s).is_ok()
}

/// 参加先: ルームコード（DNS で探す）か、長いチケット（アドレス入り）
fn parse_join(s: &str) -> Result<EndpointAddr> {
    match room::parse(s) {
        Some(code) => Ok(EndpointAddr::new(room::endpoint_id(&code))),
        None => decode_ticket(s),
    }
}

fn endpoint_builder(opts: &Opts) -> Builder {
    let b = Endpoint::builder(presets::N0);
    // IP で直接つながる経路を使わない（相手に IP アドレスが見えない）
    if opts.relay_only { b.clear_ip_transports() } else { b }
}

async fn wait_online(ep: &Endpoint, ui: &Sink) {
    if tokio::time::timeout(Duration::from_secs(10), ep.online()).await.is_err() {
        log(ui, "[warn] could not reach the relay. Only direct/LAN connections will work");
    }
}

/// 参加者側: ホストにつないで Join を送る（Hello は net_tx に届く）
async fn connect_host(
    ep: &Endpoint,
    addr: EndpointAddr,
    name: &str,
    peers: &Peers,
    net_tx: &UnboundedSender<NetEv>,
    ui: &Sink,
) -> Result<()> {
    let conn = tokio::time::timeout(Duration::from_secs(20), ep.connect(addr, ALPN))
        .await
        .map_err(|_| anyhow!("connection timed out"))?
        .map_err(|e| anyhow!("could not connect: {e}"))?;
    let (send, recv) = conn.open_bi().await.map_err(|e| anyhow!("{e}"))?;
    let tx = run_stream(HOST_PEER, conn, recv, send, peers.clone(), net_tx.clone(), ui.clone());
    // QUIC のストリームは最初のデータで相手に見えるので、すぐ Join を送る
    let _ = tx.try_send(Msg::Join { proto: PROTO, version: VERSION.into(), name: name.into() });
    Ok(())
}

/// 参加者側の再接続に使う情報
struct Link {
    ep: Endpoint,
    addr: EndpointAddr,
    net_tx: UnboundedSender<NetEv>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(t) = &self.task {
            t.abort();
        }
    }
}

/// 名前が重複しないように番号をつける
fn unique_name(want: &str, taken: &[&str]) -> String {
    let want = clean(want, MAX_NAME);
    let base = if want.is_empty() { "anon" } else { want.as_str() };
    if !taken.contains(&base) {
        return base.to_owned();
    }
    (2..).map(|n| format!("{base}({n})")).find(|c| !taken.contains(&c.as_str())).unwrap()
}

/// mpv の速度がユーザー操作で変わったとき、ずれ補正の分を除いた共有速度を求める。
/// mpv のキー操作は今の値に掛け算し（補正分も掛かる）、`set speed 1.5` は値をそのまま
/// 設定するので、どちらとも決められない。キリのいい値（0.05 刻み）に近い方を採る
fn user_speed(reported: f64, actual: f64, base: f64) -> f64 {
    let factor = if base > 0.0 { actual / base } else { 1.0 };
    let off = |v: f64| (v * 20.0 - (v * 20.0).round()).abs();
    let (abs, rel) = (reported, reported / factor);
    let v = if off(abs) + 1e-9 < off(rel) { abs } else { rel };
    (v * 100.0).round() / 100.0
}

// ─────────────────────────── 同期ロジック ───────────────────────────

/// Session 内部の非同期処理の結果
enum Internal {
    /// prepare（またはページ解析）が終わった
    Ready { epoch: u64, media: Result<Media> },
    /// HTML に動画の URL がなかった
    NotInPage { epoch: u64, err: String },
    /// yt-dlp に専用の対応がないページなので、先にブラウザで探す
    UseBrowser { epoch: u64 },
    /// ブラウザでの検索が終わった。候補は (説明, 開き方) で、試す順
    Grabbed { epoch: u64, found: Result<(VecDeque<(String, Media)>, browser::Grab)> },
}

struct Member {
    name: String,
    remote: Option<EndpointId>,
    /// メッセージ頻度の制限（トークンバケット）
    tokens: f64,
    refilled: Instant,
    warned: bool,
}

struct Session {
    is_host: bool,
    name: String,
    opts: Opts,
    mpv: Mpv,
    peers: Peers,
    ui: Sink,
    int_tx: UnboundedSender<Internal>,
    /// YouTube 高速解決ヘルパー（使わない設定 / 起動できなければ None）
    yt: Option<Arc<Resolver>>,
    /// ホスト: ローカルファイルの配信状態
    serve: Serve,
    /// 参加者: ホストが配信するファイルを mpv に渡すローカル HTTP サーバー
    proxy: Option<Arc<Proxy>>,

    // mpv のウィンドウ
    player_open: bool,
    /// Some なら mpv を起動してほしい（true なら起動後に今の動画を開き直す）
    want_player: Option<bool>,
    /// 一度閉じてから開き直した（起動時の速度を共有の速度にしない）
    reopened: bool,
    /// ホスト: 開き直した・読み込み直したとき、この位置から再生を始める。
    /// mpv がこの位置を報告するまでは、この位置をみんなに伝える
    resume_at: Option<f64>,

    // いまの動画
    /// 今 mpv に渡しているのが YouTube 常駐ヘルパーの直リンクか
    via_ytfast: bool,
    source: Source,
    /// ホストが開いたローカルファイルの本当のパス（開き直し用）
    local: Option<PathBuf>,
    epoch: u64,
    scanned: bool,
    /// ブラウザでの検索を試したか
    browsed: bool,
    /// ブラウザで見つけた候補のうち、まだ試していないもの
    candidates: VecDeque<(String, Media)>,
    /// 今の動画のために開いているブラウザ（捨てると閉じる）
    grab: Option<browser::Grab>,
    /// 今 mpv に渡しているものがブラウザを通すか
    via_browser: bool,
    /// ブラウザでしか開けなかったページ。読み込み直すときは最初からブラウザを使う
    browser_page: Option<String>,
    /// 先にブラウザを試している（だめなら yt-dlp と HTML の検索に進む）
    browser_first: bool,
    /// ブラウザの候補を開いたが、まだ再生できると確かめていない（確かめ始めた時刻）
    confirming: Option<Instant>,
    has_video: bool,
    has_audio: bool,
    loaded: bool,
    /// 動画切り替え直後で読み込み中（待ち合わせの対象）
    switching: bool,
    /// キャッシュ不足で止まっている
    cache_wait: bool,
    /// 最後に知らせた「読み込み中」
    reported_buffering: bool,
    /// seek イベントを見たら true（読み込み時の restart と区別する）
    seeking: bool,

    // 再生状態
    /// みんなで共有している一時停止状態
    paused: bool,
    /// mpv の実際の一時停止状態（待ち合わせ中は paused と違う）
    mpv_paused: bool,
    /// 読み込みを待っている人（空でなければ止める）
    wait: Vec<String>,
    time: f64,
    duration: Option<f64>,
    /// 共有の再生速度
    base_speed: f64,
    /// mpv に設定している速度（= base_speed × ずれ補正）
    speed: f64,
    /// 自分で設定した速度（エコー抑制）
    recent_speeds: Vec<(f64, Instant)>,
    rtt: f64,
    /// リモート由来で適用した pause（エコー抑制）
    expect_pause: Option<(bool, Instant)>,
    /// リモート由来で適用した seek（エコー抑制）
    expect_seek: Option<(f64, Instant)>,
    /// シーク直後はバッファリングがあるので速度補正を止める
    hold_drift_until: Instant,

    // ホスト側
    members: HashMap<PeerId, Member>,
    /// 読み込み中の人と、その開始時刻
    buffering: HashMap<PeerId, Instant>,

    // 参加者側
    member_names: Vec<String>,
    connected: bool,
    last_pong: Instant,
    link: Option<Link>,
}

impl Session {
    fn new(is_host: bool, opts: Opts, mpv: Mpv, peers: Peers, ui: Sink, int_tx: UnboundedSender<Internal>) -> Self {
        Self {
            is_host,
            name: clean(&opts.name, MAX_NAME),
            opts,
            mpv,
            peers,
            ui,
            int_tx,
            yt: None,
            serve: Serve::default(),
            proxy: None,
            player_open: true,
            want_player: None,
            reopened: false,
            resume_at: None,
            via_ytfast: false,
            source: Source::Url { url: String::new(), referer: None },
            local: None,
            epoch: 0,
            scanned: false,
            browsed: false,
            candidates: VecDeque::new(),
            grab: None,
            via_browser: false,
            browser_page: None,
            browser_first: false,
            confirming: None,
            has_video: false,
            has_audio: false,
            loaded: false,
            switching: false,
            cache_wait: false,
            reported_buffering: false,
            seeking: false,
            paused: true,
            mpv_paused: true,
            wait: Vec::new(),
            time: 0.0,
            duration: None,
            base_speed: 1.0,
            speed: 1.0,
            recent_speeds: Vec::new(),
            rtt: 0.0,
            expect_pause: None,
            expect_seek: None,
            hold_drift_until: Instant::now(),
            members: HashMap::new(),
            buffering: HashMap::new(),
            member_names: Vec::new(),
            connected: true,
            last_pong: Instant::now(),
            link: None,
        }
    }

    fn log(&self, s: impl Into<String>) {
        log(&self.ui, s);
    }

    /// UI と mpv の画面の両方に出す
    fn notice(&self, s: String) {
        self.mpv.osd(&s);
        (self.ui)(Event::Notice(s));
    }

    fn people(&self) -> usize {
        if self.is_host { self.members.len() + 1 } else { self.member_names.len().max(1) }
    }

    fn status(&self) -> Status {
        Status {
            loaded: self.loaded,
            pos: self.time,
            duration: self.duration,
            paused: self.paused,
            speed: self.base_speed,
            rtt: self.rtt,
            people: self.people(),
            waiting: !self.wait.is_empty(),
            connected: self.is_host || self.connected,
            player_closed: !self.player_open,
        }
    }

    /// 自分の操作をみんなへ（ホストなら全員、参加者ならホストへ）
    fn publish(&self, m: Msg) {
        self.peers.broadcast_except(None, &m);
    }

    // ───── 動画の読み込み ─────

    /// 動画を開く。switching なら読み込み完了まで待ち合わせの対象にする
    fn start_load(&mut self, source: Source, local: Option<PathBuf>, epoch: u64, switching: bool) {
        (self.ui)(Event::Playing(source.label()));
        if !self.player_open {
            // 新しい動画が来たら mpv を開き直す（読み込みは下で始めたものを使う）
            self.want_player.get_or_insert(false);
        }
        self.source = source.clone();
        self.local = local.clone();
        self.epoch = epoch;
        self.scanned = false;
        self.browsed = false;
        self.candidates.clear();
        self.grab = None;
        self.browser_first = false;
        self.confirming = None;
        self.via_browser = false;
        self.via_ytfast = false;
        self.loaded = false;
        self.seeking = false;
        self.switching = switching;
        self.time = 0.0;
        self.duration = None;
        self.expect_seek = None;
        self.update_buffering();
        if self.is_host {
            // 配信するのは今のファイルだけ（切り替えたら前のファイルは出さない）
            self.serve.lock().unwrap().offer = match (&source, &local) {
                (Source::File { stream: true, .. }, Some(path)) => Some(Offer { path: path.clone(), epoch }),
                _ => None,
            };
        }
        if let Source::Url { url, .. } = &source {
            if self.opts.browser && self.browser_page.as_deref() == Some(url) {
                self.browser_first = true;
                self.try_browser("");
                return;
            }
        }
        let (opts, ui, tx, yt) = (self.opts.clone(), self.ui.clone(), self.int_tx.clone(), self.yt.clone());
        let proxy = self.proxy.clone().map(|p| (p, epoch));
        tokio::spawn(async move {
            if let Source::Url { url, referer } = &source {
                if opts.browser && wants_browser_first(url, referer.as_deref()).await {
                    let _ = tx.send(Internal::UseBrowser { epoch });
                    return;
                }
            }
            let media = prepare(source, local, opts, ui, yt, proxy).await;
            let _ = tx.send(Internal::Ready { epoch, media });
        });
    }

    /// ネットワークから来た Source を開く（開いてはいけないものは断る）
    fn start_remote_load(&mut self, source: Source, epoch: u64, switching: bool) {
        if let Err(e) = source.check_remote(self.opts.allow_private_urls) {
            self.log(format!("[warn] {e:#}"));
            // epoch は進めておく（古い Sync で位置を合わせないように）
            self.epoch = epoch;
            self.loaded = false;
            self.switching = false;
            self.update_buffering();
            return;
        }
        self.start_load(source, None, epoch, switching);
    }

    fn on_internal(&mut self, ev: Internal) {
        match ev {
            Internal::Ready { epoch, .. } if epoch != self.epoch => {} // 古い動画のもの
            Internal::Ready { media: Ok(m), .. } => self.open_media(m),
            Internal::Ready { media: Err(e), .. } => {
                self.log(format!("Could not play: {e:#}"));
                self.give_up_loading();
            }
            Internal::NotInPage { epoch, .. } | Internal::UseBrowser { epoch } | Internal::Grabbed { epoch, .. } if epoch != self.epoch => {}
            Internal::NotInPage { err, .. } => self.try_browser(&err),
            Internal::UseBrowser { .. } => {
                self.browser_first = true;
                self.try_browser("");
            }
            // 探している間に mpv が閉じられた
            Internal::Grabbed { .. } if !self.player_open => {}
            Internal::Grabbed { found: Ok((candidates, grab)), .. } => {
                self.candidates = candidates;
                self.grab = Some(grab);
                self.next_candidate();
            }
            Internal::Grabbed { found: Err(e), .. } if self.browser_first => self.after_browser(&format!("{e:#}")),
            Internal::Grabbed { found: Err(e), .. } => {
                self.log(format!("Could not play: {e:#}"));
                self.give_up_loading();
            }
        }
    }

    /// 開けるようになったものを mpv に渡す
    fn open_media(&mut self, mut m: Media) {
        if debug() {
            eprintln!("[dbg load] {m:?} resume_at={:?} time={}", self.resume_at, self.time);
        }
        self.via_ytfast = m.via_ytfast;
        self.via_browser = m.via_browser;
        // 読み込み直後のシークは mpv に無視されることがあるので、開始位置として渡す
        if let Some(t) = self.resume_at.filter(|t| *t > 1.0) {
            m.options.insert("start".into(), Value::String(format!("{t:.3}")));
        }
        self.confirming = None;
        self.mpv.load(&m);
        self.sync_mpv_pause();
    }

    /// ブラウザで見つけた次の候補を開く。なければ false
    fn next_candidate(&mut self) -> bool {
        let Some((label, m)) = self.candidates.pop_front() else { return false };
        self.log(format!("[browser] trying {label}"));
        self.open_media(m);
        true
    }

    /// 先に試したブラウザではだめだったので、普通の方法（yt-dlp → HTML の検索）に進む
    fn after_browser(&mut self, err: &str) {
        self.browser_first = false;
        self.grab = None;
        self.log(format!("[browser] {err}; trying yt-dlp instead"));
        let (source, opts, ui, tx, epoch) =
            (self.source.clone(), self.opts.clone(), self.ui.clone(), self.int_tx.clone(), self.epoch);
        tokio::spawn(async move {
            let media = prepare(source, None, opts, ui, None, None).await;
            let _ = tx.send(Internal::Ready { epoch, media });
        });
    }

    /// 開いた候補が本当に再生できそうか調べる。mpv は、画像に偽装したセグメントなどを
    /// 「読み込めた」と報告したまま何も映さないことがある
    fn check_candidate(&mut self, eof: bool) {
        let Some(since) = self.confirming else { return };
        let late = since.elapsed() > CONFIRM_TIMEOUT;
        if self.has_video || (self.has_audio && (late || eof)) {
            self.confirming = None;
            self.on_file_loaded();
        } else if late || eof {
            self.confirming = None;
            self.on_load_failed("nothing playable in it".into());
        }
    }

    /// ページをブラウザで開き、通信を監視して動画を探す
    fn try_browser(&mut self, err: &str) {
        let page = match &self.source {
            Source::Url { url, referer } => {
                reqwest::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https")).map(|u| (u, referer.clone()))
            }
            _ => None,
        };
        let allowed = self.opts.browser && !std::mem::replace(&mut self.browsed, true);
        let Some((page, referer)) = page.filter(|_| allowed) else {
            self.log(format!("Could not play: {err}"));
            self.give_up_loading();
            return;
        };
        let why = if err.is_empty() { String::new() } else { format!("{err}. ") };
        self.log(if self.opts.show_browser {
            format!("{why}Opening the page in a browser window; start the video there if it doesn't start by itself…")
        } else {
            format!("{why}Opening the page in a hidden browser to find the video (up to a minute)…")
        });
        let (opts, ui, tx, epoch) = (self.opts.clone(), self.ui.clone(), self.int_tx.clone(), self.epoch);
        // 公開のページから自分の PC や LAN の中へはアクセスさせない。LAN 内のページを自分で開くときはよい
        // （ネットワークから来た LAN 内の URL は check_remote で断っている）
        let allow_private = opts.allow_private_urls || is_private_url(&page);
        tokio::spawn(async move {
            let found = async {
                let sink = ui.clone();
                let req = browser::Request {
                    url: page.as_str(),
                    referer: referer.as_deref(),
                    allow_private,
                    headed: opts.show_browser,
                    max_height: opts.max_height,
                };
                let f = browser::grab(req, move |s| log(&sink, clean(&s, 400))).await?;
                let ok = |u: &String| {
                    reqwest::Url::parse(u).is_ok_and(|u| {
                        matches!(u.scheme(), "http" | "https") && (allow_private || !is_private_url(&u))
                    })
                };
                let list: VecDeque<_> = f
                    .plans
                    .iter()
                    .filter(|p| p.source.iter().all(ok))
                    .map(|p| (plan_label(p), browser_media(p, &f.title, &f.grab.cookies)))
                    .collect();
                if list.is_empty() {
                    bail!("the page only links to videos on a local or LAN address");
                }
                Ok((list, f.grab))
            }
            .await;
            let _ = tx.send(Internal::Grabbed { epoch, found });
        });
    }

    /// 読み込みに失敗したので、他の人を待たせないようにする
    fn give_up_loading(&mut self) {
        self.grab = None;
        self.switching = false;
        self.update_buffering();
    }

    /// ホスト: 動画を切り替えて全員に知らせる
    fn host_load(&mut self, source: Source, local: Option<PathBuf>, by: String) {
        let source = self.offer_file(source, &local);
        self.epoch += 1;
        self.notice(format!("{by} changed the video: {}", source.label()));
        self.paused = true;
        self.start_load(source.clone(), local, self.epoch, true);
        self.sync_mpv_pause();
        self.publish(Msg::Load { source, epoch: self.epoch, by });
        self.publish_sync();
    }

    /// ホスト: 自分のローカルファイルなら、設定に応じて配信することを Source に書く
    fn offer_file(&self, mut source: Source, local: &Option<PathBuf>) -> Source {
        if let Source::File { stream, .. } = &mut source {
            *stream = self.opts.stream_files && local.is_some();
        }
        source
    }

    // ───── mpv のウィンドウ ─────

    /// mpv が閉じられた。ルームには残り、チャットや次の動画は受け取り続ける
    fn on_player_closed(&mut self) {
        self.player_open = false;
        self.mpv = Mpv::closed();
        self.candidates.clear();
        self.grab = None;
        self.confirming = None;
        self.has_video = false;
        self.has_audio = false;
        self.loaded = false;
        self.switching = false;
        self.cache_wait = false;
        self.seeking = false;
        self.expect_pause = None;
        self.expect_seek = None;
        self.recent_speeds.clear();
        // 自分の読み込みで誰かを待たせない
        self.update_buffering();
        if self.is_host {
            // 時間の基準がいなくなるので、みんなを止めておく
            if !self.paused {
                self.paused = true;
                self.publish(Msg::Pause { paused: true, pos: self.time, by: self.name.clone() });
            }
            self.publish_sync();
            self.log("Player closed — paused for everyone. The room stays open: open the player again, or change the video");
        } else {
            self.log("Player closed. You are still in the room: open the player again to keep watching");
        }
    }

    /// mpv を起動し直した
    fn on_player_opened(&mut self, mpv: Mpv, reload: bool) {
        self.mpv = mpv;
        self.player_open = true;
        self.reopened = true;
        self.mpv_paused = true; // --pause で起動する
        if !reload {
            return;
        }
        let (source, local, epoch) = (self.source.clone(), self.local.clone(), self.epoch);
        if matches!(&source, Source::Url { url, .. } if url.is_empty()) {
            return; // まだ動画がない
        }
        // ホストは閉じた位置から。参加者はホストの Sync が位置を合わせる
        let resume = self.is_host.then_some(self.time);
        self.log("Reopening the player…");
        self.start_load(source, local, epoch, false);
        if let Some(t) = resume {
            // 読み込み〜シーク完了までは、この位置をみんなに伝える
            self.time = t;
            self.resume_at = Some(t);
        }
    }

    /// 画質を変えたので、今の動画を読み込み直す（画質が関係するものだけ）。
    /// 読み込み中は待ち合わせの対象になるので、その間はみんな止まる
    fn reload_for_quality(&mut self) {
        let affected = matches!(&self.source, Source::Url { url, .. } if !url.is_empty() && !bilibili::is_bilibili(url));
        if !affected || !self.player_open {
            self.log("New quality limit will be used for the next video");
            return;
        }
        let (source, local, epoch, t) = (self.source.clone(), self.local.clone(), self.epoch, self.time);
        self.log("Reloading the video with the new quality limit…");
        self.start_load(source, local, epoch, true);
        if self.is_host {
            // 読み込み〜シーク完了までは、この位置をみんなに伝える
            self.time = t;
            self.resume_at = Some(t);
        }
    }

    // ───── 一時停止・シーク・速度 ─────

    /// mpv の一時停止を「共有の状態 + 待ち合わせ」に合わせる
    fn sync_mpv_pause(&mut self) {
        let want = self.paused || !self.wait.is_empty();
        if want != self.mpv_paused {
            self.expect_pause = Some((want, Instant::now()));
            self.mpv_paused = want;
            self.mpv.set_pause(want);
        }
    }

    fn apply_pause(&mut self, paused: bool, pos: f64) {
        self.paused = paused;
        self.sync_mpv_pause();
        if (pos - self.time).abs() > SEEK_THRESHOLD {
            self.apply_seek(pos);
        }
    }

    fn apply_seek(&mut self, pos: f64) {
        if !self.loaded {
            return;
        }
        self.expect_seek = Some((pos, Instant::now()));
        self.hold_drift_until = Instant::now() + Duration::from_secs(3);
        self.set_speed(self.base_speed);
        self.mpv.seek(pos);
    }

    fn set_speed(&mut self, s: f64) {
        if (s - self.speed).abs() > 0.001 {
            self.speed = s;
            self.recent_speeds.retain(|(_, t)| t.elapsed() < Duration::from_secs(3));
            self.recent_speeds.push((s, Instant::now()));
            self.mpv.set_speed(s);
        }
    }

    fn apply_speed(&mut self, s: f64) {
        // おかしな値は受け付けない
        if !(0.01..=100.0).contains(&s) {
            return;
        }
        self.base_speed = s;
        self.set_speed(s);
    }

    // ───── 待ち合わせ ─────

    /// 自分が読み込み中かどうかが変わったら知らせる
    fn update_buffering(&mut self) {
        let on = self.switching || self.cache_wait;
        if on == self.reported_buffering {
            return;
        }
        self.reported_buffering = on;
        if self.is_host {
            self.set_peer_buffering(HOST_PEER, on);
        } else {
            self.peers.send(HOST_PEER, Msg::Buffering { on });
        }
    }

    /// ホスト: 誰かの読み込み状態が変わった
    fn set_peer_buffering(&mut self, id: PeerId, on: bool) {
        if on {
            self.buffering.entry(id).or_insert_with(Instant::now);
        } else {
            self.buffering.remove(&id);
        }
        self.update_waiting();
    }

    fn name_of(&self, id: PeerId) -> String {
        if id == HOST_PEER {
            self.name.clone()
        } else {
            self.members.get(&id).map_or_else(|| "?".into(), |m| m.name.clone())
        }
    }

    /// ホスト: 待つ人の一覧を作り直し、変わっていれば全員へ
    fn update_waiting(&mut self) {
        let mut names: Vec<String> = self.buffering.keys().map(|id| self.name_of(*id)).collect();
        names.sort();
        if names != self.wait {
            self.set_wait(names);
            self.publish_sync();
        }
    }

    fn set_wait(&mut self, names: Vec<String>) {
        let names: Vec<String> = names.iter().take(50).map(|n| clean(n, MAX_NAME + 4)).collect();
        if names == self.wait {
            return;
        }
        let was = !self.wait.is_empty();
        self.wait = names;
        self.sync_mpv_pause();
        if self.paused {
            return; // どうせ止まっているので知らせない
        }
        // 画面に出すのは待ち始めだけ（回線が足りないと頻繁に出入りするので）
        let msg = format!("⏳ Waiting for {} to buffer", self.wait.join(", "));
        if !self.wait.is_empty() && !was {
            self.notice(msg);
        } else if !self.wait.is_empty() {
            self.log(msg);
        } else {
            self.log("▶ Everyone is ready, resuming");
        }
    }

    fn sync_msg(&self) -> Msg {
        Msg::Sync {
            pos: self.time,
            paused: self.paused,
            speed: self.base_speed,
            epoch: self.epoch,
            ready: self.loaded,
            wait: self.wait.clone(),
        }
    }

    fn publish_sync(&self) {
        if self.is_host {
            self.publish(self.sync_msg());
        }
    }

    // ───── 参加者 ─────

    fn member_list(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.members.keys().copied().collect();
        ids.sort();
        std::iter::once(self.name.clone()).chain(ids.iter().map(|id| self.members[id].name.clone())).collect()
    }

    fn broadcast_members(&self) {
        let names = self.member_list();
        self.publish(Msg::Members { names: names.clone() });
        (self.ui)(Event::Members(names));
    }

    /// ホスト: 参加の申し込み
    fn on_join(&mut self, from: PeerId, proto: u32, version: String, name: String) {
        if self.members.contains_key(&from) {
            return;
        }
        let version = clean(&version, 20);
        if proto != PROTO {
            self.log(format!("[warn] Rejected a guest running a different version (theirs v{version}, ours v{VERSION})"));
            self.reject(
                from,
                format!("Version mismatch (host v{VERSION}, you v{version}). Please use the same sammen version."),
            );
            return;
        }
        // 同じ相手の古い接続が残っていれば、再接続とみなして入れ替える
        let remote = self.peers.remote(from);
        let stale: Vec<PeerId> =
            self.members.iter().filter(|(_, m)| remote.is_some() && m.remote == remote).map(|(id, _)| *id).collect();
        let reconnect = !stale.is_empty();
        for id in stale {
            self.members.remove(&id);
            self.buffering.remove(&id);
            self.serve.lock().unwrap().members.remove(&id);
            self.peers.close(id, 0, b"replaced");
        }
        if self.members.len() >= MAX_MEMBERS {
            self.log(format!("[warn] Rejected a guest: the room is full ({MAX_MEMBERS} guests)"));
            self.reject(from, format!("The room is full ({MAX_MEMBERS} guests)."));
            return;
        }
        let name = {
            let mut taken: Vec<&str> = self.members.values().map(|m| m.name.as_str()).collect();
            taken.push(&self.name);
            unique_name(&name, &taken)
        };
        self.serve.lock().unwrap().members.insert(from);
        self.members.insert(
            from,
            Member { name: name.clone(), remote, tokens: RATE_BURST, refilled: Instant::now(), warned: false },
        );
        self.peers.send(
            from,
            Msg::Hello {
                proto: PROTO,
                version: VERSION.into(),
                source: Some(self.source.clone()),
                epoch: self.epoch,
                you: name.clone(),
            },
        );
        self.peers.send(from, self.sync_msg());
        self.notice(if reconnect {
            format!("{name} reconnected")
        } else {
            format!("{name} joined ({} watching)", self.people())
        });
        self.broadcast_members();
        self.update_waiting();
    }

    /// ホスト: 自分（HOST_PEER）か参加者の表示名を変える
    fn rename_member(&mut self, id: PeerId, want: &str) {
        let old = self.name_of(id);
        let name = {
            let mut taken: Vec<&str> =
                self.members.iter().filter(|(i, _)| **i != id).map(|(_, m)| m.name.as_str()).collect();
            if id != HOST_PEER {
                taken.push(&self.name);
            }
            unique_name(want, &taken)
        };
        if name != old {
            if id == HOST_PEER {
                self.name = name.clone();
            } else if let Some(m) = self.members.get_mut(&id) {
                m.name = name.clone();
            } else {
                return;
            }
            self.notice(format!("{old} is now {name}"));
            self.broadcast_members();
            // 待ち合わせの表示も新しい名前で（名前が変われば一覧が違うので配り直される）
            self.update_waiting();
        }
        if id != HOST_PEER {
            self.peers.send(id, Msg::Renamed { you: name });
        }
    }

    fn reject(&mut self, id: PeerId, reason: String) {
        self.peers.send(id, Msg::Reject { reason });
        self.peers.finish(id);
    }

    /// ホスト: 参加者のメッセージ頻度を制限する。false なら捨てる
    fn allow(&mut self, from: PeerId) -> bool {
        let Some(m) = self.members.get_mut(&from) else { return true };
        let now = Instant::now();
        m.tokens = (m.tokens + now.duration_since(m.refilled).as_secs_f64() * RATE_PER_SEC).min(RATE_BURST);
        m.refilled = now;
        if m.tokens >= 1.0 {
            m.tokens -= 1.0;
            m.warned = false;
            return true;
        }
        if !std::mem::replace(&mut m.warned, true) {
            let n = m.name.clone();
            self.log(format!("[warn] {n} is sending too many messages; ignoring some"));
        }
        false
    }

    /// 参加者: ホストとの接続が切れたのでつなぎ直す
    fn start_reconnect(&mut self) {
        let Some(link) = &mut self.link else { return };
        if link.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let (ep, addr, net_tx) = (link.ep.clone(), link.addr.clone(), link.net_tx.clone());
        let (peers, ui, name) = (self.peers.clone(), self.ui.clone(), self.name.clone());
        link.task = Some(tokio::spawn(async move {
            let mut delay = 1;
            loop {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                log(&ui, "Reconnecting…");
                match connect_host(&ep, addr.clone(), &name, &peers, &net_tx, &ui).await {
                    Ok(()) => return,
                    Err(e) => log(&ui, format!("Reconnect failed: {e:#}")),
                }
                delay = (delay * 2).min(15);
            }
        }));
    }

    // ───── イベント処理 ─────

    fn on_mpv(&mut self, ev: MpvEv) {
        if debug() && !matches!(ev, MpvEv::Time(_)) {
            eprintln!("[dbg mpv] {ev:?} loaded={}", self.loaded);
        }
        match ev {
            MpvEv::Time(t) => {
                if !self.loaded {
                    return;
                }
                match self.resume_at {
                    // 開始位置に着いた（それまでの 0 などの値は使わない）
                    Some(r) if (t - r).abs() < 2.0 => {
                        self.resume_at = None;
                        self.time = t;
                    }
                    Some(_) => {}
                    None => self.time = t,
                }
            }
            MpvEv::Duration(d) => self.duration = Some(d),
            MpvEv::FileLoaded if self.grab.is_some() => {
                self.confirming = Some(Instant::now());
                self.check_candidate(false);
            }
            MpvEv::FileLoaded => self.on_file_loaded(),
            MpvEv::HasVideo(on) => {
                self.has_video = on;
                self.check_candidate(false);
            }
            MpvEv::HasAudio(on) => self.has_audio = on,
            MpvEv::Eof(on) => {
                if on {
                    self.check_candidate(true);
                }
            }
            MpvEv::CacheWait(on) => {
                self.cache_wait = on;
                self.update_buffering();
            }
            MpvEv::Pause(p) => {
                self.mpv_paused = p;
                if !self.loaded {
                    return; // 初期値の通知など
                }
                if let Some((exp, at)) = self.expect_pause.take() {
                    if exp == p && at.elapsed() < Duration::from_secs(3) {
                        return; // 自分で設定した変更のエコー
                    }
                }
                if p != self.paused {
                    self.paused = p;
                    self.publish(Msg::Pause { paused: p, pos: self.time, by: self.name.clone() });
                }
                if !p && !self.wait.is_empty() {
                    self.notice(format!("⏳ Waiting for {} to buffer", self.wait.join(", ")));
                }
                self.sync_mpv_pause();
            }
            MpvEv::Speed(s) => {
                if let Some(i) = self
                    .recent_speeds
                    .iter()
                    .position(|(v, t)| (v - s).abs() < 0.001 && t.elapsed() < Duration::from_secs(3))
                {
                    self.recent_speeds.drain(..=i);
                    return; // 自分で設定した変更のエコー
                }
                if !self.loaded {
                    // 起動時の値（--speed など）。ホストならそれを共有の速度にする
                    self.speed = s;
                    if self.is_host && !self.reopened {
                        self.base_speed = s;
                    }
                    return;
                }
                let new_base = user_speed(s, self.speed, self.base_speed);
                self.speed = s;
                if (new_base - self.base_speed).abs() < 0.001 {
                    self.set_speed(self.base_speed);
                    return;
                }
                self.apply_speed(new_base);
                self.publish(Msg::Speed { speed: new_base, by: self.name.clone() });
            }
            MpvEv::SeekStart => self.seeking = true,
            MpvEv::Restart => {
                if !std::mem::take(&mut self.seeking) {
                    return; // 読み込み完了などシーク以外
                }
                self.mpv.cmd_req(json!(["get_property", "playback-time"]), REQ_SEEK_POS);
            }
            MpvEv::SeekDone(pos) => {
                self.resume_at = None;
                self.time = pos;
                if let Some((exp, at)) = self.expect_seek {
                    if (exp - pos).abs() < 1.5 && at.elapsed() < Duration::from_secs(15) {
                        self.expect_seek = None;
                        return;
                    }
                }
                self.hold_drift_until = Instant::now() + Duration::from_secs(3);
                self.publish(Msg::Seek { pos, by: self.name.clone() });
            }
            MpvEv::LoadFailed(err) => self.on_load_failed(err),
            MpvEv::Quit => {}
        }
    }

    fn on_file_loaded(&mut self) {
        self.loaded = true;
        self.candidates.clear();
        if let Some(g) = &self.grab {
            if let Source::Url { url, .. } = &self.source {
                self.browser_page = Some(url.clone());
            }
            if !self.via_browser {
                g.close_browser(); // mpv が直接取れたのでもう要らない
            }
        }
        if self.reopened {
            // 起動し直した mpv は速度 1 から始まるので、共有の速度に戻す
            self.speed = 0.0;
            self.set_speed(self.base_speed);
        }
        if self.resume_at.is_some_and(|t| t <= 1.0) {
            self.resume_at = None;
        }
        self.switching = false;
        self.update_buffering();
        self.log("Loaded");
        self.mpv.osd(if self.is_host {
            "sammen: hosting — playback is synced with everyone"
        } else {
            "sammen: joined"
        });
        self.sync_mpv_pause();
        self.publish_sync();
    }

    fn on_load_failed(&mut self, err: String) {
        self.confirming = None;
        // 常駐ヘルパーの直リンクが開けなかった: mpv 自身の yt-dlp でやり直す
        if std::mem::take(&mut self.via_ytfast) && !self.loaded {
            self.log(format!("Could not open the fast YouTube link ({err}); retrying with mpv's yt-dlp"));
            let (source, opts, ui, tx, epoch) =
                (self.source.clone(), self.opts.clone(), self.ui.clone(), self.int_tx.clone(), self.epoch);
            tokio::spawn(async move {
                let media = prepare(source, None, opts, ui, None, None).await;
                let _ = tx.send(Internal::Ready { epoch, media });
            });
            return;
        }
        if !self.loaded && !self.candidates.is_empty() {
            self.log(format!("[browser] that did not work ({err})"));
            self.next_candidate();
            return;
        }
        if !self.loaded && self.browser_first {
            self.after_browser(&format!("none of the videos found could be played ({err})"));
            return;
        }
        let page = match &self.source {
            Source::Url { url, referer } if url.starts_with("http://") || url.starts_with("https://") => {
                Some((url.clone(), referer.clone()))
            }
            _ => None,
        };
        if page.is_some() && !self.loaded && self.scanned && !self.browsed {
            self.try_browser(&format!("Could not open the video URL in the page ({err})"));
            return;
        }
        let can_scan = !self.loaded && !std::mem::replace(&mut self.scanned, true);
        let Some((page, referer)) = page.filter(|_| can_scan) else {
            self.log(format!("Could not play: {err}"));
            self.give_up_loading();
            return;
        };
        // mpv(+yt-dlp) で開けなかったので、ページの HTML から動画 URL を探す
        self.log(format!("Could not open it ({err}). Looking for a video URL in the page…"));
        let (ui, tx, epoch) = (self.ui.clone(), self.int_tx.clone(), self.epoch);
        // ネットワークから来たページなら、見つけた URL にも同じ制限をかける
        let restrict = !self.is_host && !self.opts.allow_private_urls;
        tokio::spawn(async move {
            let found = scan::scan(&page, referer.as_deref()).await.map(|f| {
                f.into_iter()
                    .filter(|u| !restrict || reqwest::Url::parse(u).is_ok_and(|u| !is_private_url(&u)))
                    .collect::<Vec<_>>()
            });
            let media = match found {
                Ok(found) if !found.is_empty() => {
                    for u in found.iter().skip(1).take(4) {
                        log(&ui, format!("  (other candidate: {u})"));
                    }
                    log(&ui, format!("Found: {}", found[0]));
                    // 動画サーバーはたいてい元ページを Referer として要求する
                    let mut o = Map::new();
                    o.insert("referrer".into(), Value::String(referer.unwrap_or(page)));
                    Ok(Media { target: found[0].clone(), options: o, via_ytfast: false, via_browser: false })
                }
                Ok(_) => {
                    let _ = tx.send(Internal::NotInPage { epoch, err: "No video URL in the page's HTML".into() });
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Internal::NotInPage { epoch, err: format!("Could not scan the page: {e:#}") });
                    return;
                }
            };
            let _ = tx.send(Internal::Ready { epoch, media });
        });
    }

    fn on_net(&mut self, ev: NetEv) {
        if debug() && !matches!(ev, NetEv::Msg(_, Msg::Ping { .. } | Msg::Pong { .. })) {
            eprintln!("[dbg net] {ev:?}");
        }
        match ev {
            NetEv::Left { id: HOST_PEER, ended } if !self.is_host => {
                self.connected = false;
                if ended || self.link.is_none() {
                    self.notice("The host closed the room".into());
                    self.link = None;
                } else {
                    self.notice("Lost connection to the host. Reconnecting…".into());
                    self.start_reconnect();
                }
            }
            NetEv::Left { id, .. } => {
                // Join 前に切れた接続や、入れ替えた古い接続は何も言わない
                self.serve.lock().unwrap().members.remove(&id);
                let Some(m) = self.members.remove(&id) else { return };
                self.buffering.remove(&id);
                self.notice(format!("{} left ({} watching)", m.name, self.people()));
                self.broadcast_members();
                self.update_waiting();
            }
            NetEv::Msg(from, m) if self.is_host => self.on_host_msg(from, m),
            NetEv::Msg(_, m) => self.on_guest_msg(m),
        }
    }

    fn on_host_msg(&mut self, from: PeerId, mut m: Msg) {
        if let Msg::Join { proto, version, name } = m {
            self.on_join(from, proto, version, name);
            return;
        }
        let Some(who) = self.members.get(&from).map(|m| m.name.clone()) else {
            // Join を送ってこない＝古いバージョン
            self.log("[warn] Rejected a connection from an older sammen version");
            self.reject(from, format!("Version mismatch (host v{VERSION}). Please update sammen."));
            return;
        };
        // Ping も数える（Pong の送り返しでホストに負荷をかけさせない）。普通は毎秒 1 回なので足りる
        if !self.allow(from) {
            return;
        }
        // 名前はホストが決めたものに揃え、長さなども整えてから他の参加者へ中継する
        match &mut m {
            Msg::Pause { by, .. } | Msg::Seek { by, .. } | Msg::Speed { by, .. } => *by = who.clone(),
            Msg::Chat { name, text } => {
                *name = who.clone();
                *text = clean(text, MAX_CHAT);
            }
            _ => {}
        }
        if matches!(&m, Msg::Chat { text, .. } if text.is_empty()) {
            return;
        }
        if matches!(m, Msg::Pause { .. } | Msg::Seek { .. } | Msg::Speed { .. } | Msg::Chat { .. }) {
            self.peers.broadcast_except(Some(from), &m);
        }
        match m {
            Msg::Ping { t } => self.peers.send(from, Msg::Pong { t }),
            Msg::Buffering { on } => self.set_peer_buffering(from, on),
            Msg::Rename { name } => self.rename_member(from, &name),
            Msg::Load { source, .. } => self.on_load_request(from, who, source),
            m => self.on_shared_msg(m),
        }
    }

    /// ホスト: 参加者からの動画切り替えの依頼
    fn on_load_request(&mut self, from: PeerId, who: String, source: Source) {
        let label = source.label();
        let refuse = |s: &mut Self, why: &str| {
            s.log(format!("Refused {who}'s request to play {label}: {why}"));
            s.peers.send(from, Msg::Info { text: format!("The host refused your video change: {why}") });
        };
        if !self.opts.allow_guest_load {
            return refuse(self, "the host does not allow guests to change the video");
        }
        // 参加者が送れるのは URL だけ。Referer は使わない
        let source = match source {
            Source::Url { url, .. } => Source::Url { url, referer: None },
            Source::File { .. } => return refuse(self, "guests cannot share local files"),
        };
        if let Err(e) = source.check_remote(self.opts.allow_private_urls) {
            return refuse(self, &format!("{e:#}"));
        }
        self.host_load(source, None, who);
    }

    fn on_guest_msg(&mut self, m: Msg) {
        match m {
            Msg::Hello { proto, source, epoch, you, .. } => {
                // 再接続のとき（最初の Hello は join() が受け取る）
                let Some(source) = source.filter(|_| proto == PROTO) else {
                    self.notice("The host's version changed; cannot rejoin".into());
                    self.link = None;
                    return;
                };
                self.connected = true;
                self.last_pong = Instant::now();
                self.name = clean(&you, MAX_NAME + 4);
                self.reported_buffering = false;
                self.notice("Reconnected".into());
                if epoch != self.epoch || source != self.source {
                    self.start_remote_load(source, epoch, false);
                } else {
                    self.update_buffering();
                }
            }
            Msg::Reject { reason } => {
                self.notice(format!("The host refused the connection: {}", clean(&reason, 300)));
                self.link = None;
            }
            Msg::Info { text } => self.notice(clean(&text, 300)),
            Msg::Renamed { you } => {
                self.name = clean(&you, MAX_NAME + 4);
                self.log(format!("You are now {}", self.name));
            }
            Msg::Members { names } => {
                let names: Vec<String> = names.iter().take(100).map(|n| clean(n, MAX_NAME + 4)).collect();
                self.member_names = names.clone();
                (self.ui)(Event::Members(names));
            }
            Msg::Load { source, epoch, by } => {
                self.notice(format!("{} changed the video: {}", clean(&by, MAX_NAME + 4), source.label()));
                self.paused = true;
                self.start_remote_load(source, epoch, true);
                self.sync_mpv_pause();
            }
            Msg::Sync { pos, paused, speed, epoch, ready, wait } => {
                self.on_sync(pos, paused, speed, epoch, ready, wait)
            }
            Msg::Pong { t } => {
                self.last_pong = Instant::now();
                let sample = (now_ms().saturating_sub(t)) as f64 / 1000.0;
                self.rtt = if self.rtt == 0.0 { sample } else { self.rtt * 0.8 + sample * 0.2 };
            }
            m => self.on_shared_msg(m),
        }
    }

    /// ホストと参加者で同じ扱いのメッセージ
    fn on_shared_msg(&mut self, m: Msg) {
        match m {
            Msg::Pause { paused, pos, by } => {
                if !pos.is_finite() {
                    return;
                }
                if paused != self.paused {
                    let what = if paused { "⏸ paused" } else { "▶ resumed" };
                    self.notice(format!("{} {what} at {}", clean(&by, MAX_NAME + 4), fmt_time(pos)));
                }
                self.apply_pause(paused, pos);
            }
            Msg::Seek { pos, by } => {
                if !pos.is_finite() {
                    return;
                }
                self.notice(format!("{} ⏩ jumped to {}", clean(&by, MAX_NAME + 4), fmt_time(pos)));
                self.apply_seek(pos);
            }
            Msg::Speed { speed, by } => {
                self.notice(format!("{} set speed to {speed:.2}x", clean(&by, MAX_NAME + 4)));
                self.apply_speed(speed);
            }
            Msg::Chat { name, text } => {
                let (name, text) = (clean(&name, MAX_NAME + 4), clean(&text, MAX_CHAT));
                self.mpv.osd(&format!("{name}: {text}"));
                (self.ui)(Event::Chat { name, text, mine: false });
            }
            _ => {}
        }
    }

    /// 参加者側: ホストの状態に合わせる
    fn on_sync(&mut self, host_pos: f64, host_paused: bool, speed: f64, epoch: u64, ready: bool, wait: Vec<String>) {
        if epoch != self.epoch || !host_pos.is_finite() {
            return; // 動画の切り替えがまだ届いていない
        }
        if (speed - self.base_speed).abs() > 0.001 {
            self.apply_speed(speed);
        }
        self.set_wait(wait);
        let pause_changed = host_paused != self.paused;
        if pause_changed {
            self.paused = host_paused;
            self.sync_mpv_pause();
        }
        if !self.loaded || !ready {
            return;
        }
        if pause_changed {
            if (host_pos - self.time).abs() > SEEK_THRESHOLD {
                self.apply_seek(host_pos);
            }
            return;
        }
        if Instant::now() < self.hold_drift_until || self.expect_seek.is_some() {
            return;
        }
        let stopped = self.paused || !self.wait.is_empty();
        let target = if stopped { host_pos } else { host_pos + self.rtt / 2.0 * self.base_speed };
        let diff = target - self.time;
        if diff.abs() > SEEK_THRESHOLD {
            self.apply_seek(target);
        } else if !stopped && diff.abs() > DEADBAND {
            // 小さなずれは再生速度を少し変えて滑らかに追いつく
            let adj = (diff * 0.1).clamp(-MAX_SPEED_ADJ, MAX_SPEED_ADJ);
            self.set_speed(self.base_speed * (1.0 + adj));
        } else {
            self.set_speed(self.base_speed);
        }
    }

    fn tick(&mut self) {
        self.check_candidate(false);
        if self.is_host {
            // 長く読み込んでいる人は待たない
            let expired: Vec<PeerId> =
                self.buffering.iter().filter(|(_, t)| t.elapsed() >= BUFFER_WAIT_MAX).map(|(id, _)| *id).collect();
            for id in expired {
                self.buffering.remove(&id);
                self.log(format!("{} is still buffering; continuing without them", self.name_of(id)));
            }
            self.update_waiting();
            self.publish_sync();
        } else if self.connected {
            self.peers.send(HOST_PEER, Msg::Ping { t: now_ms() });
            if self.last_pong.elapsed() > PONG_TIMEOUT {
                self.log("The host is not responding");
                self.connected = false;
                // 切ると Left が来て再接続が始まる
                self.peers.disconnect(HOST_PEER, b"timeout");
            }
        }
        // 古いエコー抑制は捨てる
        if matches!(self.expect_seek, Some((_, at)) if at.elapsed() > Duration::from_secs(15)) {
            self.expect_seek = None;
        }
        (self.ui)(Event::Status(self.status()));
    }

    /// false を返したら終了
    fn on_cmd(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Quit => return false,
            Cmd::OpenPlayer => {
                if !self.player_open {
                    self.want_player = Some(true);
                }
            }
            Cmd::Rename(name) => {
                if self.is_host {
                    self.rename_member(HOST_PEER, &name);
                } else if self.connected {
                    self.peers.send(HOST_PEER, Msg::Rename { name });
                } else {
                    self.log("Not connected to the host; cannot change your name now");
                }
            }
            Cmd::SetQuality(q) => {
                if self.opts.max_height != q {
                    self.opts.max_height = q;
                    self.reload_for_quality();
                }
            }
            Cmd::Chat(text) => {
                let text = clean(&text, MAX_CHAT);
                if text.is_empty() {
                    return true;
                }
                self.mpv.osd(&format!("{}: {}", self.name, text));
                (self.ui)(Event::Chat { name: self.name.clone(), text: text.clone(), mine: true });
                self.publish(Msg::Chat { name: self.name.clone(), text });
            }
            Cmd::Load(input) => {
                if input.trim().is_empty() {
                    return true;
                }
                let (source, local) = local_source(&input, None);
                if self.is_host {
                    self.host_load(source, local, self.name.clone());
                } else if local.is_some() {
                    self.log("Only the host can share local files. Send a URL instead.");
                } else if self.connected {
                    self.log(format!("Asked the host to play {}", source.label()));
                    self.peers.send(HOST_PEER, Msg::Load { source, epoch: 0, by: self.name.clone() });
                } else {
                    self.log("Not connected to the host; cannot change the video");
                }
            }
        }
        true
    }
}

/// 起動中の mpv
struct Player {
    rx: UnboundedReceiver<MpvEv>,
    child: Child,
    _sock: SockGuard,
}

/// mpv の次のイベント。None なら mpv が終了した。mpv がなければずっと待つ
async fn player_event(p: &mut Option<Player>) -> Option<MpvEv> {
    let Some(p) = p else { return std::future::pending().await };
    tokio::select! {
        ev = p.rx.recv() => ev.filter(|e| !matches!(e, MpvEv::Quit)),
        _ = p.child.wait() => None,
    }
}

async fn run_session(
    mut s: Session,
    player: Player,
    mut net_rx: UnboundedReceiver<NetEv>,
    mut int_rx: UnboundedReceiver<Internal>,
    mut cmds: UnboundedReceiver<Cmd>,
) -> Result<()> {
    let mut player = Some(player);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            ev = player_event(&mut player) => match ev {
                Some(ev) => s.on_mpv(ev),
                None => {
                    // mpv のウィンドウが閉じられた。セッションは続ける
                    if let Some(mut p) = player.take() {
                        let _ = p.child.kill().await;
                    }
                    s.on_player_closed();
                    (s.ui)(Event::Status(s.status()));
                }
            },
            Some(ev) = net_rx.recv() => s.on_net(ev),
            Some(ev) = int_rx.recv() => s.on_internal(ev),
            cmd = cmds.recv() => match cmd {
                Some(c) => if !s.on_cmd(c) { break },
                None => break, // UI が終了した
            },
            _ = tick.tick() => s.tick(),
        }
        // mpv を開き直す（新しい動画が来た / 開き直しを頼まれた）
        if let Some(reload) = s.want_player.take() {
            if player.is_none() {
                match spawn_mpv(&s.opts, &s.ui).await {
                    Ok((mpv, rx, child, sock)) => {
                        player = Some(Player { rx, child, _sock: sock });
                        s.on_player_opened(mpv, reload);
                    }
                    Err(e) => s.log(format!("Could not start mpv: {e:#}")),
                }
                (s.ui)(Event::Status(s.status()));
            }
        }
    }
    s.link = None; // 再接続を止める
    s.peers.close_all(if s.is_host { CLOSE_ROOM_ENDED } else { 0 }, b"bye");
    if let Some(mut p) = player.take() {
        let _ = p.child.kill().await;
    }
    Ok(())
}

// ─────────────────────────── 入口 ───────────────────────────

/// YouTube 高速解決ヘルパーを起動しておく（Python と yt-dlp の読み込みを先に済ませる）
fn start_resolver(opts: &Opts, ui: &Sink) -> Option<Arc<Resolver>> {
    if !opts.fast_youtube {
        return None;
    }
    match ytfast::shared() {
        Ok(r) => Some(r),
        Err(e) => {
            log(ui, format!("[youtube] fast start disabled: {e:#}"));
            None
        }
    }
}

/// ルームを作って再生する。Cmd::Quit で戻る（mpv を閉じてもルームは続く）
pub async fn host(opts: Opts, input: String, ui: Sink, cmds: UnboundedReceiver<Cmd>) -> Result<()> {
    let yt = start_resolver(&opts, &ui);
    let (mpv, mpv_rx, child, sock) = spawn_mpv(&opts, &ui).await?;
    let player = Player { rx: mpv_rx, child, _sock: sock };
    let peers = Peers::default();
    let (net_tx, net_rx) = mpsc::unbounded_channel();
    let (int_tx, int_rx) = mpsc::unbounded_channel();
    let (source, local) = local_source(&input, opts.referer.clone());
    let code = room::generate();
    let ep_builder = endpoint_builder(&opts).alpns(vec![ALPN.to_vec()]).secret_key(room::secret_key(&code));
    let mut s = Session::new(true, opts, mpv, peers.clone(), ui.clone(), int_tx);
    s.yt = yt;
    let serve = s.serve.clone();
    // 動画の読み込み（bilibili の解決など）とネットワークの準備を並行して進める
    let source = s.offer_file(source, &local);
    s.start_load(source, local, 0, false);

    let ep = ep_builder.bind().await.map_err(|e| anyhow!("{e}"))?;
    wait_online(&ep, &ui).await;
    ui(Event::Ticket { code, direct: encode_ticket(&ep.addr()) });
    ui(Event::Members(s.member_list()));

    // 接続受付。参加者として扱うのは Join が来てから（Session が判断する）
    {
        let (ep, ui) = (ep.clone(), ui.clone());
        tokio::spawn(async move {
            let mut next_id: PeerId = 1;
            while let Some(incoming) = ep.accept().await {
                if peers.len() >= MAX_CONNECTIONS {
                    incoming.refuse();
                    continue;
                }
                let id = next_id;
                next_id += 1;
                let (peers, net_tx, ui, serve) = (peers.clone(), net_tx.clone(), ui.clone(), serve.clone());
                tokio::spawn(async move {
                    let res: Result<()> = async {
                        let conn = incoming.await.map_err(|e| anyhow!("{e}"))?;
                        // 最初のストリームが制御用（Join など）、後から開かれるものはファイルの要求
                        let (send, recv) = conn.accept_bi().await.map_err(|e| anyhow!("{e}"))?;
                        run_stream(id, conn.clone(), recv, send, peers.clone(), net_tx, ui.clone());
                        // 参加しないまま枠を使い続ける接続は切る
                        {
                            let (peers, serve) = (peers.clone(), serve.clone());
                            tokio::spawn(async move {
                                tokio::time::sleep(JOIN_TIMEOUT).await;
                                if !serve.lock().unwrap().members.contains(&id) {
                                    peers.disconnect(id, b"no join");
                                }
                            });
                        }
                        tokio::spawn(fileshare::serve_conn(conn, id, serve));
                        Ok(())
                    }
                    .await;
                    if let Err(e) = res {
                        log(&ui, format!("[warn] connection error: {e}"));
                    }
                });
            }
        });
    }

    let r = run_session(s, player, net_rx, int_rx, cmds).await;
    ep.close().await;
    r
}

/// ルームコードかチケットで参加する。Cmd::Quit で戻る（mpv を閉じてもルームは続く）
pub async fn join(opts: Opts, ticket: String, ui: Sink, cmds: UnboundedReceiver<Cmd>) -> Result<()> {
    let addr = parse_join(&ticket)?;
    let yt = start_resolver(&opts, &ui);
    let ep = endpoint_builder(&opts).bind().await.map_err(|e| anyhow!("{e}"))?;
    let peers = Peers::default();
    let (net_tx, mut net_rx) = mpsc::unbounded_channel();

    // ホストが DNS に登録し終える前だと見つからないので、少し粘る
    log(&ui, "Looking for the room…");
    let mut attempt = 0;
    loop {
        attempt += 1;
        match connect_host(&ep, addr.clone(), &opts.name, &peers, &net_tx, &ui).await {
            Ok(()) => break,
            Err(e) if attempt < 4 => {
                log(&ui, format!("{e:#}. Retrying (the host may still be starting)…"));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            Err(e) => return Err(e.context("could not reach the room. Check the room code")),
        }
    }

    // 最初の Hello を待つ
    let (source, epoch, you) = loop {
        match tokio::time::timeout(Duration::from_secs(15), net_rx.recv()).await {
            Ok(Some(NetEv::Msg(_, Msg::Hello { proto, version, source, epoch, you }))) => {
                match source.filter(|_| proto == PROTO) {
                    Some(s) => break (s, epoch, you),
                    None => {
                        let v = if version.is_empty() {
                            "an older version".to_string()
                        } else {
                            format!("v{}", clean(&version, 20))
                        };
                        bail!("The host runs {v} and you run v{VERSION}. Please use the same version.");
                    }
                }
            }
            Ok(Some(NetEv::Msg(_, Msg::Reject { reason }))) => bail!("Cannot join: {}", clean(&reason, 300)),
            Ok(Some(NetEv::Left { .. })) | Ok(None) => bail!("The host disconnected"),
            Ok(Some(_)) => continue,
            Err(_) => bail!("No response from the host"),
        }
    };

    // 自分で Referer を指定していればそちらを優先
    let source = match source {
        Source::Url { url, referer } => Source::Url { url, referer: opts.referer.clone().or(referer) },
        s => s,
    };
    let (mpv, mpv_rx, child, sock) = spawn_mpv(&opts, &ui).await?;
    let player = Player { rx: mpv_rx, child, _sock: sock };
    let (int_tx, int_rx) = mpsc::unbounded_channel();
    let host_conn: fileshare::HostConn = {
        let peers = peers.clone();
        Arc::new(move || peers.0.lock().unwrap().get(&HOST_PEER).map(|p| p.conn.clone()))
    };
    let proxy = match Proxy::start(host_conn).await {
        Ok(p) => Some(p),
        Err(e) => {
            log(&ui, format!("[warn] {e:#}; files streamed by the host cannot be played"));
            None
        }
    };
    let mut s = Session::new(false, opts, mpv, peers, ui, int_tx);
    s.yt = yt;
    s.proxy = proxy;
    if !you.is_empty() {
        s.name = clean(&you, MAX_NAME + 4);
    }
    s.link = Some(Link { ep: ep.clone(), addr, net_tx, task: None });
    // 参加時の読み込みでは他の人を待たせない
    s.start_remote_load(source, epoch, false);
    let r = run_session(s, player, net_rx, int_rx, cmds).await;
    ep.close().await;
    r
}

/// 既定の表示名。OS のユーザー名は本名などが入っていることがあるので使わず、ランダムな 2 語にする
pub fn default_name() -> String {
    room::random_words(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_accepts_full_command() {
        let addr = EndpointAddr::new(iroh::SecretKey::generate().public());
        let t = encode_ticket(&addr);
        assert_eq!(decode_ticket(&t).unwrap(), addr);
        assert_eq!(decode_ticket(&format!("  mpvsync join {t}\n")).unwrap(), addr);
        assert_eq!(decode_ticket(&format!("sammen join {t}")).unwrap(), addr);
    }

    #[test]
    fn join_accepts_room_codes() {
        let code = room::generate();
        assert!(is_ticket(&code));
        assert_eq!(parse_join(&format!("sammen join {code}")).unwrap().id, room::endpoint_id(&code));
        assert!(!is_ticket("https://example.com/video"));
    }

    #[test]
    fn names_are_unique_and_clean() {
        assert_eq!(unique_name("a", &["b"]), "a");
        assert_eq!(unique_name("a", &["a"]), "a(2)");
        assert_eq!(unique_name("a", &["a", "a(2)"]), "a(3)");
        assert_eq!(unique_name("  ", &[]), "anon");
        assert_eq!(unique_name("a\nb\u{7}", &[]), "ab");
        assert_eq!(unique_name(&"x".repeat(100), &[]).chars().count(), MAX_NAME + 1);
    }

    #[test]
    fn user_speed_removes_drift_factor() {
        assert_eq!(user_speed(1.1, 1.0, 1.0), 1.1);
        // 1.03 倍で補正中に mpv の ] (×1.1) を押した
        assert_eq!(user_speed(1.03 * 1.1, 1.03, 1.0), 1.1);
        assert_eq!(user_speed(1.5 * 0.98 * 2.0, 1.5 * 0.98, 1.5), 3.0);
        // 1.0066 倍で補正中に set speed 1.5（値そのもの）
        assert_eq!(user_speed(1.5, 1.0066, 1.0), 1.5);
        // ] を 2 回 (1.21) 押したとき
        assert_eq!(user_speed(1.21 * 1.02, 1.1 * 1.02, 1.1), 1.21);
    }

    #[test]
    fn old_hello_is_a_version_mismatch() {
        // v0: proto なし / v1: source なし
        for j in [r#"{"type":"hello","url":"u"}"#, r#"{"type":"hello","proto":1,"url":"u"}"#] {
            let m: Msg = serde_json::from_str(j).unwrap();
            assert!(matches!(m, Msg::Hello { source: None, .. }));
        }
    }

    #[test]
    fn remote_sources_are_restricted() {
        let url = |u: &str| Source::Url { url: u.into(), referer: None };
        assert!(url("https://youtube.com/watch?v=x").check_remote(false).is_ok());
        assert!(url("http://a/b.m3u8").check_remote(false).is_ok());
        for bad in ["/etc/passwd", "file:///etc/passwd", "av://lavfi:testsrc", "fd://0", "edl://a", "ytdl://x"] {
            assert!(url(bad).check_remote(true).is_err(), "{bad}");
        }
        let file = |n: &str| Source::File { name: n.into(), size: 1, stream: true };
        assert!(file("movie.mkv").check_remote(false).is_ok());
        for bad in ["../x", "a/b", "..", "", "a\\b"] {
            assert!(file(bad).check_remote(false).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_files_are_shared_by_name() {
        let dir = std::env::temp_dir().join(format!("sammen-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let f = dir.join("sub").join("ep 01.mkv");
        std::fs::write(&f, b"12345").unwrap();
        let (src, local) = local_source(f.to_str().unwrap(), None);
        assert_eq!(src, Source::File { name: "ep 01.mkv".into(), size: 5, stream: false });
        assert!(local.is_some());
        assert_eq!(find_file(std::slice::from_ref(&dir), "ep 01.mkv", 5), Some((f.clone(), true)));
        assert_eq!(find_file(std::slice::from_ref(&dir), "ep 01.mkv", 9), Some((f.clone(), false)));
        assert_eq!(find_file(std::slice::from_ref(&dir), "nope.mkv", 5), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn private_urls_are_refused_unless_allowed() {
        let url = |u: &str| Source::Url { url: u.into(), referer: None };
        for bad in [
            "http://127.0.0.1:8080/x",
            "http://localhost/x",
            "http://192.168.1.1/",
            "http://10.0.0.5/a.mp4",
            "http://172.16.0.1/",
            "http://100.101.102.103/", // Tailscale
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:192.168.0.1]/",
            "http://nas.local/v.mkv",
            "http://router.lan/",
            "http://0x7f000001/",
            "http://2130706433/",
        ] {
            assert!(url(bad).check_remote(false).is_err(), "{bad}");
            assert!(url(bad).check_remote(true).is_ok(), "{bad}");
        }
        for ok in ["http://8.8.8.8/", "https://example.com/", "http://[2001:db8::1]/", "https://local.example.com/"] {
            assert!(url(ok).check_remote(false).is_ok(), "{ok}");
        }
    }

    #[test]
    fn default_name_is_not_the_login_name() {
        let n = default_name();
        assert_eq!(n.split('-').count(), 2);
        assert!(std::env::var("USER").map_or(true, |u| u != n));
    }

    #[test]
    fn old_file_sources_are_not_streamed() {
        let s: Source = serde_json::from_str(r#"{"kind":"file","name":"a.mkv","size":3}"#).unwrap();
        assert_eq!(s, Source::File { name: "a.mkv".into(), size: 3, stream: false });
    }

    #[test]
    fn clean_strips_controls_and_limits() {
        assert_eq!(clean(" a\u{1b}[31mb\n ", 10), "a[31mb");
        assert_eq!(clean("abcdef", 3), "abc…");
    }

    #[test]
    fn browser_candidates_become_mpv_options() {
        let mut p = browser::Plan {
            desc: "HLS".into(),
            mode: browser::Mode::Ytdl,
            video: "https://cdn.example/a,b.m3u8".into(),
            audio: None,
            source: vec![],
            referer: "https://example.com/?a=1,exec=x".into(),
            origin: Some("https://example.com".into()),
            user_agent: "UA (KHTML, like Gecko)".into(),
            hls_bitrate: Some("max".into()),
        };
        let m = browser_media(&p, "t", Path::new("/run/c"));
        assert_eq!(m.target, "ytdl://https://cdn.example/a,b.m3u8");
        // カンマ入りの値が別のオプションとして読まれない
        let raw = m.options["ytdl-raw-options"].as_str().unwrap();
        assert!(raw.contains("referer=%31%https://example.com/?a=1,exec=x,user-agent=%22%UA"), "{raw}");
        p.mode = browser::Mode::Direct;
        let m = browser_media(&p, "t", Path::new("/run/c"));
        assert_eq!(m.options["script-opts-append"], "ytdl_hook-exclude=^cdn%.example");
        // プロキシ経由なら Cookie などは渡さない
        p.mode = browser::Mode::Browser;
        let m = browser_media(&p, "t", Path::new("/run/c"));
        assert!(m.via_browser && !m.options.contains_key("cookies-file") && !m.options.contains_key("referrer"));
    }
}
