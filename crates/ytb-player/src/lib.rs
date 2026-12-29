//! ytb-player ライブラリルート。
//! 3 層一方向依存（上位層 -> ドメイン層 -> 下位共有層）を維持する。

pub mod audio;
pub mod cli;
pub(crate) mod clock;
pub mod decode;
pub mod demux;
pub mod error;
pub mod ffmpeg;
pub mod hdr;
pub mod ipc;
pub mod model;
pub mod overlay;
pub(crate) mod protocol;
pub mod render;
pub mod ringbuf;
pub mod session;
pub mod subtitle;
pub(crate) mod sync;
pub mod window;
pub(crate) mod ytdl;

/// 初期疎通確認用のバージョン文字列を返す。
pub fn engine_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
