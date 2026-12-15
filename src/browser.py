# sammen のブラウザ取得ヘルパー（Rust から `python3 -I -c` で起動される）
#
# 隠れた Chromium でページを開いて通信を監視し（開発者ツールの Network タブと同じ）、動画の URL
# (HLS / DASH / mp4 など) を探して、試す順番に並べて返す。元は grab_video_url.py。
#
# - 標準入力の 1 行目で依頼を JSON で受け取り、標準出力に 1 行 1 件の JSON で返す
#     {"log": "..."}                       途中経過
#     {"ok": true, "plans": [...], ...}    結果
#     {"ok": false, "error": "..."}        失敗
# - 結果を返したあとも、標準入力が閉じられるまでブラウザを開いたままにし、127.0.0.1 のプロキシで
#   mpv からの要求をブラウザの中の fetch() に中継する（Cookie・TLS の指紋・Referer が本物と同じになる）
# - 待ち時間を短くする、画像を読まない、といった高速化は再生できないサイトが出たので入れない
import base64
import ipaddress
import json
import os
import queue
import re
import secrets
import shutil
import sys
import threading
import time
from concurrent.futures import Future
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urljoin, urlparse

# 何かが標準出力に書いても応答が壊れないよう、本物の標準出力は取っておく
real_stdout = sys.stdout
sys.stdout = sys.stderr
out_lock = threading.Lock()


def out(obj):
    with out_lock:
        real_stdout.write(json.dumps(obj) + "\n")
        real_stdout.flush()


def log(s):
    out({"log": s})


UA = (
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
)
MEDIA_EXT = re.compile(r"\.(m3u8|mpd|mp4|webm|mkv|mov|flv|mp3|m4a|aac|ogg|opus)(\?|#|$)", re.I)
AUDIO_EXT = re.compile(r"\.(mp3|m4a|aac|ogg|opus)(\?|#|$)", re.I)
SEGMENT_EXT = re.compile(r"\.(ts|m4s|cmfv|cmfa|m4f)(\?|#|$)", re.I)
MEDIA_CT = (
    "video/",
    "audio/",
    "application/vnd.apple.mpegurl",
    "application/x-mpegurl",
    "application/dash+xml",
)
SKIP_CT = ("image/", "font/", "text/css", "application/wasm")
EMBED_URL = re.compile(r"(?:https?:)?//[^\s\"'<>\\]+?\.(?:m3u8|mpd|mp4|webm)(?:\?[^\s\"'<>\\]*)?", re.I)
EMBED_REL = re.compile(r"[\"'](/[^\s\"'<>\\]+?\.(?:m3u8|mpd)(?:\?[^\s\"'<>\\]*)?)[\"']", re.I)
DRM_MARKERS = (
    "com.widevine", "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",  # Widevine
    "9a04f079-9840-4286-ab92-e65be0885f95", "com.microsoft.playready",  # PlayReady
    "com.apple.streamingkeydelivery", "skd://",  # FairPlay
)
MAX_BODY = 3_000_000
# ブラウザが読まなかった（HTML や JSON に書いてあっただけの）マニフェストを確かめる数の上限
MAX_PROBES = 12
# 隠れたブラウザで Cloudflare の確認画面が自然に終わるのを待つ秒数
CHALLENGE_WAIT = 10
CHALLENGE_ERROR = "the site is behind a Cloudflare bot check, which does not accept this browser"

