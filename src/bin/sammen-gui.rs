//! sammen の GUI 版（egui）。動画は mpv のウィンドウに出し、
//! この小さなウィンドウではルームの作成/参加・ルームコードの共有・チャットだけを扱う。
//! 表示は英語で統一している。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::{Arc, mpsc};

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, RichText, Stroke, TextStyle, Ui,
};
use sammen::session::{self, Cmd, Event, Opts, Sink, Status, fmt_time};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

/// 旧名（mpvsync）のころの設定を新しい場所へ移す
fn migrate_storage() {
    if let (Some(old), Some(new)) = (eframe::storage_dir("mpvsync"), eframe::storage_dir("sammen")) {
        if old.is_dir() && !new.exists() {
            let _ = std::fs::rename(&old, &new);
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("sammen")
            .with_app_id("sammen")
            .with_inner_size([540.0, 720.0])
            .with_min_inner_size([420.0, 520.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    migrate_storage();
    eframe::run_native(
        // 設定の保存場所の名前（~/.local/share/sammen）
        "sammen",
        options,
        Box::new(|cc| {
            let form = cc
                .storage
                .and_then(|s| eframe::get_value::<Form>(s, eframe::APP_KEY))
                .unwrap_or_default();
            let mut app = App::new(form);
            // YouTube 用のヘルパーを先に起動しておく（最初の動画が速く始まる）
            if app.form.fast_youtube {
                app.rt.spawn(async {
                    let _ = sammen::ytfast::shared();
                });
            }
            // sammen-gui <URL|ファイル|ルームコード> で入力欄を埋めておく
            if let Some(arg) = std::env::args().nth(1) {
                app.prefill(&arg);
            }
            Ok(Box::new(app))
        }),
    )
}

// ─────────────────────────── 見た目 ───────────────────────────

/// 画面の色。テーマごとに 1 組
#[derive(Clone, Copy)]
struct Palette {
    light: bool,
    bg: Color32,
    surface: Color32,
    surface2: Color32,
    border: Color32,
    hover: Color32,
    active: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    /// accent の上に載せる文字の色
    on_accent: Color32,
    green: Color32,
    amber: Color32,
    red: Color32,
}

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// 暗い背景のテーマ（水色・赤・紫・緑）の共通部分
const fn dark(accent: u32, on_accent: u32) -> Palette {
    Palette {
        light: false,
        bg: rgb(0x121419),
        surface: rgb(0x1b1e25),
        surface2: rgb(0x252933),
        border: rgb(0x2f3441),
        hover: rgb(0x2e333f),
        active: rgb(0x363c4a),
        text: rgb(0xe6e8ee),
        muted: rgb(0x8b92a3),
        accent: rgb(accent),
        on_accent: rgb(on_accent),
        green: rgb(0x4cc38a),
        amber: rgb(0xf0b54a),
        red: rgb(0xf06a6a),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Theme {
    Cyan,
    Red,
    #[default]
    Purple,
    Green,
    Black,
    White,
}

impl Theme {
    const ALL: [Theme; 6] = [Theme::Cyan, Theme::Red, Theme::Purple, Theme::Green, Theme::Black, Theme::White];

    fn label(self) -> &'static str {
        match self {
            Theme::Cyan => "Cyan",
            Theme::Red => "Red",
            Theme::Purple => "Purple",
            Theme::Green => "Green",
            Theme::Black => "Black",
            Theme::White => "White",
        }
    }

    fn palette(self) -> Palette {
        match self {
            Theme::Cyan => dark(0x4fd1e8, 0x061a1f),
            Theme::Red => dark(0xff6b7f, 0x1f080c),
            Theme::Purple => dark(0xa98bff, 0x140d26),
            Theme::Green => dark(0x4cc38a, 0x07180f),
            // 真っ黒な背景に白黒だけ
            Theme::Black => Palette {
                light: false,
                bg: rgb(0x000000),
                surface: rgb(0x0e0e0e),
                surface2: rgb(0x1a1a1a),
                border: rgb(0x2a2a2a),
                hover: rgb(0x262626),
                active: rgb(0x333333),
                text: rgb(0xf0f0f0),
                muted: rgb(0x8c8c8c),
                accent: rgb(0xf0f0f0),
                on_accent: rgb(0x000000),
                green: rgb(0x4cc38a),
                amber: rgb(0xf0b54a),
                red: rgb(0xf06a6a),
            },
            // 白い背景（明るいテーマ）
            Theme::White => Palette {
                light: true,
                bg: rgb(0xf3f4f7),
                surface: rgb(0xffffff),
                surface2: rgb(0xeceef2),
                border: rgb(0xd8dbe2),
                hover: rgb(0xe2e5eb),
                active: rgb(0xd5d9e1),
                text: rgb(0x1d2129),
                muted: rgb(0x687080),
                accent: rgb(0x262a33),
                on_accent: rgb(0xffffff),
                green: rgb(0x1f9d63),
                amber: rgb(0xb7791f),
                red: rgb(0xd64545),
            },
        }
    }
}

/// いま使っているテーマの色（apply_theme で切り替える）
static PALETTE: std::sync::RwLock<Palette> = std::sync::RwLock::new(dark(0xa98bff, 0x140d26));

fn pal() -> Palette {
    *PALETTE.read().unwrap()
}

/// 名前ごとの色（チャットや参加者の点）
const NAME_COLORS: [Color32; 8] = [
    Color32::from_rgb(0x7c, 0x8c, 0xff),
    Color32::from_rgb(0x4c, 0xc3, 0x8a),
    Color32::from_rgb(0xf0, 0xb5, 0x4a),
    Color32::from_rgb(0xf0, 0x7a, 0xb0),
    Color32::from_rgb(0x5c, 0xc8, 0xe0),
    Color32::from_rgb(0xc0, 0x8c, 0xff),
    Color32::from_rgb(0xff, 0x9a, 0x6a),
    Color32::from_rgb(0xa8, 0xd0, 0x5a),
];

fn name_color(name: &str) -> Color32 {
    let h = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    let c = NAME_COLORS[h as usize % NAME_COLORS.len()];
    // 白い背景では淡い色が読みにくいので暗くする
    if pal().light { Color32::from_rgb(c.r() * 3 / 5, c.g() * 3 / 5, c.b() * 3 / 5) } else { c }
}

/// テーマを切り替える（色を入れ替え、egui の見た目にも反映する）
fn apply_theme(ctx: &egui::Context, theme: Theme) {
    let p = theme.palette();
    *PALETTE.write().unwrap() = p;
    let which = if p.light { egui::Theme::Light } else { egui::Theme::Dark };
    ctx.set_theme(which);
    ctx.style_mut_of(which, |s| {
        use egui::FontFamily::{Monospace, Proportional};
        s.text_styles = [
            (TextStyle::Heading, FontId::new(26.0, Proportional)),
            (TextStyle::Body, FontId::new(14.5, Proportional)),
            (TextStyle::Button, FontId::new(14.5, Proportional)),
            (TextStyle::Small, FontId::new(12.0, Proportional)),
            (TextStyle::Monospace, FontId::new(14.0, Monospace)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(12.0, 7.0);
        s.spacing.interact_size.y = 30.0;

        let v = &mut s.visuals;
        v.dark_mode = !p.light;
        v.panel_fill = p.bg;
        v.window_fill = p.surface;
        v.extreme_bg_color = p.surface2;
        v.faint_bg_color = p.surface;
        v.window_stroke = Stroke::new(1.0, p.border);
        v.override_text_color = Some(p.text);
        v.hyperlink_color = p.accent;
        v.warn_fg_color = p.amber;
        v.error_fg_color = p.red;
        v.selection.bg_fill = p.accent.gamma_multiply(0.45);
        v.selection.stroke = Stroke::new(1.0, p.accent);
        let r = CornerRadius::same(8);
        for (w, fill) in [
            (&mut v.widgets.noninteractive, p.surface),
            (&mut v.widgets.inactive, p.surface2),
            (&mut v.widgets.hovered, p.hover),
            (&mut v.widgets.active, p.active),
            (&mut v.widgets.open, p.surface2),
        ] {
            w.corner_radius = r;
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent.gamma_multiply(0.6));
        v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
        v.widgets.active.fg_stroke = Stroke::new(1.0, p.text);
    });
}

/// テーマの選択（色の丸を並べる）。変わったら true
fn theme_picker(ui: &mut Ui, theme: &mut Theme) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for t in Theme::ALL {
            let tp = t.palette();
            let (rect, r) = ui.allocate_exact_size(egui::vec2(58.0, 50.0), egui::Sense::click());
            let center = egui::pos2(rect.center().x, rect.top() + 15.0);
            let painter = ui.painter();
            if *theme == t {
                painter.circle_stroke(center, 15.0, Stroke::new(2.0, pal().accent));
            } else if r.hovered() {
                painter.circle_stroke(center, 15.0, Stroke::new(1.0, pal().muted));
            }
            // 背景色の円に、テーマの強調色の円を重ねる
            painter.circle(center, 11.0, tp.bg, Stroke::new(1.0, pal().border));
            painter.circle_filled(center, 6.5, tp.accent);
            painter.text(
                egui::pos2(rect.center().x, rect.bottom() - 7.0),
                egui::Align2::CENTER_CENTER,
                t.label(),
                FontId::proportional(11.5),
                if *theme == t { pal().text } else { pal().muted },
            );
            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && *theme != t {
                *theme = t;
                changed = true;
            }
        }
    });
    changed
}

fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(pal().surface)
        .stroke(Stroke::new(1.0, pal().border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// 小さな見出し（大文字・薄い色）
fn caption(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text.to_uppercase()).small().color(pal().muted).strong());
}

fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).small().color(pal().muted));
}

/// 色つきの丸いラベル
fn pill(ui: &mut Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(color.gamma_multiply(0.16))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(color));
        });
}

