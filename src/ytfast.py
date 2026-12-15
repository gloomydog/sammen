# sammen の YouTube 高速解決ヘルパー（Rust から `python3 -I -c` で起動される）
#
# - 起動したままにして、Python と yt-dlp の読み込み（約 2 秒）を 1 回で済ませる
#   （GUI はアプリを開いた時点で起動するので、最初の動画からこの分が速い）
# - まず JS チャレンジの要らないクライアント（visionos / ios_producer）で取る（約 2 秒）。
#   だめなら yt-dlp 既定のクライアントでやり直す（約 9 秒）
# - 返す前に URL を少しだけ読んでみて、開けない URL は返さない（呼び出し側が mpv 標準の方法に戻す）
# - 注意: yt-dlp の「前処理済みプレイヤーのキャッシュ」（_ENABLE_PREPROCESSED_PLAYER_CACHE）は
#   有効にすると JS チャレンジが速くなるが、答えをよく間違えて 403 になるので使わない
# - 標準入力から 1 行 1 件の JSON で依頼を受け、標準出力に 1 行 1 件の JSON で返す
import json
import os
import shutil
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor

cachedir = sys.argv[1]
# yt-dlp が標準出力に何か書いても応答が壊れないよう、本物の標準出力は取っておく
real_stdout = sys.stdout
sys.stdout = sys.stderr


def out(obj):
    real_stdout.write(json.dumps(obj) + "\n")
    real_stdout.flush()


try:
    import yt_dlp
except Exception as e:  # yt-dlp が単体バイナリで入っている場合など
    out({"ready": False, "error": f"cannot import yt_dlp: {e}"})
    sys.exit(0)

# 以前の版が作った前処理済みプレイヤーのキャッシュ（1 つ約 5 MB、答えを間違える）を消す
shutil.rmtree(os.path.join(cachedir, "challenge-solver"), ignore_errors=True)

out({"ready": True, "version": yt_dlp.version.__version__})


def probe(url, headers):
    """URL の先頭を少しだけ読んで、開けるか確かめる（403 などなら例外）"""
    req = urllib.request.Request(url, headers={**headers, "Range": "bytes=0-1023"})
    with urllib.request.urlopen(req, timeout=10) as r:
        r.read(1024)


pool = ThreadPoolExecutor(4)


class Quiet:
    def debug(self, msg):
        pass

    def info(self, msg):
        pass

    def warning(self, msg):
        pass

    def error(self, msg):
        pass


# JS チャレンジが要らないクライアント（2026-12 時点で HD の直リンクが約 2 秒で取れる）。
# YouTube に塞がれたら（エラーや 403）、yt-dlp 既定のクライアント（JS チャレンジあり、約 9 秒）でやり直す
FAST_CLIENTS = ["visionos", "ios_producer"]

ydls = {}


def ydl(fmt, cookies, clients):
    key = (fmt, cookies, tuple(clients or ()))
    y = ydls.get(key)
    if y is None:
        opts = {
            "quiet": True,
            "no_warnings": True,
            "noplaylist": True,
            "cachedir": cachedir,
            "format": fmt,
            "logger": Quiet(),
        }
        if clients:
            opts["extractor_args"] = {"youtube": {"player_client": list(clients)}}
        if cookies:
            browser, _, profile = cookies.partition(":")
            opts["cookiesfrombrowser"] = (browser, profile or None, None, None)
        y = ydls[key] = yt_dlp.YoutubeDL(opts)
    return y


def resolve(url, fmt, cookies, clients):
    info = ydl(fmt, cookies, clients).extract_info(url, download=False)
    if info.get("_type") == "playlist":
        raise ValueError("playlists are not supported")
    fmts = info.get("requested_formats") or [info]
    checks = [pool.submit(probe, f["url"], f.get("http_headers") or {}) for f in fmts]
    for c in checks:
        try:
            c.result()
        except Exception as e:
            raise ValueError(f"stream URL check failed: {e}")
    return info, fmts


for line in sys.stdin:
    try:
        req = json.loads(line)
    except ValueError:
        continue
    rid = req.get("id")
    if req.get("op") == "supports":
        # 専用の対応があるサイトか（何でも試す generic は数えない）
        try:
            ies = yt_dlp.extractor.gen_extractor_classes()
            hit = any(ie.ie_key() != "Generic" and ie.suitable(req["url"]) for ie in ies)
            out({"id": rid, "ok": True, "supported": hit})
        except Exception as e:
            out({"id": rid, "ok": False, "error": str(e)[:500]})
        continue
    try:
        fmt = req.get("format") or "bestvideo+bestaudio/best"
        cookies = req.get("cookies_from_browser")
        t = time.time()
        via = "fast client"
        try:
            info, fmts = resolve(req["url"], fmt, cookies, FAST_CLIENTS)
        except Exception as e:
            if "playlists are not supported" in str(e):
                raise
            via = "standard clients"
            info, fmts = resolve(req["url"], fmt, cookies, None)
        out(
            {
                "id": rid,
                "ok": True,
                "title": info.get("title") or "",
                "video": fmts[0]["url"],
                "audio": fmts[1]["url"] if len(fmts) > 1 else None,
                "headers": fmts[0].get("http_headers") or {},
                "format": "+".join(str(f.get("format_id", "?")) for f in fmts) + ", " + via,
                "seconds": round(time.time() - t, 1),
            }
        )
    except Exception as e:
        out({"id": rid, "ok": False, "error": str(e)[:500]})