PLAY_JS = """
() => {
  document.querySelectorAll('video, audio').forEach(v => {
    try { v.muted = true; const p = v.play(); if (p && p.catch) p.catch(() => {}); } catch (e) {}
  });
}
"""
PAUSE_JS = "() => document.querySelectorAll('video, audio').forEach(v => { try { v.pause(); } catch (e) {} })"
FETCH_JS = """
async ([u, range]) => {
  let r, err = '';
  const ac = new AbortController();
  const timer = setTimeout(() => ac.abort(), 30000);
  try {
    for (const cred of ['include', 'same-origin', 'omit']) {
      try {
        r = await fetch(u, {credentials: cred, signal: ac.signal, headers: range ? {Range: range} : {}});
        break;
      } catch (e) { err = String(e); }
    }
    if (!r) return {status: 0, ct: '', cr: '', b64: '', err};
    const b = new Uint8Array(await r.arrayBuffer());
    let s = '';
    for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));
    return {status: r.status, ct: r.headers.get('content-type') || '',
            cr: r.headers.get('content-range') || '', b64: btoa(s), err: ''};
  } catch (e) {
    return {status: 0, ct: '', cr: '', b64: '', err: String(e)};
  } finally { clearTimeout(timer); }
}
"""

# 自分の PC や LAN を指す宛先（ページの中からそこへアクセスさせない。session.rs の is_private_url に対応）
LOCAL_NAMES = ("localhost", "local", "lan", "home.arpa", "internal")
LOCAL_HOSTS = (
    ["localhost"]
    + [f"*.{n}" for n in LOCAL_NAMES]
    + ["0.*", "10.*", "127.*", "169.254.*", "192.168.*", "255.255.255.255"]
    + [f"172.{i}.*" for i in range(16, 32)]
    + [f"100.{i}.*" for i in range(64, 128)]
    + ["::*", "*:*:*"]  # IPv6 の直書き（普通のページでは使われないのですべて）
)


def is_local(url):
    try:
        host = (urlparse(url).hostname or "").rstrip(".").lower()
    except ValueError:
        return True
    if not host or host == "localhost" or host.endswith(tuple(f".{n}" for n in LOCAL_NAMES)):
        return True
    try:
        return not ipaddress.ip_address(host).is_global
    except ValueError:
        # 127.1 や 0x7f000001 のような変わった書き方の IP アドレスも断る
        return re.fullmatch(r"(0x[0-9a-f]*|\d+)", host.rsplit(".", 1)[-1]) is not None


def kind_of(url, ctype):
    u = url.lower().split("?")[0]
    if u.endswith(".m3u8") or "mpegurl" in ctype:
        return "hls"
    if u.endswith(".mpd") or "dash+xml" in ctype:
        return "dash"
    if SEGMENT_EXT.search(url):
        return "segment"
    return "file"


def find_browser():
    for name in ("chromium", "google-chrome-stable", "google-chrome", "chromium-browser"):
        p = shutil.which(name)
        if p:
            return p
    for p in (
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ):
        if os.path.exists(p):
            return p
    return None


# ---------- 中身の判定 ----------


def analyze(hit, text):
    """m3u8/mpd の中身を見て role(master/media/audio/subs) と drm を付ける"""
    low = text.lower()
    hit["drm"] = any(m in low for m in DRM_MARKERS)
    if hit["kind"] == "dash":
        hit["role"] = "master"
        return
    if "#ext-x-stream-inf" in low:
        hit["role"] = "master"
        hit["variants"] = []
        for attrs in re.findall(r"#EXT-X-STREAM-INF:([^\n]*)", text, re.I):
            bw = re.search(r"(?:^|,)\s*BANDWIDTH=(\d+)", attrs, re.I)
            res = re.search(r"RESOLUTION=\d+x(\d+)", attrs, re.I)
            hit["variants"].append((int(res[1]) if res else None, int(bw[1]) if bw else 0))
        for key, typ in (("audio_uris", "AUDIO"), ("subs_uris", "SUBTITLES")):
            hit[key] = [
                urljoin(hit["url"], m)
                for m in re.findall(r'#EXT-X-MEDIA:[^\n]*TYPE=' + typ + r'[^\n]*URI="([^"]+)"', text, re.I)
            ]
    elif "#extinf" in low:
        segs = [s.strip() for s in text.splitlines() if s.strip() and not s.startswith("#")]
        first = segs[0].lower() if segs else ""
        if re.search(r"\.(vtt|webvtt|srt)(\?|$)", first):
            hit["role"] = "subs"
        elif re.search(r"\.(aac|mp3|m4a|cmfa)(\?|$)", first):
            hit["role"] = "audio"
        else:
            hit["role"] = "media"  # video か audio か未確定
    else:
        hit["role"] = "unknown"