fn primary_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).strong().color(pal().on_accent)).fill(pal().accent).corner_radius(CornerRadius::same(10))
}

/// ラベルつきの 1 行入力
fn field(ui: &mut Ui, label: &str, value: &mut String, hint_text: &str) -> egui::Response {
    ui.label(RichText::new(label).small().color(pal().muted));
    let r = ui.add(egui::TextEdit::singleline(value).hint_text(hint_text).desired_width(f32::INFINITY).margin(Margin::symmetric(10, 7)));
    ui.add_space(2.0);
    r
}

// ─────────────────────────── 入力フォーム（保存される） ───────────────────────────

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
enum Mode {
    #[default]
    Host,
    Join,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Form {
    mode: Mode,
    name: String,
    url: String,
    #[serde(skip)]
    code: String,
    referer: String,
    /// SESSDATA はログイン情報なのでディスクに保存しない
    #[serde(skip)]
    sessdata: String,
    cdn: String,
    cookies_from_browser: String,
    /// 1 行に 1 つ
    mpv_args: String,
    /// 1 行に 1 つ
    media_dirs: String,
    relay_only: bool,
    allow_guest_load: bool,
    /// ホストから来た localhost や LAN の URL も開く
    allow_private_urls: bool,
    /// 参加者が持っていないローカルファイルを配信する
    #[serde(default = "yes")]
    stream_files: bool,
    /// YouTube を常駐 yt-dlp で速く解決する
    #[serde(default = "yes")]
    fast_youtube: bool,
    /// 画質の上限（0 = 最高画質）
    #[serde(default = "default_quality")]
    quality: u32,
    /// URL と Referer を保存するか（何を見たかが残るので既定は保存しない）
    remember_urls: bool,
    /// 画面の色
    theme: Theme,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            mode: Mode::Host,
            name: session::default_name(),
            url: String::new(),
            code: String::new(),
            referer: String::new(),
            sessdata: String::new(),
            cdn: String::new(),
            cookies_from_browser: String::new(),
            mpv_args: String::new(),
            media_dirs: String::new(),
            relay_only: false,
            allow_guest_load: false,
            allow_private_urls: false,
            stream_files: true,
            fast_youtube: true,
            quality: default_quality(),
            remember_urls: false,
            theme: Theme::default(),
        }
    }
}

