//! JavaScript で動画を読み込むページを、隠れた Chromium で開いて動画の URL を探す。
//!
//! yt-dlp でも HTML の検索（scan.rs）でも開けなかったときの最後の手段。実際の処理は
//! `browser.py`（Playwright）が行い、ここでは起動と受け渡しだけをする。
//! 直接では取れない動画のために、再生が終わるまでブラウザを開いておき、その中の fetch() 経由で
//! mpv に渡すことがある（`Mode::Browser`）。`Grab` を捨てるとブラウザも閉じる。

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};

const SCRIPT: &str = include_str!("browser.py");
/// 動画が見つかるのを待つ秒数（ブラウザを表示するときは、自分で操作する時間を取る）
const WAIT: u32 = 20;
const WAIT_HEADED: u32 = 90;

/// 候補の開き方
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// mpv が直接 CDN から取る
    Direct,
    /// ヘルパーのプロキシとブラウザを通す
    Browser,
    /// マニフェストの URL を yt-dlp に渡す
    Ytdl,
}

/// 再生の候補（試す順に並んでいる）
#[derive(Clone, Debug, Deserialize)]
pub struct Plan {
    pub desc: String,
    pub mode: Mode,
    pub video: String,
    pub audio: Option<String>,
    /// プロキシを通す前の、本当の URL
    pub source: Vec<String>,
    pub referer: String,
    pub origin: Option<String>,
    pub user_agent: String,
    pub hls_bitrate: Option<String>,
}

pub struct Request<'a> {
    pub url: &'a str,
    pub referer: Option<&'a str>,
    /// ページの中から自分の PC や LAN へのアクセスを許すか
    pub allow_private: bool,
    /// ブラウザのウィンドウを表示する
    pub headed: bool,
    pub max_height: Option<u32>,
}

/// 開いているブラウザと、mpv に渡す Cookie のファイル
pub struct Grab {
    /// 閉じるとヘルパーがブラウザを片付けて終わる
    stdin: Mutex<Option<ChildStdin>>,
    pub cookies: PathBuf,
}

impl Grab {
    /// ブラウザを閉じる（Cookie のファイルは、mpv がシークなどで読み直せるように残す）
    pub fn close_browser(&self) {
        self.stdin.lock().unwrap().take();
    }
}

impl Drop for Grab {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cookies);
    }
}

pub struct Found {
    pub title: String,
    pub plans: Vec<Plan>,
    pub grab: Grab,
}

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    title: String,
    cookies: String,
    plans: Vec<Plan>,
}

/// Cookie を自分だけが読めるファイルに書く
fn write_cookies(text: &str) -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("sammen-{}-{}.cookies", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    f.write_all(text.as_bytes())?;
    Ok(path)
}

/// ページをブラウザで開いて動画を探す。途中経過は log に流す
pub async fn grab(req: Request<'_>, log: impl Fn(String) + Send + 'static) -> Result<Found> {
    let mut c = Command::new("python3");
    c.arg("-I").arg("-c").arg(SCRIPT);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = c.spawn().context("could not start python3")?;
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    let wait = if req.headed { WAIT_HEADED } else { WAIT };
    let line = json!({
        "url": req.url,
        "referer": req.referer,
        "allow_private": req.allow_private,
        "headed": req.headed,
        "max_height": req.max_height,
        "wait": wait,
    });
    stdin.write_all(format!("{line}\n").as_bytes()).await.context("the browser helper exited")?;

    // ページの読み込み（最大 30 秒）と、見つけたものの確認の分を足して待つ
    let reply = tokio::time::timeout(Duration::from_secs(u64::from(wait) + 120), async {
        while let Some(line) = lines.next_line().await? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(s) = v["log"].as_str() {
                log(s.to_owned());
                continue;
            }
            return match v["ok"].as_bool() {
                Some(true) => Ok(serde_json::from_value::<Reply>(v)?),
                _ => Err(anyhow!(v["error"].as_str().unwrap_or("unknown error").to_owned())),
            };
        }
        bail!("the browser helper exited")
    })
    .await
    .map_err(|_| anyhow!("timed out"))??;

    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(s) = serde_json::from_str::<Value>(&line).ok().as_ref().and_then(|v| v["log"].as_str()) {
                log(s.to_owned());
            }
        }
        let _ = child.wait().await;
    });
    let cookies = write_cookies(&reply.cookies).context("could not save the cookies for mpv")?;
    Ok(Found {
        title: reply.title,
        plans: reply.plans,
        grab: Grab { stdin: Mutex::new(Some(stdin)), cookies },
    })
}