def audio_like(url):
    return bool(re.search(r"(^|[/_\-.])(audio|aac|mp4a|sound)([/_\-.]|$)", urlparse(url).path.lower()))


def pick_bitrate(variants, max_height):
    """画質の上限に合う mpv の hls-bitrate の値"""
    if not max_height or not any(h for h, _ in variants):
        return "max"
    fits = [bw for h, bw in variants if h and h <= max_height and bw]
    return str(max(fits)) if fits else "min"


def build_plans(results, max_height):
    """再生候補を優先度順に作る"""
    audio_set, subs_set = set(), set()
    for h in results:
        audio_set.update(h.get("audio_uris", []))
        subs_set.update(h.get("subs_uris", []))
    for h in results:
        if h.get("role") == "media":
            h["role"] = "audio" if h["url"] in audio_set or audio_like(h["url"]) else "video"
        if h["url"] in subs_set:
            h["role"] = "subs"
        if h["kind"] == "file":
            ct = h.get("content_type") or ""
            is_audio = ct.startswith("audio/") or AUDIO_EXT.search(h["url"]) or audio_like(h["url"])
            h["role"] = "audio" if is_audio else "video"

    ok = [h for h in results if not h.get("drm")]

    def pick(kind, role):
        return [h for h in ok if h["kind"] == kind and h.get("role") == role]

    def size(h):
        n = h.get("content_length") or ""
        return int(n) if n.isdigit() else 0

    plans = []  # (説明, 映像, 音声の URL, HLS の画質)
    for h in sorted(pick("hls", "master"), key=lambda h: -len(h["variants"])):
        plans.append((f"HLS, {len(h['variants'])} qualities", h, None, pick_bitrate(h["variants"], max_height)))
    for h in [h for h in ok if h["kind"] == "dash"]:
        plans.append(("DASH", h, None, None))
    hls_audio = pick("hls", "audio")
    for h in pick("hls", "video"):
        a = hls_audio[0]["url"] if hls_audio else None
        plans.append(("HLS" + (" + separate audio" if a else ""), h, a, "max"))
    files_a = sorted(pick("file", "audio"), key=lambda h: -size(h))
    for h in sorted(pick("file", "video"), key=lambda h: -size(h)):
        a = files_a[0]["url"] if files_a else None
        plans.append(("file" + (" + separate audio" if a else ""), h, a, None))
        if a:
            plans.append(("file without the separate audio", h, None, None))
    if not plans:
        for h in hls_audio + files_a:
            plans.append(("audio only", h, None, None))

    # 直接で駄目なら、HLS はブラウザ経由、マニフェストは yt-dlp に解釈させる
    expanded = []
    for desc, h, a, bitrate in plans:
        modes = ["direct"]
        if h["kind"] == "hls":
            modes.append("browser")
        if not a and h["kind"] in ("hls", "dash"):
            modes.append("ytdl")
        for mode in modes:
            expanded.append({"desc": desc, "mode": mode, "hit": h, "audio": a, "hls_bitrate": bitrate})
    return expanded


def netscape_cookies(cookies):
    lines = ["# Netscape HTTP Cookie File"]
    for c in cookies:
        dom = c["domain"]
        lines.append("\t".join([
            dom,
            "TRUE" if dom.startswith(".") else "FALSE",
            c.get("path", "/"),
            "TRUE" if c.get("secure") else "FALSE",
            str(int(c["expires"])) if c.get("expires", -1) > 0 else "0",
            c["name"],
            c["value"],
        ]))
    return "\n".join(lines) + "\n"