fn yes() -> bool {
    true
}

fn default_quality() -> u32 {
    1080
}

fn quality_label(q: u32) -> String {
    if q == 0 { "Best available".into() } else { format!("{q}p") }
}

fn opt(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl Form {
    fn opts(&self) -> Opts {
        Opts {
            name: opt(&self.name).unwrap_or_else(session::default_name),
            cookies_from_browser: opt(&self.cookies_from_browser),
            sessdata: opt(&self.sessdata).or_else(|| std::env::var("BILI_SESSDATA").ok()),
            cdn: opt(&self.cdn),
            referer: opt(&self.referer),
            mpv_args: self.mpv_args.lines().filter_map(opt).collect(),
            media_dirs: self.media_dirs.lines().filter_map(opt).collect(),
            relay_only: self.relay_only,
            allow_guest_load: self.allow_guest_load,
            allow_private_urls: self.allow_private_urls,
            stream_files: self.stream_files,
            fast_youtube: self.fast_youtube,
            max_height: (self.quality != 0).then_some(self.quality),
            capture_mpv_log: true,
        }
    }

    /// ディスクに保存する形（設定によって URL を消す）
    fn for_storage(&self) -> Self {
        let mut f = self.clone();
        if !f.remember_urls {
            f.url.clear();
            f.referer.clear();
        }
        f
    }
}

// ─────────────────────────── 実行中のセッション ───────────────────────────

enum UiMsg {
    Ev(Event),
    Ended(Result<(), String>),
}

enum Line {
    Chat { name: String, text: String, mine: bool },
    Notice(String),
    Log(String),
    Mpv(String),
}

struct Running {
    is_host: bool,
    cmd_tx: UnboundedSender<Cmd>,
    rx: mpsc::Receiver<UiMsg>,
    code: Option<String>,
    direct: Option<String>,
    playing: Option<String>,
    members: Vec<String>,
    status: Status,
    lines: Vec<Line>,
    input: String,
    /// 動画切り替えの入力欄
    load: String,
    show_mpv: bool,
    /// コピーしたことを少しの間表示する
    copied: Option<(&'static str, f64)>,
    /// Some なら終了済み（Err はエラー内容）
    ended: Option<Result<(), String>>,
    /// 設定（名前・画質・テーマ）を開いている
    show_settings: bool,
    /// 名前の変更の入力欄
    name_edit: String,
}

impl Running {
    fn pump(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                UiMsg::Ev(Event::Log(s)) => self.lines.push(Line::Log(s)),
                UiMsg::Ev(Event::Notice(s)) => self.lines.push(Line::Notice(s)),
                UiMsg::Ev(Event::MpvLog(s)) => self.lines.push(Line::Mpv(s)),
                UiMsg::Ev(Event::Ticket { code, direct }) => {
                    self.lines.push(Line::Notice("Room is open. Share the room code with your friends".into()));
                    self.code = Some(code);
                    self.direct = Some(direct);
                }
                UiMsg::Ev(Event::Playing(u)) => self.playing = Some(u),
                UiMsg::Ev(Event::Chat { name, text, mine }) => self.lines.push(Line::Chat { name, text, mine }),
                UiMsg::Ev(Event::Members(m)) => self.members = m,
                UiMsg::Ev(Event::Status(s)) => self.status = s,
                UiMsg::Ended(r) => {
                    self.lines.push(match &r {
                        Ok(()) => Line::Notice("Session ended".into()),
                        Err(e) => Line::Log(format!("Error: {e}")),
                    });
                    self.ended = Some(r);
                }
            }
        }
        // ログが増えすぎないように
        if self.lines.len() > 3000 {
            self.lines.drain(..self.lines.len() - 3000);
        }
    }
}

