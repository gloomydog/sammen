//! bilibili の URL を CDN の直リンクに解決する。
//!
//! yt-dlp は HTML ページをスクレイピングするため bilibili の bot 対策
//! (HTTP 412) で失敗する。ここでは JSON API (view / WBI 署名付き playurl) を
//! 直接叩き、buvid3/buvid4 cookie を付けて DASH の映像・音声 URL を得る。
//! 参考: https://github.com/gloomydog/bilibili-watcher

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use md5::{Digest, Md5};
use reqwest::{Client, Url, header};
use serde_json::Value;

pub const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                      (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
pub const REFERER: &str = "https://www.bilibili.com/";

/// WBI 署名用の並べ替え表
const TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

pub struct Streams {
    pub title: String,
    pub video: String,
    pub audio: Option<String>,
    /// 表示用の概要（タイトル・画質・CDN）
    pub info: String,
}

pub fn is_bilibili(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|h| h == "b23.tv" || h == "bilibili.com" || h.ends_with(".bilibili.com"))
}

struct Api {
    client: Client,
    cookies: Vec<String>,
}

impl Api {
    async fn get_json(&self, url: &str, query: &[(String, String)]) -> Result<Value> {
        let mut req = self.client.get(url).query(query);
        if !self.cookies.is_empty() {
            req = req.header(header::COOKIE, self.cookies.join("; "));
        }
        let r = req.send().await.with_context(|| format!("cannot connect to {url}"))?;
        let r = r.error_for_status()?;
        Ok(r.json().await?)
    }

    /// code==0 を確認して data を返す
    async fn api(&self, url: &str, query: &[(String, String)]) -> Result<Value> {
        let mut j = self.get_json(url, query).await?;
        if j["code"].as_i64() != Some(0) {
            bail!("bilibili API error {}: {} ({url})", j["code"], j["message"]);
        }
        Ok(j["data"].take())
    }

    /// buvid3/buvid4 (デバイス cookie) があると 412 を避けやすい
    async fn init_cookies(&mut self, sessdata: Option<&str>) {
        if let Ok(d) = self.api("https://api.bilibili.com/x/frontend/finger/spi", &[]).await {
            if let (Some(b3), Some(b4)) = (d["b_3"].as_str(), d["b_4"].as_str()) {
                self.cookies.push(format!("buvid3={b3}"));
                self.cookies.push(format!("buvid4={b4}"));
            }
        }
        if let Some(s) = sessdata.filter(|s| !s.is_empty()) {
            self.cookies.push(format!("SESSDATA={s}"));
        }
    }

    /// playurl API に必要な WBI 署名を付ける
    async fn wbi_sign(&self, params: &[(&str, String)]) -> Result<Vec<(String, String)>> {
        // 未ログインだと code=-101 だが wbi_img は返ってくる
        let nav = self.get_json("https://api.bilibili.com/x/web-interface/nav", &[]).await?;
        let img = &nav["data"]["wbi_img"];
        let stem = |k: &str| -> Result<String> {
            let u = img[k].as_str().ok_or_else(|| anyhow!("missing wbi_img.{k}"))?;
            let file = u.rsplit('/').next().unwrap_or(u);
            Ok(file.split('.').next().unwrap_or(file).to_owned())
        };
        let key: Vec<char> = (stem("img_url")? + &stem("sub_url")?).chars().collect();
        let mixin: String = TAB.iter().filter_map(|&i| key.get(i)).take(32).collect();

        let wts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut ps: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .chain([("wts".to_string(), wts.to_string())])
            .map(|(k, v)| (k, v.chars().filter(|c| !"!'()*".contains(*c)).collect()))
            .collect();
        ps.sort();
        let qs = ps
            .iter()
            .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let w_rid: String = Md5::digest(format!("{qs}{mixin}").as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        ps.push(("w_rid".into(), w_rid));
        Ok(ps)
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// URL から BV id を探す
fn find_bvid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    (0..b.len().saturating_sub(11)).find_map(|i| {
        (&b[i..i + 2] == b"BV" && b[i + 2..i + 12].iter().all(u8::is_ascii_alphanumeric))
            .then(|| s[i..i + 12].to_owned())
    })
}

/// Akamai / PCDN (mcdn) / IP 直のホストは途中で切れやすい
fn bad_host(h: &str) -> bool {
    h.contains("akamaized")
        || h.contains("mcdn")
        || h.contains("szbdyd")
        || h.starts_with(|c: char| c.is_ascii_digit())
}

/// なるべく安定した CDN の URL を選ぶ
fn pick_url(stream: &Value, cdn: Option<&str>) -> Option<String> {
    let mut cands: Vec<String> = std::iter::once(&stream["baseUrl"])
        .chain(stream["backupUrl"].as_array().into_iter().flatten())
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let host_of = |u: &str| Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_owned));
    let with_host = |u: &str, h: &str| {
        let mut u = Url::parse(u).ok()?;
        u.set_host(Some(h)).ok()?;
        Some(u.to_string())
    };
    let first = cands.first()?.clone();
    if let Some(h) = cdn {
        return with_host(&first, h).or(Some(first));
    }
    // 良いホスト、その中でも upos-sz を優先（安定ソート）
    cands.sort_by_key(|u| {
        let h = host_of(u).unwrap_or_default();
        (bad_host(&h), !u.contains("upos-sz"))
    });
    let best = cands[0].clone();
    if bad_host(&host_of(&best).unwrap_or_default()) {
        // 良いホストが無いので公式 upos ミラーに書き換える
        return with_host(&best, "upos-sz-mirrorcos.bilivideo.com").or(Some(best));
    }
    Some(best)
}