# ---------- プロキシ用の変換 ----------


def enc_url(u):
    return base64.urlsafe_b64encode(u.encode()).decode().rstrip("=")


def dec_url(tok):
    return base64.urlsafe_b64decode(tok + "=" * (-len(tok) % 4)).decode()


def guess_ext(u):
    p = urlparse(u).path.lower()
    if p.endswith((".m3u8", ".m3u")):
        return ".m3u8"
    if p.endswith((".m4s", ".mp4", ".m4a", ".m4v", ".cmfv", ".cmfa")):
        return ".m4s"
    if p.endswith((".key", ".bin")) or "key" in p.rsplit("/", 1)[-1]:
        return ".key"
    return ".ts"


def rewrite_m3u8(text, base, prefix):
    """プレイリストの中の URL をすべてプロキシ向けにする。
    暗号化されたセグメントには目印（先頭の "~"）を付ける（偽装の除去をしないように）"""
    mark = ""

    def px(u):
        full = urljoin(base, u)
        # skd:// や data: はそのまま
        return prefix + enc_url(full) + guess_ext(full) if full.startswith(("http://", "https://")) else u

    res = []
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("#"):
            if s.startswith("#EXT-X-KEY"):
                mark = "" if "METHOD=NONE" in s else "~"
            s = re.sub(r'URI="([^"]+)"', lambda m: f'URI="{px(m[1])}"', s)
        elif s:
            s = px(s)
            s = s.replace(prefix, prefix + mark, 1) if s.startswith(prefix) else s
        res.append(s)
    return "\n".join(res) + "\n"


def strip_disguise(data):
    """画像などに偽装したセグメントから、本物の TS/fMP4 の開始位置までを削る"""
    if not data or data[:1] == b"\x47" or data[4:8] in (b"ftyp", b"styp", b"moof", b"sidx"):
        return data
    lim = min(len(data), 1 << 20)
    i = data.find(b"\x47", 0, lim)
    while i >= 0 and i + 376 < len(data):
        if data[i + 188] == 0x47 and data[i + 376] == 0x47:
            return data[i:]
        i = data.find(b"\x47", i + 1, lim)
    for box in (b"ftyp", b"styp", b"moof"):
        j = data.find(box, 0, lim)
        if j >= 4:
            return data[j - 4:]
    return data


def parse_range(h):
    """Range ヘッダー → (開始, 終わり or None)。先頭からすべてなら None"""
    m = re.fullmatch(r"bytes=(\d+)-(\d*)", (h or "").strip())
    if not m or (m[1] == "0" and not m[2]):
        return None
    return int(m[1]), int(m[2]) if m[2] else None


# ---------- 本体 ----------

stop = threading.Event()


def watch_stdin():
    """呼び出し側がいなくなったら終わる。片付けが進まなければ強制終了する"""
    sys.stdin.read()
    stop.set()
    time.sleep(5)
    os._exit(0)


def read_body(resp):
    if resp is None:
        return None
    try:
        return resp.body()[:MAX_BODY].decode("utf-8", "ignore")
    except Exception:
        return None