// ─────────────────────────── キャラクター ───────────────────────────

/// 画面に出すキャラクター（chibi-all.zip から。幅 240px に縮小して埋め込む）
const CHIBI: &[&[u8]] = &[
    include_bytes!("../../assets/chibi/chibi-angry.png"),
    include_bytes!("../../assets/chibi/chibi-crying.png"),
    include_bytes!("../../assets/chibi/chibi-heart.png"),
    include_bytes!("../../assets/chibi/chibi-shy.png"),
    include_bytes!("../../assets/chibi/chibi-sleepy.png"),
    include_bytes!("../../assets/chibi/chibi-smile.png"),
    include_bytes!("../../assets/chibi/chibi-smug.png"),
    include_bytes!("../../assets/chibi/chibi-straight-closed.png"),
    include_bytes!("../../assets/chibi/chibi-straight-open.png"),
    include_bytes!("../../assets/chibi/chibi-surprised.png"),
    include_bytes!("../../assets/chibi/chibi-thinking.png"),
    include_bytes!("../../assets/chibi/chibi-wink.png"),
];

/// ランダムに 1 枚選んで表示する。クリックすると別の 1 枚に変わる
struct Chibi {
    index: usize,
    textures: Vec<Option<egui::TextureHandle>>,
}

/// 乱数（見た目にしか使わないので、標準ライブラリのハッシュの種で十分）
fn random_below(n: usize) -> usize {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    (h.finish() % n as u64) as usize
}

impl Chibi {
    fn new() -> Self {
        Self { index: random_below(CHIBI.len()), textures: vec![None; CHIBI.len()] }
    }

    /// 今と違う 1 枚にする
    fn shuffle(&mut self) {
        self.index = (self.index + 1 + random_below(CHIBI.len() - 1)) % CHIBI.len();
    }

    /// 高さ height で表示する。クリックで別の表情に
    fn show(&mut self, ui: &mut Ui, height: f32) {
        let i = self.index;
        let tex = self.textures[i].get_or_insert_with(|| {
            let img = image::load_from_memory_with_format(CHIBI[i], image::ImageFormat::Png)
                .expect("embedded image")
                .to_rgba8();
            let size = [img.width() as usize, img.height() as usize];
            let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
            ui.ctx().load_texture(format!("chibi-{i}"), color, egui::TextureOptions::LINEAR)
        });
        let size = tex.resolution_vec2() * (height / tex.resolution_vec2().y);
        let r = ui.add(egui::Image::new((tex.id(), size)).sense(egui::Sense::click()));
        if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            self.shuffle();
        }
    }
}

// ─────────────────────────── アプリ ───────────────────────────

struct App {
    rt: tokio::runtime::Runtime,
    form: Form,
    running: Option<Running>,
    chibi: Chibi,
    /// 画面に反映済みのテーマ（form.theme と違えば反映し直す）
    applied_theme: Option<Theme>,
}

