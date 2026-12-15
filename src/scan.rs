//! Web ページの HTML から動画 URL (m3u8 / mpd / mp4 / webm) を探す。
//!
//! mpv(+yt-dlp) が開けなかったときのフォールバック用。HTML に直接書かれて
//! いる URL だけを拾うので、JavaScript で後から読み込むページには効かない。

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, bail};
use regex::Regex;
use reqwest::{Client, Url, header};

use crate::bilibili::UA;

const EXTS: [&str; 6] = ["m3u8", "mpd", "mp4", "webm", "m4v", "mov"];

/// og:video などのメタタグ（拡張子が無くても信頼できる）
static META: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)<meta[^>]+(?:property|name)\s*=\s*["'](?:og:video(?::secure_url|:url)?|twitter:player:stream)["'][^>]*content\s*=\s*["']([^"']+)["']"#,
    )
    .unwrap()
});
/// 絶対 URL / プロトコル相対 URL（JSON 内のものも含む）
static ABS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:https?:)?//[^\s"'<>()\\]+?\.(m3u8|mpd|mp4|webm|m4v|mov)(?:\?[^\s"'<>\\]*)?(?:[\s"'<>\\]|$)"#)
        .unwrap()
});
/// <video src="..."> / <source src="..."> の相対 URL
static SRC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bsrc\s*=\s*["']([^"']+?\.(m3u8|mpd|mp4|webm|m4v|mov)(?:\?[^"']*)?)["']"#)
        .unwrap()
});

/// JSON / HTML のエスケープを戻す
fn unescape(s: &str) -> String {
    s.replace("\\/", "/")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u0026", "&")
        .replace("&amp;", "&")
}

fn ext_rank(u: &str) -> usize {
    let path = u.split(['?', '#']).next().unwrap_or(u).to_ascii_lowercase();
    EXTS.iter().position(|e| path.ends_with(&format!(".{e}"))).unwrap_or(EXTS.len())
}

/// HTML から動画 URL 候補を優先度順に返す
pub fn find_media(html: &str, base: &Url) -> Vec<String> {
    let html = unescape(html);
    let mut found: Vec<(usize, String)> = Vec::new();
    let mut add = |rank: usize, raw: &str| {
        if let Ok(u) = base.join(raw.trim()) {
            if matches!(u.scheme(), "http" | "https") && u != *base {
                let u = u.to_string();
                if !found.iter().any(|(_, x)| *x == u) {
                    found.push((rank, u));
                }
            }
        }
    };
    for c in META.captures_iter(&html) {
        add(0, &c[1]);
    }
    for c in SRC.captures_iter(&html) {
        add(1 + ext_rank(&c[1]), &c[1]);
    }
    for m in ABS.find_iter(&html) {
        let s = m.as_str().trim_end_matches(|c: char| c.is_whitespace() || "\"'<>\\".contains(c));
        add(1 + ext_rank(s), s);
    }
    found.sort_by_key(|(r, _)| *r); // 安定ソートなので同順位はページ内の出現順
    found.into_iter().map(|(_, u)| u).collect()
}

/// URL が Web ページか（動画ファイルなどへの直リンクなら false）。分からなければページとみなす
pub async fn is_page(url: &str, referer: Option<&str>) -> bool {
    let Ok(u) = Url::parse(url) else { return false };
    if !matches!(u.scheme(), "http" | "https") || ext_rank(u.as_str()) < EXTS.len() {
        return false;
    }
    let Ok(client) = Client::builder().user_agent(UA).timeout(Duration::from_secs(8)).build() else { return true };
    let mut req = client.get(u);
    if let Some(r) = referer {
        req = req.header(header::REFERER, r);
    }
    // 本文は読まずに、種類だけ見る
    match req.send().await {
        Ok(r) => {
            let ct = r.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
            ct.is_empty() || ct.contains("html") || !r.status().is_success()
        }
        Err(_) => true,
    }
}

/// ページを取得して動画 URL 候補を返す
pub async fn scan(page: &str, referer: Option<&str>) -> Result<Vec<String>> {
    let base = Url::parse(page)?;
    let client = Client::builder().user_agent(UA).timeout(Duration::from_secs(15)).build()?;
    let mut req = client.get(base.clone());
    if let Some(r) = referer {
        req = req.header(header::REFERER, r);
    }
    let resp = req.send().await?.error_for_status()?;
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if !ct.is_empty() && !ct.contains("html") && !ct.contains("text") {
        bail!("not an HTML page ({ct})");
    }
    let html = resp.text().await?;
    Ok(find_media(&html, &base))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_and_ranks() {
        let base = Url::parse("https://example.com/watch/1").unwrap();
        let html = r#"
            <video><source src="/v/clip.mp4" type="video/mp4"></video>
            <script>var cfg = {"hls":"https:\/\/cdn.example.com\/a\/master.m3u8?token=x&amp;e=1"};</script>
            <img src="/thumb.jpg">
        "#;
        assert_eq!(
            find_media(html, &base),
            vec![
                "https://cdn.example.com/a/master.m3u8?token=x&e=1".to_string(),
                "https://example.com/v/clip.mp4".to_string(),
            ]
        );
    }

    #[test]
    fn og_video_first() {
        let base = Url::parse("https://example.com/p").unwrap();
        let html = r#"<meta property="og:video:url" content="https://example.com/stream?id=3">
                      <a href="//cdn.example.com/x.webm">dl</a>"#;
        assert_eq!(
            find_media(html, &base),
            vec!["https://example.com/stream?id=3".to_string(), "https://cdn.example.com/x.webm".to_string()]
        );
    }
}