def collect(ctx, page, req):
    """ページを開いて通信を監視し、(見つけたもの, URL → frame, URL → マニフェスト本文) を返す"""
    found, frame_of, body_of, resp_of = {}, {}, {}, {}
    sniff = []  # 中身を調べる XHR/fetch など
    last = [0.0]
    challenged = {}  # frame → Cloudflare の確認画面が出ているか

    def blocked(frames):
        return any(challenged.get(fr) for fr in frames)

    def add(url, kind, ctype="", length=None):
        if url not in found:
            found[url] = {"url": url, "kind": kind, "content_type": ctype, "content_length": length}
            last[0] = time.time()

    def on_response(resp):
        try:
            url = resp.url
            if not url.startswith(("http://", "https://")):
                return
            if resp.request.resource_type == "document":
                challenged[resp.frame] = resp.headers.get("cf-mitigated") == "challenge"
            ctype = (resp.headers.get("content-type") or "").lower()
            length = resp.headers.get("content-length")
            if not MEDIA_EXT.search(url) and not ctype.startswith(MEDIA_CT) and not SEGMENT_EXT.search(url):
                if (
                    resp.request.resource_type in ("xhr", "fetch", "document", "script")
                    and not ctype.startswith(SKIP_CT)
                    and url not in resp_of
                    and len(sniff) < 150
                    and int(length or 0) < MAX_BODY
                ):
                    sniff.append(url)
                    resp_of[url] = resp
                    frame_of.setdefault(url, resp.frame)
                return
            add(url, kind_of(url, ctype), ctype, length)
            resp_of.setdefault(url, resp)
            rh = resp.request.headers
            found[url].setdefault("req", {k: rh[k] for k in ("referer", "origin", "user-agent") if k in rh})
            frame_of.setdefault(url, resp.frame)
        except Exception:
            pass

    ctx.on("response", on_response)
    try:
        page.goto(req["url"], wait_until="domcontentloaded", timeout=30000, referer=req.get("referer"))
    except Exception as e:
        msg = str(e).splitlines()[0]
        # つながらないなら待っても無駄（ERR_ABORTED は動画ファイルなどへの直リンク）
        if "net::ERR_" in msg and "ERR_ABORTED" not in msg:
            raise RuntimeError(msg) from None

    start = time.time()
    clicked = False
    while time.time() - start < req["wait"] and not stop.is_set():
        if blocked([page.main_frame]):
            # 確認画面には触らない。通らなければ、動画を探しても無駄なのであきらめる
            if not req["headed"] and time.time() - start > CHALLENGE_WAIT:
                break
            page.wait_for_timeout(500)
            continue
        for fr in page.frames:
            try:
                fr.evaluate(PLAY_JS)
            except Exception:
                pass
        if not found and not clicked and not req["headed"] and time.time() - start > 4:
            try:
                page.mouse.click(640, 360)
            except Exception:
                pass
            clicked = True
        page.wait_for_timeout(500)
        if any(h["kind"] != "segment" for h in found.values()) and time.time() - last[0] > 3:
            break
    # 判定中に一覧が変わらないように監視を止める
    ctx.remove_listener("response", on_response)
    # 埋め込みのプレイヤーだけが止められていることもある
    if blocked([page.main_frame]) or (not found and blocked(page.frames)):
        raise RuntimeError(CHALLENGE_ERROR)

    # 拡張子や Content-Type を偽装したマニフェストと、JSON/HTML に埋め込まれた URL を探す
    bodies = []
    for fr in page.frames:
        try:
            bodies.append((fr.url, fr.content()))
        except Exception:
            pass
    for u in sniff:
        t = read_body(resp_of.get(u))
        if t is not None:
            bodies.append((u, t))
    for src, body in bodies:
        head = body.lstrip()[:2000]
        if head.startswith("#EXTM3U"):
            add(src, "hls", "sniffed")
            continue
        if "<MPD" in head:
            add(src, "dash", "sniffed")
            continue
        text = body.replace("\\/", "/").replace("\\u002F", "/").replace("\\u002f", "/")
        text = text.replace("\\u0026", "&").replace("&amp;", "&")
        hits = [m[0] for m in EMBED_URL.finditer(text)] + [m[1] for m in EMBED_REL.finditer(text)]
        for h in hits:
            try:
                u = urljoin(src, h)
            except ValueError:
                continue
            if u.startswith(("http://", "https://")):
                add(u, kind_of(u, ""))

    probes = 0
    for h in list(found.values()):
        if h["kind"] not in ("hls", "dash") or stop.is_set():
            continue
        t = read_body(resp_of.get(h["url"]))
        if t is None:
            # ブラウザに本文がないときだけ取りに行く（取り直すと使い捨てのトークンが消える）。
            # この要求はブラウザの外から出るので、LAN 宛ての制限をここでも確かめる
            h["role"] = "unknown"
            if probes >= MAX_PROBES or (not req["allow_private"] and is_local(h["url"])):
                continue
            probes += 1
            try:
                hdr = {"Referer": h.get("req", {}).get("referer", req["url"])}
                r = ctx.request.get(h["url"], headers=hdr, timeout=8000)
                t = r.text() if r.ok else None
            except Exception:
                t = None
            if t is None:
                continue
        body_of[h["url"]] = t
        analyze(h, t[:500000])
    return list(found.values()), frame_of, body_of