impl App {
    fn new(form: Form) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("cannot start tokio runtime");
        Self { rt, form, running: None, chibi: Chibi::new(), applied_theme: None }
    }

    fn prefill(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.starts_with("sammen join ") || arg.starts_with("mpvsync join ") || session::is_ticket(arg) {
            self.form.mode = Mode::Join;
            self.form.code = arg.to_string();
        } else {
            self.form.mode = Mode::Host;
            self.form.url = arg.to_string();
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let sink: Sink = {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            Arc::new(move |ev| {
                let _ = tx.send(UiMsg::Ev(ev));
                ctx.request_repaint();
            })
        };
        let opts = self.form.opts();
        let is_host = self.form.mode == Mode::Host;
        let (url, code) = (self.form.url.trim().to_string(), self.form.code.trim().to_string());
        let ctx2 = ctx.clone();
        self.rt.spawn(async move {
            let r = if is_host {
                session::host(opts, url, sink, cmd_rx).await
            } else {
                session::join(opts, code, sink, cmd_rx).await
            };
            let _ = tx.send(UiMsg::Ended(r.map_err(|e| format!("{e:#}"))));
            ctx2.request_repaint();
        });
        self.chibi.shuffle();
        self.running = Some(Running {
            is_host,
            cmd_tx,
            rx,
            code: None,
            direct: None,
            playing: None,
            members: Vec::new(),
            status: Status::default(),
            lines: vec![Line::Log(if is_host { "Starting mpv…" } else { "Joining…" }.into())],
            input: String::new(),
            load: String::new(),
            show_mpv: false,
            copied: None,
            ended: None,
            show_settings: false,
            name_edit: self.form.name.clone(),
        });
    }

    // ───── 開始画面 ─────

    fn setup_ui(&mut self, ui: &mut Ui) {
        let width = ui.available_width().min(460.0);
        let mut go = false;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.set_max_width(width);
                ui.add_space(12.0);
                // タイトル: sammen（ノルウェー語で「一緒に」）の文字の真ん中を画面の中央に置き、
                // キャラクターはその左に添える（キャラクターの分だけ文字が右にずれないように）
                {
                    const IMG_H: f32 = 104.0;
                    const GAP: f32 = 14.0;
                    let title = RichText::new("sammen").size(44.0).strong().color(pal().text);
                    let text_w = egui::WidgetText::from(title.clone())
                        .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, TextStyle::Heading)
                        .size()
                        .x;
                    let img_w = IMG_H * 240.0 / 218.0;
                    let pad = ((ui.available_width() - text_w) / 2.0 - img_w - GAP).max(0.0);
                    ui.horizontal(|ui| {
                        // 部品の間の既定の隙間が入ると計算がずれるので 0 にする
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(pad);
                        self.chibi.show(ui, IMG_H);
                        ui.add_space(GAP);
                        ui.label(title);
                    });
                }
                ui.add_space(10.0);

                let f = &mut self.form;
                // ホスト / 参加 の切り替え
                Frame::new().fill(pal().surface).corner_radius(CornerRadius::same(12)).inner_margin(Margin::same(4)).show(ui, |ui| {
                    ui.columns(2, |cols| {
                        for (col, (mode, label)) in cols.iter_mut().zip([(Mode::Host, "🏠  Host a room"), (Mode::Join, "🔗  Join a room")]) {
                            let on = f.mode == mode;
                            let b = egui::Button::new(RichText::new(label).strong().color(if on { pal().on_accent } else { pal().muted }))
                                .fill(if on { pal().accent } else { Color32::TRANSPARENT })
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(9))
                                .min_size(egui::vec2(col.available_width(), 34.0));
                            if col.add(b).clicked() {
                                f.mode = mode;
                            }
                        }
                    });
                });
                ui.add_space(6.0);

                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    card(ui, |ui| {
                        field(ui, "Your name", &mut f.name, "How others will see you");
                        match f.mode {
                            Mode::Host => {
                                field(ui, "Video", &mut f.url, "YouTube / bilibili URL, or drop a file here");
                            }
                            Mode::Join => {
                                field(ui, "Room code", &mut f.code, "e.g. acorn-blimp-cider-dusk-ember");
                                if !f.code.trim().is_empty() && !session::is_ticket(&f.code) {
                                    ui.label(RichText::new("That doesn't look like a room code (five words)").small().color(pal().amber));
                                }
                            }
                        }
                        // 画質は各自が選ぶ（それぞれ自分で YouTube から取ってくるので、同期には影響しない）
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Max quality").small().color(pal().muted));
                            egui::ComboBox::from_id_salt("quality").selected_text(quality_label(f.quality)).show_ui(ui, |ui| {
                                for q in std::iter::once(0).chain(session::QUALITIES.iter().copied()) {
                                    ui.selectable_value(&mut f.quality, q, quality_label(q));
                                }
                            });
                        })
                        .response
                        .on_hover_text("Your own limit for YouTube and other streaming sites.\nEveryone can pick a different one; it does not affect sync.");
                    });

                    card(ui, |ui| {
                        caption(ui, "Privacy");
                        ui.checkbox(&mut f.relay_only, "Hide my IP address (relay only)");
                        hint(ui, "Traffic goes through an encrypted relay instead of directly between computers. Adds a little latency.");
                        if f.mode == Mode::Host {
                            ui.add_space(4.0);
                            ui.checkbox(&mut f.allow_guest_load, "Let guests change the video");
                            hint(ui, "Guests can only send http(s) links. Local files are shared by name only, never by path.");
                            ui.add_space(4.0);
                            ui.checkbox(&mut f.stream_files, "Stream local files to guests");
                            hint(ui, "Guests who don't have the same file watch it streamed from your computer. Uses your upload bandwidth.");
                        }
                        ui.add_space(4.0);
                        ui.checkbox(&mut f.allow_private_urls, "Allow LAN links");
                        hint(ui, "Open links from others that point to your own computer or home network (e.g. a NAS at 192.168.x.x). Off by default.");
                    });

                    card(ui, |ui| {
                        caption(ui, "Appearance");
                        theme_picker(ui, &mut f.theme);
                    });

                    card(ui, |ui| {
                        egui::CollapsingHeader::new(RichText::new("Advanced").strong()).show(ui, |ui| {
                            field(ui, "Referer", &mut f.referer, "Only if the video server requires it");
                            field(ui, "Browser cookies (yt-dlp)", &mut f.cookies_from_browser, "firefox, chromium, …");
                            ui.label(RichText::new("bilibili SESSDATA").small().color(pal().muted));
                            ui.add(
                                egui::TextEdit::singleline(&mut f.sessdata)
                                    .password(true)
                                    .hint_text("For 1080p and above · never saved")
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 7)),
                            );
                            field(ui, "bilibili CDN", &mut f.cdn, "e.g. upos-sz-mirrorali.bilivideo.com");
                            ui.label(RichText::new("Media folders").small().color(pal().muted));
                            ui.add(
                                egui::TextEdit::multiline(&mut f.media_dirs)
                                    .hint_text("Where to look for files the host shares (one per line)\n~/Videos and ~/Downloads are always searched")
                                    .desired_rows(2)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.label(RichText::new("mpv arguments").small().color(pal().muted));
                            ui.add(
                                egui::TextEdit::multiline(&mut f.mpv_args)
                                    .hint_text("One per line, e.g. --hwdec=auto")
                                    .desired_rows(2)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.checkbox(&mut f.fast_youtube, "Fast YouTube start")
                                .on_hover_text("Keeps yt-dlp loaded in the background and uses YouTube clients\nthat skip the slow JavaScript challenge: videos start in a few seconds.");
                            ui.checkbox(&mut f.remember_urls, "Remember the video URL and referer");
                        });
                    });
                });

                ui.add_space(8.0);
                let ready = match f.mode {
                    Mode::Host => !f.url.trim().is_empty(),
                    Mode::Join => session::is_ticket(&f.code),
                };
                let label = if f.mode == Mode::Host { "▶  Start room" } else { "▶  Join room" };
                go = ui.add_enabled(ready, primary_button(label).min_size(egui::vec2(width, 42.0))).clicked();
                ui.add_space(18.0);
            });
        });
        if go {
            let ctx = ui.ctx().clone();
            self.start(&ctx);
        }
    }

    // ───── セッション画面 ─────

    fn session_ui(&mut self, ui: &mut Ui) {
        let Some(r) = self.running.as_mut() else { return };
        let chibi = &mut self.chibi;
        let form = &mut self.form;
        let mut back = false;
        let now = ui.input(|i| i.time);

        egui::Panel::top("header")
            .frame(Frame::new().fill(pal().bg).inner_margin(Margin { left: 14, right: 14, top: 12, bottom: 6 }))
            .show_separator_line(false)
            .show(ui, |ui| {
                // 1 行目: 役割・状態・終了ボタン
                ui.horizontal(|ui| {
                    if r.is_host { pill(ui, "HOST", pal().accent) } else { pill(ui, "GUEST", pal().green) }
                    let s = &r.status;
                    match &r.ended {
                        Some(Ok(())) => pill(ui, "Ended", pal().muted),
                        Some(Err(_)) => pill(ui, "Error", pal().red),
                        None if !s.connected => pill(ui, "Reconnecting…", pal().amber),
                        None if s.player_closed => pill(ui, "Player closed", pal().muted),
                        None if s.waiting => pill(ui, "Waiting for buffering", pal().amber),
                        None if !s.loaded => pill(ui, "Loading…", pal().muted),
                        None => {}
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if r.ended.is_some() {
                            back = ui.button("← Back").clicked();
                        } else if ui
                            .add(egui::Button::new(RichText::new("Leave").color(pal().red)).stroke(Stroke::new(1.0, pal().red.gamma_multiply(0.5))))
                            .clicked()
                        {
                            let _ = r.cmd_tx.send(Cmd::Quit);
                        }
                        if r.ended.is_none() {
                            let label = if r.show_settings { "✕ Settings" } else { "⚙ Settings" };
                            if ui.selectable_label(r.show_settings, label).clicked() {
                                r.show_settings = !r.show_settings;
                                r.name_edit = form.name.clone();
                            }
                        }
                    });
                });

                // 設定: 名前・画質・テーマ（ルームに入ってからでも変えられる）
                if r.show_settings && r.ended.is_none() {
                    card(ui, |ui| settings_ui(ui, r, form));
                }

                if let Some(Err(e)) = &r.ended {
                    Frame::new()
                        .fill(pal().red.gamma_multiply(0.12))
                        .stroke(Stroke::new(1.0, pal().red.gamma_multiply(0.5)))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(e.as_str()).color(pal().red));
                        });
                }

                // 再生中のもの
                card(ui, |ui| {
                    caption(ui, "Now playing");
                    let title = r.playing.as_deref().unwrap_or("—");
                    ui.add(egui::Label::new(RichText::new(title).strong()).truncate()).on_hover_text(title);
                    let s = &r.status;
                    let frac = match s.duration {
                        Some(d) if d > 0.0 => (s.pos / d).clamp(0.0, 1.0) as f32,
                        _ => 0.0,
                    };
                    ui.add(egui::ProgressBar::new(frac).desired_height(5.0).fill(pal().accent).corner_radius(CornerRadius::same(3)));
                    ui.horizontal(|ui| {
                        let icon = if s.player_closed { "⏹" } else if !s.loaded { "…" } else if s.paused { "⏸" } else { "▶" };
                        ui.label(RichText::new(format!(
                            "{icon}  {}{}",
                            fmt_time(s.pos),
                            s.duration.map(|d| format!(" / {}", fmt_time(d))).unwrap_or_default()
                        )).monospace());
                        if (s.speed - 1.0).abs() > 0.001 && s.speed > 0.0 {
                            pill(ui, &format!("{:.2}×", s.speed), pal().accent);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            // mpv を閉じてもルームには残る。ここから開き直せる
                            if s.player_closed && r.ended.is_none() {
                                if ui.add(primary_button("Open player")).on_hover_text("Reopen mpv and continue where the room is").clicked() {
                                    let _ = r.cmd_tx.send(Cmd::OpenPlayer);
                                }
                            }
                            if s.rtt > 0.0 {
                                ui.label(RichText::new(format!("{:.0} ms", s.rtt * 1000.0)).small().color(pal().muted));
                            }
                            ui.label(RichText::new(format!("👥 {}", s.people.max(1))).color(pal().muted));
                        });
                    });
                });

                // ルーム: 左にキャラクター、右にルームコード（ホストのみ）と参加者
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        const IMG_H: f32 = 128.0;
                        // 狭いウィンドウではキャラクターを出さない
                        if ui.available_width() > 400.0 {
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                chibi.show(ui, IMG_H);
                                ui.add_space(10.0);
                                ui.vertical(|ui| room_info(ui, r, now));
                            });
                        } else {
                            ui.vertical(|ui| room_info(ui, r, now));
                        }
                    });
                });

                // 動画の切り替え
                if r.ended.is_none() {
                    ui.horizontal(|ui| {
                        let label = if r.is_host { "Change" } else { "Request" };
                        let w = ui.available_width() - 96.0;
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut r.load)
                                .hint_text(if r.is_host { "Next video: URL or drop a file" } else { "Ask the host to play a URL" })
                                .desired_width(w)
                                .margin(Margin::symmetric(10, 7)),
                        );
                        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        let clicked = ui
                            .add_enabled(!r.load.trim().is_empty(), egui::Button::new(label).min_size(egui::vec2(88.0, 32.0)))
                            .on_hover_text(if r.is_host {
                                "Switch everyone to this video"
                            } else {
                                "Guests can only request http(s) links, and only if the host allows it"
                            })
                            .clicked();
                        if (enter || clicked) && !r.load.trim().is_empty() {
                            let _ = r.cmd_tx.send(Cmd::Load(std::mem::take(&mut r.load)));
                        }
                    });
                }
            });

        // チャット入力
        egui::Panel::bottom("input")
            .frame(Frame::new().fill(pal().bg).inner_margin(Margin { left: 14, right: 14, top: 8, bottom: 12 }))
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let enabled = r.ended.is_none();
                    let edit = ui.add_enabled(
                        enabled,
                        egui::TextEdit::singleline(&mut r.input)
                            .hint_text("Message everyone…")
                            .desired_width(ui.available_width() - 78.0)
                            .margin(Margin::symmetric(12, 8)),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let clicked = ui.add_enabled(enabled, primary_button("Send").min_size(egui::vec2(70.0, 34.0))).clicked();
                    if (enter || clicked) && !r.input.trim().is_empty() {
                        let _ = r.cmd_tx.send(Cmd::Chat(std::mem::take(&mut r.input)));
                        edit.request_focus();
                    }
                });
            });

        // チャットとアクティビティ
        egui::CentralPanel::default_margins()
            .frame(Frame::new().fill(pal().bg).inner_margin(Margin::symmetric(14, 4)))
            .show(ui, |ui| {
                Frame::new()
                    .fill(pal().surface)
                    .stroke(Stroke::new(1.0, pal().border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height(ui.available_height());
                        ui.horizontal(|ui| {
                            caption(ui, "Chat & activity");
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.checkbox(&mut r.show_mpv, RichText::new("mpv output").small().color(pal().muted));
                            });
                        });
                        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 5.0;
                            for l in &r.lines {
                                match l {
                                    Line::Chat { name, text, mine } => {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let c = if *mine { pal().accent } else { name_color(name) };
                                            ui.label(RichText::new(name.as_str()).color(c).strong());
                                            ui.label(text.as_str());
                                        });
                                    }
                                    Line::Notice(s) => {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            ui.label(RichText::new("•").color(pal().accent));
                                            ui.label(RichText::new(s.as_str()).color(pal().text.gamma_multiply(0.85)));
                                        });
                                    }
                                    Line::Log(s) => {
                                        let c = if s.starts_with("[warn]") || s.starts_with("Error") { pal().amber } else { pal().muted };
                                        ui.label(RichText::new(s.as_str()).small().color(c));
                                    }
                                    Line::Mpv(s) if r.show_mpv => {
                                        ui.label(RichText::new(s.as_str()).small().monospace().color(pal().muted.gamma_multiply(0.8)));
                                    }
                                    Line::Mpv(_) => {}
                                }
                            }
                        });
                    });
            });

        if back {
            self.running = None;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if self.applied_theme != Some(self.form.theme) {
            apply_theme(ui.ctx(), self.form.theme);
            self.applied_theme = Some(self.form.theme);
        }
        if let Some(r) = self.running.as_mut() {
            r.pump();
        }
        // ファイルをドロップしたらホストの動画にする（実行中なら切り替え欄へ）
        let dropped = ui.ctx().input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(p) = dropped {
            match self.running.as_mut() {
                Some(r) => r.load = p.display().to_string(),
                None => {
                    self.form.mode = Mode::Host;
                    self.form.url = p.display().to_string();
                }
            }
        }
        if self.running.is_some() {
            self.session_ui(ui);
        } else {
            egui::CentralPanel::default_margins()
                .frame(Frame::new().fill(pal().bg).inner_margin(Margin::same(16)))
                .show(ui, |ui| self.setup_ui(ui));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.form.for_storage());
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // ウィンドウを閉じたらセッションも終える（mpv は kill_on_drop で終了する）
        if let Some(r) = &self.running {
            let _ = r.cmd_tx.send(Cmd::Quit);
        }
    }
}

