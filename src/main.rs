//! sammen の CLI 版。同期ロジックは `sammen::session` にある。

use std::sync::{Arc, Mutex};

use anyhow::Result;
use clap::{Parser, Subcommand};
use sammen::session::{self, Cmd, Event, Opts, Sink, Status};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(about = "Watch videos together in sync with mpv, peer-to-peer", version)]
struct Cli {
    #[command(subcommand)]
    cmd: CliCmd,
    /// Your display name in the room
    #[arg(long, global = true)]
    name: Option<String>,
    /// Let yt-dlp use cookies from this browser (e.g. firefox, chromium)
    #[arg(long, global = true)]
    cookies_from_browser: Option<String>,
    /// bilibili SESSDATA cookie (for 1080p and above)
    #[arg(long, global = true, env = "BILI_SESSDATA", hide_env_values = true)]
    sessdata: Option<String>,
    /// Force a bilibili CDN host (e.g. upos-sz-mirrorali.bilivideo.com)
    #[arg(long, global = true)]
    cdn: Option<String>,
    /// HTTP Referer, if the video server needs one (shared with guests)
    #[arg(long, global = true)]
    referer: Option<String>,
    /// Extra argument for mpv (repeatable, e.g. --mpv-arg=--hwdec=auto)
    #[arg(long = "mpv-arg", global = true, allow_hyphen_values = true)]
    mpv_args: Vec<String>,
    /// Folder to search for local files shared by the host (repeatable; ~/Videos and ~/Downloads are always searched)
    #[arg(long = "media-dir", global = true)]
    media_dirs: Vec<String>,
    /// Connect through the relay only, so other people never see your IP address (slightly higher latency)
    #[arg(long, global = true)]
    relay_only: bool,
    /// Host: let guests change the video (only http/https URLs are accepted)
    #[arg(long, global = true)]
    allow_guest_load: bool,
    /// Open links from the network that point to localhost or your LAN (e.g. http://192.168.1.10/…)
    #[arg(long, global = true)]
    allow_private_urls: bool,
    /// Host: do not stream local files to guests who don't have the same file
    #[arg(long, global = true)]
    no_stream_files: bool,
    /// Use mpv's own yt-dlp for YouTube instead of the faster resident resolver
    #[arg(long, global = true)]
    no_fast_youtube: bool,
    /// Do not use a hidden Chromium to find videos on sites yt-dlp does not support
    #[arg(long, global = true)]
    no_browser: bool,
    /// Show that browser window, for sites where you have to press play yourself
    #[arg(long, global = true, conflicts_with = "no_browser")]
    show_browser: bool,
    /// Maximum video quality for YouTube and other yt-dlp sites: best, 2160, 1440, 1080, 720, 480 or 360
    #[arg(long, global = true, default_value = "1080", value_parser = parse_quality)]
    quality: ::std::option::Option<u32>,
}

fn parse_quality(s: &str) -> Result<Option<u32>, String> {
    let s = s.trim().trim_end_matches(['p', 'P']);
    if s.eq_ignore_ascii_case("best") {
        return Ok(None);
    }
    match s.parse::<u32>() {
        Ok(h) if session::QUALITIES.contains(&h) => Ok(Some(h)),
        _ => Err("use best, 2160, 1440, 1080, 720, 480 or 360".into()),
    }
}

#[derive(Subcommand)]
enum CliCmd {
    /// Create a room and play a URL or a local file
    Host { url: String },
    /// Join a room with its room code (or a direct ticket)
    Join { code: String },
}