def start_proxy(jobs, body_of, secret):
    """mpv からの要求を受ける HTTP サーバー。ブラウザの操作は 1 つのスレッドでしかできないので、
    取得は jobs に積んで本体に頼み、mpv へ書き出すのは接続ごとのスレッドで行う
    （mpv が映像の受け取りを止めている間も、音声を渡せるように）"""
    served = set()

    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            try:
                key, plan, name = self.path.split("?")[0].lstrip("/").split("/")
                if not secrets.compare_digest(key.encode(), secret.encode()):
                    raise ValueError
                plan, url = int(plan), dec_url(name.lstrip("~").rsplit(".", 1)[0])
            except ValueError:
                self.send_error(404)
                return
            rng, cr = parse_range(self.headers.get("Range")), ""
            body = body_of.get(url)
            # ブラウザが受け取った本文を使う（使い捨てトークン対策）。
            # ただし生放送のプレイリストは更新されるので、使うのは最初の 1 回だけ
            live = body is not None and "#EXTINF" in body and "#EXT-X-ENDLIST" not in body
            if body is not None and not (live and url in served):
                served.add(url)
                data, status, ct, rng = body.encode(), 200, "", None
            else:
                fut = Future()
                jobs.put((url, rng, plan, fut))
                try:
                    r = fut.result(timeout=90)
                except Exception as e:
                    r = {"status": 0, "err": str(e) or type(e).__name__}
                if r["status"] == 0:
                    log(f"[browser] fetch failed: {url[:80]}: {r['err'][:200]}")
                    self.send_error(502)
                    return
                data, status, ct, cr = base64.b64decode(r["b64"]), r["status"], r["ct"], r["cr"]
                if status >= 400:
                    log(f"[browser] HTTP {status}: {url[:80]}")
            if data.lstrip()[:7] == b"#EXTM3U":
                prefix = f"http://127.0.0.1:{self.server.server_port}/{secret}/{plan}/"
                data = rewrite_m3u8(data.decode("utf-8", "ignore"), url, prefix).encode()
                ct, status = "application/vnd.apple.mpegurl", 200
            elif rng and status == 200:
                # サーバーが Range を無視して全部返した: こちらで切り出す
                total = len(data)
                data = data[rng[0] : None if rng[1] is None else rng[1] + 1]
                status, cr = 206, f"bytes {rng[0]}-{rng[0] + len(data) - 1}/{total}"
            elif status == 200 and not name.startswith("~"):
                # 暗号化されたままのデータは偶然一致して壊すことがあるので対象にしない
                fixed = strip_disguise(data)
                if len(fixed) != len(data):
                    data, ct = fixed, "video/mp2t"
            self.send_response(status)
            self.send_header("Content-Type", ct or "application/octet-stream")
            self.send_header("Content-Length", str(len(data)))
            if status == 206 and rng:
                # 別オリジンだと Content-Range は JS から見えないことがある
                end = rng[0] + len(data)
                self.send_header("Content-Range", cr or f"bytes {rng[0]}-{end - 1}/{end}")
            self.end_headers()
            try:
                self.wfile.write(data)
            except OSError:
                pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv.server_port


