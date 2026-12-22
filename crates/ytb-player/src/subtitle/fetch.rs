use std::ffi::CString;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
use crate::model::SubtitleStream;

use super::{is_cancelled, is_valid_header, MAX_SUBTITLE_BYTES};
struct AvDictionaryGuard {
    ptr: *mut ffmpeg::sys::AVDictionary,
}

impl AvDictionaryGuard {
    fn new() -> Self {
        Self {
            ptr: ptr::null_mut(),
        }
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), YtbError> {
        let key = CString::new(key).map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP オプション名が不正です: {error}"))
        })?;
        let value = CString::new(value).map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP オプション値が不正です: {error}"))
        })?;
        // SAFETY: `&mut self.ptr` は有効な `AVDictionary*` 格納先、`key` / `value` は NUL 終端済み `CString`
        // （FFmpeg 側で内部複製されるため呼び出し後解放可）。確保された辞書は `Drop` で必ず `av_dict_free` する。
        let result =
            unsafe { ffmpeg::sys::av_dict_set(&mut self.ptr, key.as_ptr(), value.as_ptr(), 0) };
        if result < 0 {
            return Err(avio_error("字幕 HTTP オプションを設定できません", result));
        }
        Ok(())
    }

    fn as_mut_ptr(&mut self) -> *mut *mut ffmpeg::sys::AVDictionary {
        &mut self.ptr
    }
}

impl Drop for AvDictionaryGuard {
    fn drop(&mut self) {
        // SAFETY: `&mut self.ptr` は本ガード所有の `AVDictionary*`（NULL を含む）であり、
        // `av_dict_free` は NULL を安全に無視し、非 NULL を解放後 NULL クリアする。
        unsafe {
            ffmpeg::sys::av_dict_free(&mut self.ptr);
        }
    }
}

struct AvioContextGuard {
    ptr: *mut ffmpeg::sys::AVIOContext,
}

impl AvioContextGuard {
    fn new(ptr: *mut ffmpeg::sys::AVIOContext) -> Self {
        Self { ptr }
    }
}

impl Drop for AvioContextGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` は `avio_open2` で開いた本ガード所有の非 null `AVIOContext*` であり、
            // `Drop` で 1 回だけ閉じて NULL クリアする。
            unsafe {
                ffmpeg::sys::avio_closep(&mut self.ptr);
            }
        }
    }
}

fn avio_error(message: &str, code: i32) -> YtbError {
    YtbError::StreamResolution(format!("{message}: {}", ffmpeg::Error::from(code)))
}

fn cancelled_error() -> YtbError {
    YtbError::StreamResolution("WebVTT 字幕の読み込みがキャンセルされました".to_string())
}

pub(super) fn fetch_subtitle_text(
    stream: &SubtitleStream,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, YtbError> {
    if !(stream.url.starts_with("https://") || stream.url.starts_with("http://")) {
        return Err(YtbError::StreamResolution(
            "字幕 URL は http/https だけを受理します".to_string(),
        ));
    }
    for (name, value) in &stream.headers {
        if !is_valid_header(name, value) {
            return Err(YtbError::StreamResolution(format!(
                "字幕 HTTP ヘッダ {name} が不正です"
            )));
        }
    }

    ffmpeg::init()?;
    let url = CString::new(stream.url.as_str()).map_err(|error| {
        YtbError::StreamResolution(format!("字幕 URL に NUL 文字が含まれています: {error}"))
    })?;
    let mut options = AvDictionaryGuard::new();
    options.set("rw_timeout", "10000000")?;
    let headers = stream
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    if !headers.is_empty() {
        options.set("headers", &headers)?;
    }

    let interrupt = cancel.map(|cancel| {
        let cancel = Arc::clone(cancel);
        ffmpeg::util::interrupt::new(Box::new(move || cancel.load(Ordering::Acquire)))
    });
    let interrupt_ptr = interrupt.as_ref().map_or(ptr::null(), |interrupt| {
        &interrupt.interrupt as *const ffmpeg::sys::AVIOInterruptCB
    });
    let mut avio_ptr = ptr::null_mut();
    // SAFETY: `&mut avio_ptr` は有効な出力先、`url` は NUL 終端済み `CString`、
    // `interrupt_ptr` は `interrupt`（本関数終了まで生存）または NULL、`options` は有効な `AVDictionary**`。
    // 成功時に得た `avio_ptr` の所有権は直後に `AvioContextGuard` へ移して必ず解放する。
    let open_result = unsafe {
        ffmpeg::sys::avio_open2(
            &mut avio_ptr,
            url.as_ptr(),
            ffmpeg::sys::AVIO_FLAG_READ,
            interrupt_ptr,
            options.as_mut_ptr(),
        )
    };
    if open_result < 0 {
        if is_cancelled(cancel) {
            return Err(cancelled_error());
        }
        return Err(avio_error("WebVTT 字幕を取得できません", open_result));
    }
    let avio = AvioContextGuard::new(avio_ptr);

    let http_code_key = c"http_code";
    let mut http_code = 0_i64;
    // SAFETY: `avio.ptr` は `avio_open2` 成功済みの有効な `AVIOContext*`（先頭 `AVClass` あり）、
    // `http_code_key` は NUL 終端済み `CString`、`&mut http_code` は有効な出力先。
    let http_code_result = unsafe {
        ffmpeg::sys::av_opt_get_int(avio.ptr.cast(), http_code_key.as_ptr(), 0, &mut http_code)
    };
    if http_code_result >= 0 && http_code >= 400 {
        return Err(YtbError::StreamResolution(format!(
            "WebVTT 字幕の HTTP ステータスがエラーです: {http_code}"
        )));
    }

    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if is_cancelled(cancel) {
            return Err(cancelled_error());
        }
        // SAFETY: `avio.ptr` は `avio` ガードが生存する有効な `AVIOContext*`、
        // `chunk` は 8192 バイトの書き込み可能バッファで長さは `i32` に収まる。
        let read =
            unsafe { ffmpeg::sys::avio_read(avio.ptr, chunk.as_mut_ptr(), chunk.len() as i32) };
        if read == 0 || read == ffmpeg::sys::AVERROR_EOF {
            break;
        }
        if read < 0 {
            if is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            return Err(avio_error("WebVTT 字幕を読めません", read));
        }
        if bytes.len() as u64 + read as u64 > MAX_SUBTITLE_BYTES {
            return Err(YtbError::StreamResolution(
                "WebVTT 字幕がサイズ上限を超えています".to_string(),
            ));
        }
        bytes.extend_from_slice(&chunk[..read as usize]);
    }
    if is_cancelled(cancel) {
        return Err(cancelled_error());
    }
    String::from_utf8(bytes).map_err(|error| {
        YtbError::StreamResolution(format!("WebVTT 字幕が UTF-8 ではありません: {error}"))
    })
}