/// ルームの情報: ルームコードとコピーのボタン（ホストのみ）、参加者の一覧
fn room_info(ui: &mut Ui, r: &mut Running, now: f64) {
    if let Some(code) = r.code.clone() {
        caption(ui, "Room code");
        ui.add(egui::Label::new(RichText::new(&code).monospace().size(18.0).strong().color(pal().accent)).selectable(true).wrap());
        ui.horizontal_wrapped(|ui| {
            if ui.add(primary_button("Copy code")).clicked() {
                ui.ctx().copy_text(code.clone());
                r.copied = Some(("Code copied", now));
            }
            if ui.button("Copy CLI command").clicked() {
                ui.ctx().copy_text(format!("sammen join {code}"));
                r.copied = Some(("Command copied", now));
            }
            if let Some(d) = &r.direct {
                if ui
                    .add(egui::Button::new(RichText::new("Direct ticket").small().color(pal().muted)).frame(false))
                    .on_hover_text("A long ticket that works without the room-code lookup.\nIt contains your IP addresses — share it only with people you trust.")
                    .clicked()
                {
                    ui.ctx().copy_text(format!("sammen join {d}"));
                    r.copied = Some(("Direct ticket copied", now));
                }
            }
            if let Some((what, at)) = r.copied {
                if now - at < 2.0 {
                    ui.label(RichText::new(format!("✔ {what}")).small().color(pal().green));
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                }
            }
        });
        ui.add_space(6.0);
    }
    caption(ui, "In the room");
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        for (i, n) in r.members.iter().enumerate() {
            Frame::new()
                .fill(pal().surface2)
                .stroke(Stroke::new(1.0, pal().border))
                .corner_radius(CornerRadius::same(255))
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(RichText::new("●").small().color(name_color(n)));
                        ui.label(RichText::new(n.as_str()).small());
                        if i == 0 {
                            ui.label(RichText::new("host").small().color(pal().muted));
                        }
                    });
                });
        }
    });
}