pub async fn resolve(url: &str, sessdata: Option<&str>, cdn: Option<&str>) -> Result<Streams> {
    let client = Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(15))
        .default_headers(
            [
                (header::REFERER, REFERER.parse()?),
                (header::ORIGIN, "https://www.bilibili.com".parse()?),
            ]
            .into_iter()
            .collect(),
        )
        .build()?;
    let mut api = Api { client, cookies: Vec::new() };

    // b23.tv 短縮 URL はリダイレクト先を使う
    let mut url = url.to_owned();
    if Url::parse(&url).ok().and_then(|u| u.host_str().map(|h| h == "b23.tv")) == Some(true) {
        url = api.client.get(&url).send().await?.url().to_string();
    }

    let bvid = find_bvid(&url).ok_or_else(|| anyhow!("no BV id in URL: {url}"))?;
    let page: usize = Url::parse(&url)
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == "p").and_then(|(_, v)| v.parse().ok()))
        .unwrap_or(1)
        .max(1);

    api.init_cookies(sessdata).await;
    let q = |k: &str, v: &str| (k.to_string(), v.to_string());
    let info = api
        .api("https://api.bilibili.com/x/web-interface/view", &[q("bvid", &bvid)])
        .await?;
    let pages = info["pages"].as_array().ok_or_else(|| anyhow!("missing pages"))?;
    let p = pages
        .get(page - 1)
        .ok_or_else(|| anyhow!("p={page} does not exist ({} parts)", pages.len()))?;
    let cid = p["cid"].as_u64().ok_or_else(|| anyhow!("missing cid"))?;
    let mut title = info["title"].as_str().unwrap_or(&bvid).to_owned();
    if pages.len() > 1 {
        title += &format!(" (p{page})");
    }

    let params = api
        .wbi_sign(&[
            ("bvid", bvid.clone()),
            ("cid", cid.to_string()),
            ("qn", "127".into()),
            ("fnval", "4048".into()),
            ("fnver", "0".into()),
            ("fourk", "1".into()),
        ])
        .await?;
    let d = api.api("https://api.bilibili.com/x/player/wbi/playurl", &params).await?;
    let dash = &d["dash"];
    let videos = dash["video"]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("no DASH streams (members-only or region-locked?)"))?;

    // 最高画質、同じなら AVC (codecid 7) 優先
    let key = |x: &Value| {
        (
            x["id"].as_i64().unwrap_or(0),
            x["codecid"].as_i64() == Some(7),
            x["bandwidth"].as_i64().unwrap_or(0),
        )
    };
    let v = videos.iter().max_by_key(|x| key(x)).unwrap();
    let a = dash["audio"]
        .as_array()
        .and_then(|a| a.iter().max_by_key(|x| x["bandwidth"].as_i64().unwrap_or(0)));

    let video = pick_url(v, cdn).ok_or_else(|| anyhow!("no video URL"))?;
    let audio = a.and_then(|a| pick_url(a, cdn));
    let info = format!(
        "{title} — {}x{} {} / CDN: {}",
        v["width"],
        v["height"],
        v["codecs"].as_str().unwrap_or("?"),
        Url::parse(&video).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default()
    );
    Ok(Streams { title, video, audio, info })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bvid() {
        assert_eq!(
            find_bvid("https://www.bilibili.com/en/video/BV1gqkszVEYn/").as_deref(),
            Some("BV1gqkszVEYn")
        );
        assert_eq!(find_bvid("https://www.bilibili.com/"), None);
    }

    #[test]
    fn detect() {
        assert!(is_bilibili("https://www.bilibili.com/en/video/BV1gqkszVEYn/"));
        assert!(is_bilibili("https://b23.tv/abc"));
        assert!(!is_bilibili("https://www.youtube.com/watch?v=x"));
        assert!(!is_bilibili("/home/me/a.mp4"));
    }
}

#[cfg(test)]
mod live {
    /// ネットワークが必要: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn resolve_live() {
        let s = super::resolve("https://www.bilibili.com/en/video/BV1gqkszVEYn/", None, None)
            .await
            .unwrap();
        println!("VIDEO={}\nAUDIO={:?}", s.video, s.audio);
    }
}