const HELP: &str =
    "Type to chat · /load <url|file> change video · /open reopen the player · /name <new name> · /quality <best|1080|…> · /who · /status · /ticket · /quit";

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let opts = Opts {
        name: cli.name.unwrap_or_else(session::default_name),
        cookies_from_browser: cli.cookies_from_browser,
        sessdata: cli.sessdata,
        cdn: cli.cdn,
        referer: cli.referer,
        mpv_args: cli.mpv_args,
        media_dirs: cli.media_dirs,
        relay_only: cli.relay_only,
        allow_guest_load: cli.allow_guest_load,
        stream_files: !cli.no_stream_files,
        allow_private_urls: cli.allow_private_urls,
        fast_youtube: !cli.no_fast_youtube,
        browser: !cli.no_browser,
        show_browser: cli.show_browser,
        max_height: cli.quality,
        capture_mpv_log: false,
    };

    // 最新の状態（/status /who /ticket 用）
    let last = Arc::new(Mutex::new(Status::default()));
    let members = Arc::new(Mutex::new(Vec::<String>::new()));
    let direct = Arc::new(Mutex::new(None::<String>));
    let ui: Sink = {
        let (last, members, direct) = (last.clone(), members.clone(), direct.clone());
        Arc::new(move |ev| match ev {
            Event::Log(s) => eprintln!("{s}"),
            Event::Notice(s) => eprintln!("* {s}"),
            Event::MpvLog(_) => {}
            Event::Ticket { code, direct: d } => {
                println!("\nRoom code — send this to your friends:\n\n    sammen join {code}\n\n{HELP}");
                *direct.lock().unwrap() = Some(d);
            }
            Event::Playing(what) => println!("Now playing: {what}"),
            Event::Chat { name, text, mine: false } => println!("<{name}> {text}"),
            Event::Chat { .. } => {}
            Event::Members(m) => *members.lock().unwrap() = m,
            Event::Status(s) => *last.lock().unwrap() = s,
        })
    };

    // 標準入力 → コマンド
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    // Ctrl+C / SIGTERM でも普通に終了する（ソケットの片付けやホストの「終了」通知のため）
    {
        let cmd_tx = cmd_tx.clone();
        tokio::spawn(async move {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            let term = async {
                match term.as_mut() {
                    Some(t) => _ = t.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term => {}
            }
            let _ = cmd_tx.send(Cmd::Quit);
        });
    }
    tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = stdin.next_line().await {
            match line.trim() {
                "" => {}
                "/quit" | "/q" => {
                    let _ = cmd_tx.send(Cmd::Quit);
                    break;
                }
                "/help" => println!("{HELP}"),
                "/open" => {
                    let _ = cmd_tx.send(Cmd::OpenPlayer);
                }
                "/status" => {
                    let s = *last.lock().unwrap();
                    println!(
                        "{} {}{}  speed {:.2}x  rtt {:.0}ms  {} watching{}{}{}",
                        if s.paused { "paused" } else { "playing" },
                        session::fmt_time(s.pos),
                        s.duration.map(|d| format!(" / {}", session::fmt_time(d))).unwrap_or_default(),
                        s.speed,
                        s.rtt * 1000.0,
                        s.people,
                        if s.waiting { "  (waiting for buffering)" } else { "" },
                        if s.connected { "" } else { "  (reconnecting)" },
                        if s.player_closed { "  (player closed — /open to reopen)" } else { "" },
                    );
                }
                "/who" => println!("In the room: {}", members.lock().unwrap().join(", ")),
                "/ticket" => match &*direct.lock().unwrap() {
                    Some(d) => println!(
                        "Direct ticket (works without the room-code lookup, but contains your IP addresses):\n\n    sammen join {d}\n"
                    ),
                    None => println!("Only the host has a ticket"),
                },
                l if l.starts_with("/load ") => {
                    let _ = cmd_tx.send(Cmd::Load(l["/load ".len()..].trim().to_string()));
                }
                "/load" => println!("Usage: /load <url or file>"),
                l if l.starts_with("/name ") => {
                    let _ = cmd_tx.send(Cmd::Rename(l["/name ".len()..].trim().to_string()));
                }
                "/name" => println!("Usage: /name <new name>"),
                l if l.starts_with("/quality ") => match parse_quality(l["/quality ".len()..].trim()) {
                    Ok(q) => {
                        let _ = cmd_tx.send(Cmd::SetQuality(q));
                    }
                    Err(e) => println!("{e}"),
                },
                "/quality" => println!("Usage: /quality <best|2160|1440|1080|720|480|360>"),
                l if l.starts_with('/') => println!("Unknown command. {HELP}"),
                l => {
                    let _ = cmd_tx.send(Cmd::Chat(l.to_string()));
                }
            }
        }
        // stdin が閉じてもセッションは続ける（送信側を持ち続ける）
        std::future::pending::<()>().await;
    });

    match cli.cmd {
        CliCmd::Host { url } => session::host(opts, url, ui, cmd_rx).await,
        CliCmd::Join { code } => {
            println!("{HELP}");
            session::join(opts, code, ui, cmd_rx).await
        }
    }
}