def run(p, req):
    args = ["--disable-blink-features=AutomationControlled", "--autoplay-policy=no-user-gesture-required"]
    if not req["allow_private"]:
        args.append("--host-resolver-rules=" + ",".join(f"MAP {h} ~NOTFOUND" for h in LOCAL_HOSTS))
    launch = {"headless": not req["headed"], "args": args}
    exe = find_browser()
    if exe:
        launch["executable_path"] = exe
    # 他の人が選んだページを開くので、サンドボックスは必ず使う（Playwright の既定は無効）
    browser = p.chromium.launch(chromium_sandbox=True, **launch)
    try:
        ctx = browser.new_context(viewport={"width": 1280, "height": 720}, user_agent=UA, accept_downloads=False)
        page = ctx.new_page()
        results, frame_of, body_of = collect(ctx, page, req)
        if stop.is_set():
            return
        plans = build_plans([h for h in results if h["kind"] != "segment"], req.get("max_height"))
        if not plans:
            if any(h.get("drm") for h in results):
                raise RuntimeError("the video is protected by DRM, which mpv cannot play")
            raise RuntimeError("no video was found in the page")

        jobs = queue.Queue()
        secret = secrets.token_hex(16)
        port = start_proxy(jobs, body_of, secret)
        reply = []
        for i, pl in enumerate(plans):
            h, video, audio = pl["hit"], pl["hit"]["url"], pl["audio"]
            rq = h.get("req", {})
            origin = {"video": video, "audio": audio}
            if pl["mode"] == "browser":
                video, audio = (
                    u and f"http://127.0.0.1:{port}/{secret}/{i}/{enc_url(u)}.m3u8" for u in (video, audio)
                )
            reply.append({
                "desc": pl["desc"],
                "mode": pl["mode"],
                "video": video,
                "audio": audio,
                "source": [u for u in origin.values() if u],
                "referer": rq.get("referer", req["url"]),
                "origin": rq.get("origin"),
                "user_agent": rq.get("user-agent", UA),
                "hls_bitrate": pl["hls_bitrate"],
            })
        try:
            title = page.title()
        except Exception:
            title = ""
        # ページの中のプレイヤーは用済み（同じ動画を二重に読み込ませない）
        for fr in page.frames:
            try:
                fr.evaluate(PAUSE_JS)
            except Exception:
                pass
        out({"ok": True, "title": title, "cookies": netscape_cookies(ctx.cookies()), "plans": reply})

        while not stop.is_set():
            try:
                url, rng, plan, fut = jobs.get_nowait()
            except queue.Empty:
                page.wait_for_timeout(15)  # この間もブラウザとのやり取りは進む
                continue
            rh = f"bytes={rng[0]}-{'' if rng[1] is None else rng[1]}" if rng else None
            master = plans[plan]["hit"]["url"] if 0 <= plan < len(plans) else None
            r = {"status": 0, "err": "no frame"}
            # 元のプレイヤーと同じ frame から取ると、Referer・Origin・CORS が同じになる
            for fr in dict.fromkeys((frame_of.get(url), frame_of.get(master), page.main_frame)):
                if fr is None:
                    continue
                try:
                    r = fr.evaluate(FETCH_JS, [url, rh])
                    if r["status"]:
                        break
                except Exception as e:
                    r = {"status": 0, "err": str(e).splitlines()[0]}
            fut.set_result(r)
    finally:
        browser.close()


def main():
    req = json.loads(sys.stdin.readline())
    threading.Thread(target=watch_stdin, daemon=True).start()
    try:
        from playwright.sync_api import sync_playwright
    except Exception as e:
        out({"ok": False, "error": f"Playwright is not available ({e}); install python-playwright and chromium"})
        return
    try:
        with sync_playwright() as p:
            run(p, req)
    except Exception as e:
        if not stop.is_set():
            out({"ok": False, "error": (str(e).strip() or type(e).__name__)[:500]})


main()
# デーモンスレッドや標準入力の読み取りを待たずに終わる
real_stdout.flush()
os._exit(0)