/// ルームに入ってからの設定: 名前・画質・テーマ
fn settings_ui(ui: &mut Ui, r: &mut Running, form: &mut Form) {
    caption(ui, "Your name");
    ui.horizontal(|ui| {
        let w = ui.available_width() - 80.0;
        let edit = ui.add(
            egui::TextEdit::singleline(&mut r.name_edit).desired_width(w).margin(Margin::symmetric(10, 7)),
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let name = r.name_edit.trim().to_string();
        let changed = !name.is_empty() && name != form.name;
        if (ui.add_enabled(changed, egui::Button::new("Rename")).clicked() || enter) && changed {
            let _ = r.cmd_tx.send(Cmd::Rename(name.clone()));
            form.name = name;
        }
    });
    hint(ui, "If someone already uses the name, a number is added.");
    ui.add_space(4.0);

    ui.horizontal(|ui| {
        ui.label(RichText::new("Max quality").small().color(pal().muted));
        let before = form.quality;
        egui::ComboBox::from_id_salt("quality-live").selected_text(quality_label(form.quality)).show_ui(ui, |ui| {
            for q in std::iter::once(0).chain(session::QUALITIES.iter().copied()) {
                ui.selectable_value(&mut form.quality, q, quality_label(q));
            }
        });
        if form.quality != before {
            let _ = r.cmd_tx.send(Cmd::SetQuality((form.quality != 0).then_some(form.quality)));
        }
    });
    hint(ui, "Changing it reloads the current video (everyone waits a moment).");
    ui.add_space(4.0);

    caption(ui, "Appearance");
    theme_picker(ui, &mut form.theme);
}
