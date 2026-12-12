//! デコード・ストリーム・再生制御の結合テストスイート。

mod common;

use std::sync::Mutex;

pub(crate) static PLAYBACK_TEST_LOCK: Mutex<()> = Mutex::new(());

#[path = "it_decode_playback/decode.rs"]
mod decode;
#[path = "it_decode_playback/playback.rs"]
mod playback;
#[path = "it_decode_playback/streams.rs"]
mod streams;
#[path = "it_decode_playback/video.rs"]
mod video;
