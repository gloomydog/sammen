//! sammen — mpv を P2P で同期再生する最小 watch party。
//! CLI (`sammen`) と GUI (`sammen-gui`) の共通部分。
//! 旧名は mpvsync。互換性のため、通信の識別子（ALPN）とルームコードの鍵の導出には旧名を残している

pub mod bilibili;
pub mod browser;
pub mod fileshare;
pub mod room;
pub mod scan;
pub mod session;
pub mod ytfast;
