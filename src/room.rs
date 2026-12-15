//! ルームコード（例: `acorn-blimp-cider-dusk-ember`）。
//!
//! 単語からハッシュで iroh の秘密鍵を作るので、コードが分かれば誰でも同じ
//! エンドポイント ID を計算でき、n0 の DNS (pkarr) でホストを探して接続できる。
//! チケットに IP アドレスを入れなくて済む。
//!
//! 単語リストは EFF の short wordlist（1296 語。"yo-yo" だけ区切り文字と
//! ぶつかるので "yeti" に置き換え）。5 語で約 51.7 ビット。
//! コードを知っている人はホストの鍵も作れる（＝ホストのふりができる）ので、
//! コードはルームの合言葉として扱う。

use std::sync::LazyLock;

use iroh::{EndpointId, SecretKey};
use sha2::{Digest, Sha256};

/// コードの単語数
pub const WORDS_PER_CODE: usize = 5;

static WORDS: LazyLock<Vec<&'static str>> = LazyLock::new(|| include_str!("words.txt").lines().collect());

/// ランダムなルームコードを作る
pub fn generate() -> String {
    random_words(WORDS_PER_CODE)
}

/// 単語リストからランダムに count 語選んで - でつなぐ
pub fn random_words(count: usize) -> String {
    let n = WORDS.len() as u16;
    // 偏りが出ないよう、n の倍数に収まる値だけ使う
    let limit = u16::MAX - u16::MAX % n;
    let mut picked = Vec::with_capacity(count);
    while picked.len() < count {
        // OS の乱数から作られる鍵のバイト列を乱数源として使う
        let bytes = SecretKey::generate().to_bytes();
        for c in bytes.chunks_exact(2) {
            let v = u16::from_le_bytes([c[0], c[1]]);
            if v < limit && picked.len() < count {
                picked.push(WORDS[(v % n) as usize]);
            }
        }
    }
    picked.join("-")
}

/// 入力をルームコードとして読む。「sammen join a-b-c-d-e」（旧名 mpvsync も）や空白区切りも受け付ける
pub fn parse(s: &str) -> Option<String> {
    let lower = s.trim().to_lowercase();
    let mut tokens: Vec<&str> =
        lower.split(|c: char| c.is_whitespace() || c == '-' || c == '_' || c == '.').filter(|t| !t.is_empty()).collect();
    if tokens.first().is_some_and(|t| *t == "sammen" || *t == "mpvsync") {
        tokens.remove(0);
    }
    if tokens.first() == Some(&"join") {
        tokens.remove(0);
    }
    if tokens.len() != WORDS_PER_CODE || !tokens.iter().all(|t| WORDS.binary_search(t).is_ok()) {
        return None;
    }
    Some(tokens.join("-"))
}

/// コード（parse 済み）からホストの秘密鍵を作る
pub fn secret_key(code: &str) -> SecretKey {
    let mut h = Sha256::new();
    // 旧名のまま。変えると旧版とルームコードの互換がなくなる
    h.update(b"mpvsync room code v1\0");
    h.update(code.as_bytes());
    let bytes: [u8; 32] = h.finalize().into();
    SecretKey::from_bytes(&bytes)
}

/// コード（parse 済み）からホストのエンドポイント ID を作る
pub fn endpoint_id(code: &str) -> EndpointId {
    secret_key(code).public()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wordlist_is_sorted_and_unique() {
        assert_eq!(WORDS.len(), 1296);
        assert!(WORDS.windows(2).all(|w| w[0] < w[1]), "binary_search needs a sorted list");
        assert!(WORDS.iter().all(|w| w.chars().all(|c| c.is_ascii_lowercase())));
    }

    #[test]
    fn generate_then_parse() {
        for _ in 0..50 {
            let c = generate();
            assert_eq!(c.split('-').count(), WORDS_PER_CODE);
            assert_eq!(parse(&c).as_deref(), Some(c.as_str()));
        }
    }

    #[test]
    fn parse_variants() {
        let want = Some("acid-acorn-acre-acts-afar".to_string());
        assert_eq!(parse("acid-acorn-acre-acts-afar"), want);
        assert_eq!(parse("  ACID acorn_acre.acts  afar \n"), want);
        assert_eq!(parse("mpvsync join acid-acorn-acre-acts-afar"), want);
        assert_eq!(parse("sammen join acid-acorn-acre-acts-afar"), want);
        assert_eq!(parse("acid-acorn-acre-acts"), None);
        assert_eq!(parse("acid-acorn-acre-acts-notaword"), None);
    }

    #[test]
    fn key_is_deterministic() {
        let c = "acid-acorn-acre-acts-afar";
        assert_eq!(endpoint_id(c), endpoint_id(c));
        assert_ne!(endpoint_id(c), endpoint_id("acid-acorn-acre-acts-agent"));
    }
}
