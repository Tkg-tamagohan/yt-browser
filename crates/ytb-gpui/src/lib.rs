//! `ytb-gpui`: GPUI ネイティブシェル・最小自社 UI 基盤・Windows OS 連携代替。

mod adapters;
pub(crate) mod components;
pub(crate) mod i18n;
pub(crate) mod image_cache;
pub(crate) mod logic;
pub(crate) mod nav_icons;
pub(crate) mod pages;
pub(crate) mod platform;
mod shell;
pub(crate) mod theme;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    px, size, AnyWindowHandle, AppContext, Bounds, SharedString, TitlebarOptions, WindowBounds,
    WindowOptions,
};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};
use ytb_core::{
    chat, db, deep_link, feed, filter, innertube, livewait, metaresolve, mpv, native_host, ports,
    util, workflow, yt, ytapi,
};

use crate::adapters::{GpuiEventSink, GpuiMonitorProvider, GpuiPopupWindow, WinNotifier};
use crate::i18n::{Language, SETTING_UI_LANGUAGE};
use crate::image_cache::{ImageCache, ImageCacheConfig};
use crate::platform::single_instance::{
    acquire_or_forward, bring_current_process_window_to_front, clear_main_window_hwnd,
    find_current_process_first_window, register_main_window_hwnd, resolve_default_pipe_name,
    run_pipe_server, SingleInstanceOutcome, DEFAULT_MUTEX_NAME,
};
use crate::shell::{ShellInit, ShellView, UiFramePerfGuard, UiFramePerfHandle};
use crate::theme::{
    Density, ThemeMode, UiFontFamily, MIN_WINDOW_HEIGHT_PX, MIN_WINDOW_WIDTH_PX,
    SETTING_UI_DENSITY, SETTING_UI_FONT_FAMILY, SETTING_UI_THEME,
};

/// `init_tracing` で stderr レイヤーを有効化するかを判定する（GPUI-OPT-03）。
/// リリース通常起動時は日次ファイルログのみ出力し、デバッグ・計測・明示診断時は stderr も有効化する。
fn should_enable_stderr_layer_with(
    is_debug: bool,
    perf_enabled: bool,
    yb_log_stderr: Option<&std::ffi::OsStr>,
    rust_log_present: bool,
) -> bool {
    is_debug || perf_enabled || yb_log_stderr == Some(std::ffi::OsStr::new("1")) || rust_log_present
}

/// Tokio マルチスレッドランタイムのワーカースレッド数を 2〜4 の範囲に収める（GPUI-OPT-01）。
fn resolve_tokio_worker_threads(available_parallelism: Option<usize>) -> usize {
    available_parallelism.unwrap_or(2).clamp(2, 4)
}

/// 日次ローテーションログの保持ファイル数上限（GPUI-02）。
const MAX_LOG_FILES: usize = 14;
/// パニックログのファイル名（`ytb-core::diag` の収集対象と同一値）。
const PANIC_LOG_FILE_NAME: &str = "yt-browser-panic.log";
/// サイズ上限ローテーション後の世代ファイル名（`ytb-core::diag` の収集対象と同一値）。
const PANIC_LOG_ROTATED_FILE_NAME: &str = "yt-browser-panic.log.1";
/// パニックログ 1 ファイルのサイズ上限（1 MiB）。
const PANIC_LOG_MAX_BYTES: u64 = 1024 * 1024;
/// パニックメッセージ 1 件の最大バイト数（巨大ペイロードによるログ肥大防止）。
const MAX_PANIC_MSG_BYTES: usize = 4096;
/// 切り詰め境界を跨ぐ秘匿値（`AIza` + 35 文字・`"key":` 等）を検出するための先読み幅。
const PANIC_LOOKAHEAD_BYTES: usize = 256;

/// パニックログのローテーション競合を避ける非ブロッキングフラグ。
static PANIC_LOG_ROTATING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct AtomicFlagResetGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for AtomicFlagResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// `SystemTime` を UTC ISO-8601（`YYYY-MM-DDTHH:MM:SS.mmmZ`）へ整形する（ロック不要・外部クレート不要）。
fn format_utc_timestamp(now: std::time::SystemTime) -> String {
    let dur = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn is_ascii_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_hws(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn matches_ascii_prefix_ci(bytes: &[u8], pos: usize, pattern: &[u8]) -> bool {
    bytes
        .get(pos..pos.saturating_add(pattern.len()))
        .is_some_and(|slice| slice.eq_ignore_ascii_case(pattern))
}

fn skip_hws(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(|&b| is_hws(b)) {
        i += 1;
    }
    i
}

fn push_str_slice(out: &mut String, input: &str, start: usize, end: usize) {
    if let Some(slice) = input.get(start..end) {
        out.push_str(slice);
    }
}

/// 引用符付き値の終端（エスケープ済み引用符を飛ばした閉じ引用符の位置）を返す。
fn scan_quoted_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            // 非 ASCII バイトを跨がないよう、次バイトが ASCII のときだけ 2 バイト進める。
            let step = if bytes.get(i + 1).is_some_and(u8::is_ascii) {
                2
            } else {
                1
            };
            i = i.saturating_add(step);
            continue;
        }
        if b == quote {
            break;
        }
        i += 1;
    }
    i.min(bytes.len())
}

/// Rust `fmt::Debug` でエスケープされた引用符付き値（`\"...\"` / `\'...\'`）の終端を返す。
///
/// 連続する `\` の個数が `4k + 1` の閉じ引用符は `\` の位置を、`2m` の外枠閉じ引用符は引用符の位置を返し、
/// `4k + 3` の値内部エスケープ引用符はスキップして走査を継続する。
fn scan_escaped_quoted_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            let mut bs = 0usize;
            while bytes.get(i.saturating_add(bs)) == Some(&b'\\') {
                bs += 1;
            }
            let after_bs = i.saturating_add(bs);
            if bytes.get(after_bs) == Some(&quote) {
                if bs % 2 == 0 {
                    return after_bs;
                }
                if bs % 4 == 1 {
                    return after_bs - 1;
                }
                i = after_bs + 1;
                continue;
            }
            i = after_bs;
            continue;
        }
        if b == quote {
            break;
        }
        i += 1;
    }
    i.min(bytes.len())
}

fn is_escaped_quote_at(bytes: &[u8], pos: usize) -> Option<u8> {
    if bytes.get(pos) != Some(&b'\\') {
        return None;
    }
    match bytes.get(pos.saturating_add(1)) {
        Some(&q @ (b'"' | b'\'')) => Some(q),
        _ => None,
    }
}

fn match_key_at<'a>(
    bytes: &[u8],
    key_start: usize,
    keys: &[&'a [u8]],
    quote: Option<u8>,
    escaped_quote: bool,
) -> Option<(&'a [u8], usize)> {
    for &key in keys {
        if !matches_ascii_prefix_ci(bytes, key_start, key) {
            continue;
        }
        let mut j = key_start + key.len();
        if let Some(q) = quote {
            if escaped_quote {
                if bytes.get(j) != Some(&b'\\') || bytes.get(j.saturating_add(1)) != Some(&q) {
                    continue;
                }
                j += 2;
            } else {
                if bytes.get(j) != Some(&q) {
                    continue;
                }
                j += 1;
            }
        }
        j = skip_hws(bytes, j);
        if !matches!(bytes.get(j), Some(b':' | b'=')) {
            continue;
        }
        j = skip_hws(bytes, j + 1);
        return Some((key, j));
    }
    None
}

/// `key=` / `key:` / `"key":` / `\"key\":` / `"ns.key":`（区切り前後の水平空白許容）に
/// 一致すれば `(一致キー, 値開始位置)` を返す。
fn match_delimited_key<'a>(
    bytes: &[u8],
    i: usize,
    prev: Option<u8>,
    keys: &[&'a [u8]],
    allow_unquoted: bool,
) -> Option<(&'a [u8], usize)> {
    let at_word_start = prev.is_none_or(|b| !is_ascii_ident_byte(b));
    let (quote, escaped_quote) = if prev != Some(b'\\') {
        if let Some(q) = is_escaped_quote_at(bytes, i) {
            (Some(q), true)
        } else if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
            (Some(q), false)
        } else {
            (None, false)
        }
    } else {
        (None, false)
    };
    if quote.is_none() && (!allow_unquoted || !at_word_start) {
        return None;
    }
    let quote_len = match (quote, escaped_quote) {
        (Some(_), true) => 2,
        (Some(_), false) => 1,
        (None, _) => 0,
    };
    let mut key_start = i + quote_len;
    if let Some(matched) = match_key_at(bytes, key_start, keys, quote, escaped_quote) {
        return Some(matched);
    }
    if quote.is_some() {
        while let Some(&b) = bytes.get(key_start) {
            if !is_ascii_ident_byte(b) {
                break;
            }
            let mut seg_end = key_start + 1;
            while bytes.get(seg_end).is_some_and(|&c| is_ascii_ident_byte(c)) {
                seg_end += 1;
            }
            if bytes.get(seg_end) != Some(&b'.') {
                break;
            }
            key_start = seg_end + 1;
            if let Some(matched) = match_key_at(bytes, key_start, keys, quote, escaped_quote) {
                return Some(matched);
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
struct ValueScanOptions {
    stop_on_semicolon: bool,
    stop_on_ws: bool,
    stop_on_amp: bool,
    stop_on_rparen: bool,
}

impl ValueScanOptions {
    const TOKEN: Self = Self {
        stop_on_semicolon: true,
        stop_on_ws: true,
        stop_on_amp: false,
        stop_on_rparen: true,
    };
    const PARAM: Self = Self {
        stop_on_semicolon: true,
        stop_on_ws: true,
        stop_on_amp: true,
        stop_on_rparen: true,
    };
    const COOKIE: Self = Self {
        stop_on_semicolon: false,
        stop_on_ws: false,
        stop_on_amp: false,
        stop_on_rparen: true,
    };
}

fn redact_single_value(
    input: &str,
    bytes: &[u8],
    mut i: usize,
    out: &mut String,
    opts: ValueScanOptions,
) -> usize {
    let mut in_some = false;
    if bytes.get(i..i.saturating_add(5)) == Some(b"Some(") {
        push_str_slice(out, input, i, i + 5);
        let ws_end = skip_hws(bytes, i + 5);
        push_str_slice(out, input, i + 5, ws_end);
        i = ws_end;
        in_some = true;
    } else if bytes.get(i..i.saturating_add(4)) == Some(b"None")
        && !bytes
            .get(i.saturating_add(4))
            .is_some_and(|&b| is_ascii_ident_byte(b))
    {
        push_str_slice(out, input, i, i + 4);
        return i + 4;
    }
    redact_single_value_inner(input, bytes, i, out, opts, in_some)
}

fn redact_single_value_inner(
    input: &str,
    bytes: &[u8],
    mut i: usize,
    out: &mut String,
    opts: ValueScanOptions,
    in_some: bool,
) -> usize {
    if let Some(q) = is_escaped_quote_at(bytes, i) {
        push_str_slice(out, input, i, i + 2);
        let val_start = i + 2;
        let end = scan_escaped_quoted_end(bytes, val_start, q);
        if end > val_start {
            out.push_str("***");
        }
        if bytes.get(end) == Some(&b'\\') && bytes.get(end.saturating_add(1)) == Some(&q) {
            push_str_slice(out, input, end, end + 2);
            return end + 2;
        }
        return end;
    }

    if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
        push_str_slice(out, input, i, i + 1);
        let val_start = i + 1;
        let end = scan_quoted_end(bytes, val_start, q);
        if end > val_start {
            out.push_str("***");
        }
        if bytes.get(end) == Some(&q) {
            push_str_slice(out, input, end, end + 1);
            return end + 1;
        }
        return end;
    }

    let val_start = i;
    while let Some(&b) = bytes.get(i) {
        if (opts.stop_on_ws && b.is_ascii_whitespace())
            || matches!(b, b'\r' | b'\n' | b'"' | b'\'' | b',' | b'}' | b']' | b'>')
            || (b == b'\\' && matches!(bytes.get(i.saturating_add(1)), Some(b'"' | b'\'')))
            || (opts.stop_on_semicolon && b == b';')
            || (opts.stop_on_amp && b == b'&')
            || ((opts.stop_on_rparen || in_some) && b == b')')
        {
            break;
        }
        i += 1;
    }
    if i > val_start {
        out.push_str("***");
    }
    i
}

fn redact_authorization_value(input: &str, bytes: &[u8], mut i: usize, out: &mut String) -> usize {
    const SINGLE_TOKEN_SCHEMES: &[&[u8]] = &[
        b"bearer",
        b"basic",
        b"token",
        b"apikey",
        b"hmac",
        b"negotiate",
        b"ntlm",
        b"dpop",
    ];
    const PARAM_SCHEMES: &[&[u8]] = &[b"digest", b"oauth", b"aws4-hmac-sha256"];
    const SAPISID_SCHEMES: &[&[u8]] = &[b"sapisid1phash", b"sapisid3phash", b"sapisidhash"];

    let mut in_some = false;
    if bytes.get(i..i.saturating_add(5)) == Some(b"Some(") {
        push_str_slice(out, input, i, i + 5);
        let ws_end = skip_hws(bytes, i + 5);
        push_str_slice(out, input, i + 5, ws_end);
        i = ws_end;
        in_some = true;
    } else if bytes.get(i..i.saturating_add(4)) == Some(b"None")
        && !bytes
            .get(i.saturating_add(4))
            .is_some_and(|&b| is_ascii_ident_byte(b))
    {
        push_str_slice(out, input, i, i + 4);
        return i + 4;
    }

    if matches!(bytes.get(i), Some(b'"' | b'\'')) || is_escaped_quote_at(bytes, i).is_some() {
        return redact_single_value_inner(input, bytes, i, out, ValueScanOptions::TOKEN, in_some);
    }

    for &scheme in SINGLE_TOKEN_SCHEMES {
        if matches_ascii_prefix_ci(bytes, i, scheme) {
            let after_scheme = i + scheme.len();
            if bytes.get(after_scheme).is_some_and(|&b| is_hws(b)) {
                let val_start = skip_hws(bytes, after_scheme);
                push_str_slice(out, input, i, val_start);
                return redact_single_value_inner(
                    input,
                    bytes,
                    val_start,
                    out,
                    ValueScanOptions::TOKEN,
                    in_some,
                );
            }
        }
    }

    for &scheme in PARAM_SCHEMES {
        if matches_ascii_prefix_ci(bytes, i, scheme) {
            let after_scheme = i + scheme.len();
            if bytes.get(after_scheme).is_some_and(|&b| is_hws(b)) {
                let val_start = skip_hws(bytes, after_scheme);
                push_str_slice(out, input, i, val_start);
                let mut j = val_start;
                while let Some(&b) = bytes.get(j) {
                    if matches!(b, b';' | b'}' | b']' | b'\r' | b'\n') || (in_some && b == b')') {
                        break;
                    }
                    j += 1;
                }
                if j > val_start {
                    out.push_str("***");
                }
                return j;
            }
        }
    }

    for &scheme in SAPISID_SCHEMES {
        if matches_ascii_prefix_ci(bytes, i, scheme) {
            let after_scheme = i + scheme.len();
            if bytes.get(after_scheme).is_some_and(|&b| is_hws(b)) {
                let val_start = skip_hws(bytes, after_scheme);
                push_str_slice(out, input, i, val_start);
                let mut j = val_start;
                while let Some(&b) = bytes.get(j) {
                    if matches!(
                        b,
                        b',' | b';' | b'}' | b']' | b'"' | b'\'' | b'\r' | b'\n' | b')'
                    ) {
                        break;
                    }
                    j += 1;
                }
                if j > val_start {
                    out.push_str("***");
                }
                return j;
            }
        }
    }

    redact_single_value_inner(input, bytes, i, out, ValueScanOptions::TOKEN, in_some)
}

/// パニックフック内でも安全（ロックフリー・正規表現不使用・O(n)）に秘匿値を伏せ字化する。
/// 対象キー名は `ytb-core::diag` の `SECRET_NAMES` と整合させる。
/// `emit_limit` 未満で開始した秘匿値のみを走査対象とし、`input` の末尾は先読み窓として使用する。
fn redact_panic_secrets_bounded(input: &str, emit_limit: usize) -> String {
    const HEADER_KEYS: &[&[u8]] = &[
        b"authorization",
        b"set-cookie",
        b"cookie",
        b"x-goog-api-key",
        b"x-api-key",
        b"client-id",
    ];
    const VALUE_KEYS: &[&[u8]] = &[
        b"access_token",
        b"refresh_token",
        b"id_token",
        b"client_secret",
        b"client_id",
        b"device_code",
        b"user_code",
        b"api_key",
        b"apikey",
        b"po_token",
        b"session_id",
        b"visitor_data",
        b"continuation",
        b"password",
        b"passwd",
        b"token",
        b"secret",
    ];
    // URL クエリ（`?name=` / `&name=`）および引用符付きキー（`"name":`）でマスクする全集合。
    const ALL_SECRET_KEYS: &[&[u8]] = &[
        b"x-goog-api-key",
        b"refresh_token",
        b"client_secret",
        b"access_token",
        b"visitor_data",
        b"authorization",
        b"continuation",
        b"device_code",
        b"session_id",
        b"set-cookie",
        b"x-api-key",
        b"signature",
        b"client-id",
        b"client_id",
        b"user_code",
        b"id_token",
        b"po_token",
        b"password",
        b"api_key",
        b"cookies",
        b"session",
        b"apikey",
        b"secret",
        b"passwd",
        b"bearer",
        b"cookie",
        b"ipbits",
        b"token",
        b"auth",
        b"lsig",
        b"sig",
        b"pot",
        b"sid",
        b"key",
        b"ip",
    ];

    let bytes = input.as_bytes();
    let scan_end = emit_limit.min(bytes.len());
    let mut out = String::with_capacity(scan_end);
    let mut i = 0;

    while i < scan_end {
        let prev = i.checked_sub(1).and_then(|idx| bytes.get(idx)).copied();
        let at_word_start = prev.is_none_or(|b| !is_ascii_ident_byte(b));

        // 1. 単独の Google API キー（`AIza` + 35 文字以上）
        if at_word_start && bytes.get(i..i.saturating_add(4)) == Some(b"AIza") {
            let mut j = i + 4;
            while bytes.get(j).is_some_and(|&b| is_ascii_ident_byte(b)) {
                j += 1;
            }
            if j - (i + 4) >= 35 {
                out.push_str("***");
                i = j;
                continue;
            }
        }

        // 2. 単独の `Bearer <token>`
        if at_word_start && matches_ascii_prefix_ci(bytes, i, b"bearer") {
            let after = i + 6;
            if bytes.get(after).is_some_and(|&b| is_hws(b)) {
                let val_start = skip_hws(bytes, after);
                push_str_slice(&mut out, input, i, val_start);
                i = redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::TOKEN);
                continue;
            }
        }

        // 3. Twitch IRC 等の `oauth:<token>`
        if at_word_start && matches_ascii_prefix_ci(bytes, i, b"oauth:") {
            let val_start = i + 6;
            push_str_slice(&mut out, input, i, val_start);
            i = redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::TOKEN);
            continue;
        }

        // 4. URL クエリパラメータ（`?name=` / `&name=`）
        if matches!(prev, Some(b'?' | b'&')) {
            if let Some((_, val_start)) = ALL_SECRET_KEYS.iter().find_map(|&key| {
                let after = i + key.len();
                (matches_ascii_prefix_ci(bytes, i, key) && bytes.get(after) == Some(&b'='))
                    .then_some((key, after + 1))
            }) {
                push_str_slice(&mut out, input, i, val_start);
                i = redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::PARAM);
                continue;
            }
        }

        // 5. ヘッダ系（引用符付きキー / `:`・`=` / 複数 Cookie ペア / 認証スキームに対応）
        if let Some((key, val_start)) = match_delimited_key(bytes, i, prev, HEADER_KEYS, true) {
            push_str_slice(&mut out, input, i, val_start);
            i = if key == b"authorization" {
                redact_authorization_value(input, bytes, val_start, &mut out)
            } else if matches!(key, b"cookie" | b"set-cookie") {
                redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::COOKIE)
            } else {
                redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::TOKEN)
            };
            continue;
        }

        // 6. 高信頼の秘匿キー（引用符有無どちらも対象）
        if let Some((_, val_start)) = match_delimited_key(bytes, i, prev, VALUE_KEYS, true) {
            push_str_slice(&mut out, input, i, val_start);
            i = redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::PARAM);
            continue;
        }

        // 7. JSON 等の引用符付きキー（`"key":` 等、`SECRET_NAMES` 全集合）
        if let Some((_, val_start)) = match_delimited_key(bytes, i, prev, ALL_SECRET_KEYS, false) {
            push_str_slice(&mut out, input, i, val_start);
            i = redact_single_value(input, bytes, val_start, &mut out, ValueScanOptions::PARAM);
            continue;
        }

        if let Some(ch) = input.get(i..).and_then(|rest| rest.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// パニックメッセージへ先に秘匿値伏せ字化（改行保持・先読み窓付き）を適用し、
/// その後で改行除去とサイズ上限切り詰めを行う。
fn sanitize_panic_message(raw: &str) -> String {
    let emit_limit = raw.floor_char_boundary(MAX_PANIC_MSG_BYTES);
    let window_end = raw.floor_char_boundary(emit_limit.saturating_add(PANIC_LOOKAHEAD_BYTES));
    let Some(window) = raw.get(..window_end) else {
        return String::new();
    };
    let redacted = redact_panic_secrets_bounded(window, emit_limit);
    let mut out = String::with_capacity(redacted.len().min(MAX_PANIC_MSG_BYTES + 16));
    let mut truncated = raw.len() > emit_limit;
    for ch in redacted.chars() {
        let ch = if ch == '\r' || ch == '\n' { ' ' } else { ch };
        if out.len().saturating_add(ch.len_utf8()) > MAX_PANIC_MSG_BYTES {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    if truncated {
        out.push_str("...(truncated)");
    }
    out
}

/// パニック情報を 1 行のクラッシュログ文字列へ整形する。
fn format_panic_log_line(
    now: std::time::SystemTime,
    thread_name: &str,
    location: Option<&std::panic::Location<'_>>,
    message: &str,
) -> String {
    let ts = format_utc_timestamp(now);
    let clean_thread: String = thread_name
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect();
    let loc = location
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    let sanitized = sanitize_panic_message(message);
    format!("{ts} PANIC thread={clean_thread} location={loc} message={sanitized}\n")
}

/// `PanicHookInfo` からクラッシュログ 1 行を生成する。
fn format_panic_log_entry(
    info: &std::panic::PanicHookInfo<'_>,
    now: std::time::SystemTime,
) -> String {
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    let message = info
        .payload()
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>");
    format_panic_log_line(now, thread_name, info.location(), message)
}

/// ロックフリーかつ二重パニック防止（全 I/O エラー無視）でパニックログへ同期書き出しする。
fn write_panic_log_with_limit(
    log_dir: &Path,
    entry: &str,
    max_bytes: u64,
    rotating: &std::sync::atomic::AtomicBool,
) {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let _ = std::fs::create_dir_all(log_dir);
    let log_path = log_dir.join(PANIC_LOG_FILE_NAME);
    let rotated_path = log_dir.join(PANIC_LOG_ROTATED_FILE_NAME);

    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() > 0
            && meta.len().saturating_add(entry.len() as u64) > max_bytes
            && rotating
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let _reset = AtomicFlagResetGuard(rotating);
            let _ = std::fs::rename(&log_path, &rotated_path);
        }
    }

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = file.write_all(entry.as_bytes());
        let _ = file.flush();
    }
}

/// `panic = "abort"` 下でもパニック位置・メッセージを `log_dir` へ同期記録するフックを登録する。
fn install_panic_hook(log_dir: PathBuf) {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let entry = format_panic_log_entry(info, std::time::SystemTime::now());
        write_panic_log_with_limit(&log_dir, &entry, PANIC_LOG_MAX_BYTES, &PANIC_LOG_ROTATING);
        prev_hook(info);
    }));
}

/// 日次ローリングログアペンダーを生成する。
fn build_rolling_log_appender(
    dir: &std::path::Path,
) -> Result<RollingFileAppender, tracing_appender::rolling::InitError> {
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("yt-browser.log")
        .max_log_files(MAX_LOG_FILES)
        .build(dir)
}

/// 条件付き stderr と日次ローリングファイルへ tracing を初期化する。
fn init_tracing(log_dir: Option<PathBuf>) -> Option<WorkerGuard> {
    let file = log_dir.and_then(|dir| {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("ログディレクトリを作成できません: {e}。stderr のみに出力します");
            return None;
        }
        match build_rolling_log_appender(&dir) {
            Ok(appender) => {
                let (writer, guard) = tracing_appender::non_blocking(appender);
                Some((writer, guard))
            }
            Err(e) => {
                eprintln!("ログファイル出力を初期化できません: {e}。stderr のみに出力します");
                None
            }
        }
    });

    let (file_layer, guard) = match file {
        Some((w, g)) => (Some(fmt::layer().with_writer(w).with_ansi(false)), Some(g)),
        None => (None, None),
    };

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if cfg!(debug_assertions) {
            "debug"
        } else {
            "info"
        })
    });
    let yb_log_stderr = std::env::var_os("YB_LOG_STDERR");
    let stderr_layer = if should_enable_stderr_layer_with(
        cfg!(debug_assertions),
        util::perf::enabled(),
        yb_log_stderr.as_deref(),
        std::env::var_os("RUST_LOG").is_some(),
    ) {
        Some(fmt::layer().with_writer(std::io::stderr))
    } else {
        None
    };
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .with(file_layer)
        .try_init();
    guard
}

/// ホスト OS 統合機能（単一インスタンス制御・Native Messaging 登録・deep-link 登録・Native Messaging IPC）の有効化方針。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostIntegrationPolicy {
    acquire_single_instance: bool,
    register_native_host: bool,
    register_deep_link: bool,
    start_native_ipc: bool,
}

/// `isolated_perf` および `YB_DATA_DIR`（`custom_data_dir`）時は本番レジストリ上書きや
/// 単一インスタンス Mutex・固定 Named Pipe 競合を防ぐため既定でホスト OS 統合を抑止する。
fn resolve_host_integration_policy(
    paths: &platform::paths::AppPaths,
    no_nm_env: bool,
    no_dl_env: bool,
) -> HostIntegrationPolicy {
    if paths.isolated_perf || paths.custom_data_dir {
        return HostIntegrationPolicy {
            acquire_single_instance: false,
            register_native_host: false,
            register_deep_link: false,
            start_native_ipc: false,
        };
    }
    HostIntegrationPolicy {
        acquire_single_instance: true,
        register_native_host: !no_nm_env,
        register_deep_link: !no_dl_env,
        start_native_ipc: true,
    }
}

/// GPUI ネイティブアプリケーションのエントリポイント。
pub fn run() {
    util::perf::mark_process_start();
    let setup_start_ms = util::perf::elapsed_ms();

    let paths = match platform::paths::resolve_app_paths() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("データパスの解決に失敗しました: {e}");
            return;
        }
    };

    let argv: Vec<String> = std::env::args().collect();

    let host_policy = resolve_host_integration_policy(
        &paths,
        std::env::var_os("YB_DEV_NO_NM").is_some_and(|v| v == "1"),
        std::env::var_os("YB_DEV_NO_DEEP_LINK").is_some_and(|v| v == "1"),
    );

    // `isolated_perf` / `YB_DATA_DIR` 時は本番インスタンスとの競合を防ぐため single-instance を抑止する
    let single_instance_guard = if !host_policy.acquire_single_instance {
        None
    } else {
        match resolve_default_pipe_name() {
            Ok(pipe_name) => match acquire_or_forward(DEFAULT_MUTEX_NAME, &pipe_name, &argv) {
                Ok(SingleInstanceOutcome::Primary(guard)) => Some(guard),
                Ok(SingleInstanceOutcome::SecondaryForwarded) => return,
                Err(e) => {
                    eprintln!("単一インスタンス初期化に失敗（続行）: {e}");
                    None
                }
            },
            Err(e) => {
                eprintln!(
                    "単一インスタンス用ユーザー SID の取得に失敗（単一インスタンス制御をスキップ）: {e}"
                );
                None
            }
        }
    };

    if let Err(e) = std::fs::create_dir_all(&paths.data_dir) {
        eprintln!("データディレクトリを作成できません: {e}");
        return;
    }
    if let Err(e) = std::fs::create_dir_all(&paths.socket_dir) {
        eprintln!("ソケットディレクトリを作成できません: {e}");
        return;
    }

    install_panic_hook(paths.log_dir.clone());
    let _log_guard = init_tracing(Some(paths.log_dir.clone()));
    util::perf::log_startup_phase("setup_start", setup_start_ms, None);
    util::perf::log_startup_phase("tracing_ready", util::perf::elapsed_ms(), None);

    // DB 接続と TLS/HTTP クライアント初期化を並列重畳する（GPUI-OPT-01）
    let http_clients_handle = std::thread::spawn(util::http::HttpClients::new);

    let db = match db::Db::connect(&paths.data_dir.join("yt-browser.db")) {
        Ok(db) => db,
        Err(e) => {
            tracing::error!(error = %e, "DB 接続に失敗");
            return;
        }
    };
    util::perf::log_startup_phase("db_ready", util::perf::elapsed_ms(), None);
    tracing::info!(path = %paths.data_dir.display(), "DB 接続を確立");

    // 起動時 UI 設定の先読み（ui.theme / ui.density / ui.font_family / ui.language）
    let initial_theme =
        ThemeMode::from_setting(db.setting_get(SETTING_UI_THEME).ok().flatten().as_deref());
    let initial_density =
        Density::from_setting(db.setting_get(SETTING_UI_DENSITY).ok().flatten().as_deref());
    let initial_ui_font = UiFontFamily::from_setting(
        db.setting_get(SETTING_UI_FONT_FAMILY)
            .ok()
            .flatten()
            .as_deref(),
    );
    let initial_lang = Language::from_setting(
        db.setting_get(SETTING_UI_LANGUAGE)
            .ok()
            .flatten()
            .as_deref(),
    );

    // マルチスレッド Tokio ランタイムを構築し、ytb-core のバックグラウンド処理を集約する
    let worker_threads =
        resolve_tokio_worker_threads(std::thread::available_parallelism().ok().map(|n| n.get()));
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .thread_name("ytb-gpui-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "Tokio ランタイムの構築に失敗");
            return;
        }
    };
    let rt_handle = rt.handle().clone();

    let http_clients = match http_clients_handle.join() {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "HTTP クライアントの初期化に失敗");
            return;
        }
        Err(_) => {
            tracing::error!("HTTP クライアント初期化スレッドが異常終了しました");
            return;
        }
    };

    let image_cache = ImageCache::new(
        http_clients.no_redirect.clone(),
        ImageCacheConfig {
            max_bytes: 64 * 1024 * 1024,
            max_items: 256,
            disk_cache_dir: Some(paths.thumb_cache_dir.clone()),
            ..ImageCacheConfig::default()
        },
    );

    let event_sink_concrete = Arc::new(GpuiEventSink::new());
    event_sink_concrete.set_wake_handler(Arc::new(bring_current_process_window_to_front));
    // バックグラウンドタスク・IPC・deep_link::handle_argv・M4 起動前に購読を開始し、
    // ShellView 初期化前に発火するイベントの取りこぼしを防ぐ
    let event_rx = event_sink_concrete.subscribe();
    let event_sink: Arc<dyn ports::EventSink> = event_sink_concrete.clone();
    let notifier: Arc<dyn ports::NotifierPort> = Arc::new(WinNotifier::new(paths.isolated_perf));
    let popup_window_concrete = Arc::new(GpuiPopupWindow::new());
    let popup_window: Arc<dyn ports::PopupWindowPort> = popup_window_concrete.clone();
    let popup_registry: Arc<dyn shell::PopupWindowRegistry> = popup_window_concrete.clone();
    let subscribe_events: shell::EventSubscribeFn = {
        let sink = Arc::clone(&event_sink_concrete);
        Arc::new(move || sink.subscribe())
    };
    let monitor_provider: Arc<dyn ports::MonitorProvider> = Arc::new(GpuiMonitorProvider::new());

    let innertube = Arc::new(innertube::InnerTube::with_client(
        http_clients.standard.clone(),
    ));
    let ytdlp_resource_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let ytdlp_resolver = yt::YtDlpResolver::new(ytdlp_resource_dir)
        .with_managed_bin_dir(Some(paths.managed_bin_dir.clone()));
    let ytapi_initial_key = db
        .setting_get(ytapi::SETTING_YOUTUBE_API_KEY)
        .ok()
        .flatten();
    let ytapi = Arc::new(ytapi::YtApi::with_client(
        ytapi_initial_key,
        http_clients.standard.clone(),
    ));
    let wheel_lua_path = Some(paths.data_dir.join("mpv").join("wheel.lua"));

    let popup_close_hook: mpv::VideoEndHook = {
        let hook_popup = Arc::clone(&popup_window);
        let hook_db = db.clone();
        Arc::new(
            move |video_id, player_closed, video_changed, has_other_player| {
                chat::popup::handle_player_video_end(
                    hook_popup.as_ref(),
                    &hook_db,
                    video_id,
                    player_closed,
                    video_changed,
                    has_other_player,
                );
            },
        )
    };
    let video_start_hook: mpv::VideoStartHook = {
        let hook_db = db.clone();
        let hook_ytapi = Arc::clone(&ytapi);
        let hook_innertube = Arc::clone(&innertube);
        let hook_resolver = ytdlp_resolver.clone();
        let hook_rt = rt_handle.clone();
        let in_flight = util::InFlightSet::new();
        Arc::new(move |video_id| {
            let Some(guard) = in_flight.try_acquire(video_id) else {
                return;
            };
            let vid = video_id.to_string();
            let db = hook_db.clone();
            let ytapi = Arc::clone(&hook_ytapi);
            let innertube = Arc::clone(&hook_innertube);
            let resolver = hook_resolver.clone();
            hook_rt.spawn(async move {
                let _guard = guard;
                workflow::channel::backfill_history_channel_if_missing(
                    &vid, &db, &ytapi, &innertube, &resolver,
                )
                .await;
            });
        })
    };

    let players = {
        // `PlayerManager::new` 内の `Handle::try_current()` が `spawn_blocking` で
        // `prune_mpv_logs` を非同期退避できるよう、生成スコープのみ Tokio コンテキストへ enter する
        // （終了時の `rt.block_on(players.close_all())` と衝突させないためスコープ限定）。
        let _rt_enter = rt_handle.enter();
        Arc::new(mpv::PlayerManager::new(
            Arc::clone(&event_sink),
            Arc::clone(&monitor_provider),
            db.clone(),
            paths.socket_dir.clone(),
            ytdlp_resolver.clone(),
            wheel_lua_path,
            Some(paths.log_dir.clone()),
            http_clients.standard.clone(),
            popup_close_hook,
            video_start_hook,
        ))
    };

    // NG フィルタ構築は完了待機バリア付きで spawn_blocking へ退避する（GPUI-OPT-01）
    let (ng, ng_init_guard) =
        filter::NgMatcher::new_for_async_refresh(db.clone(), Arc::clone(&event_sink));
    {
        let ng_bg = Arc::clone(&ng);
        rt_handle.spawn_blocking(move || {
            let _guard = ng_init_guard;
            if let Err(e) = ng_bg.refresh() {
                tracing::warn!(error = %e, "NG フィルタの初期読み込みに失敗");
            }
        });
    }

    let chat_poller = Arc::new(chat::ChatPoller::new(
        Arc::clone(&event_sink),
        db.clone(),
        Arc::clone(&players),
        Arc::clone(&popup_window),
        Arc::clone(&innertube),
        Arc::clone(&ng),
    ));

    let shutdown = util::ShutdownToken::new();

    let meta_resolver = metaresolve::MetaResolver::new(
        db.clone(),
        Arc::clone(&event_sink),
        Arc::clone(&ytapi),
        Arc::clone(&innertube),
        http_clients.no_redirect.clone(),
    );
    let meta_wake_hook: feed::MetaWakeHook = {
        let resolver = Arc::clone(&meta_resolver);
        Arc::new(move || resolver.wake_now())
    };
    let twitch_auth =
        ytb_core::twitch::auth::TwitchAuthClient::new(http_clients.no_redirect.clone());
    let twitch_helix =
        ytb_core::twitch::helix::TwitchHelixClient::new(http_clients.no_redirect.clone());
    let twitch_session = ytb_core::twitch_session::TwitchHelixSession::new(
        db.clone(),
        twitch_auth.clone(),
        twitch_helix,
        Arc::clone(&event_sink),
    );
    let feed_poller = feed::FeedPoller::new(
        db.clone(),
        Arc::clone(&event_sink),
        Arc::clone(&notifier),
        meta_wake_hook,
        http_clients.clone(),
    );
    feed_poller.set_twitch_session(Arc::clone(&twitch_session));
    let live_wait = livewait::LiveWaitPoller::new(
        db.clone(),
        Arc::clone(&event_sink),
        Arc::clone(&players),
        Arc::clone(&ytapi),
        Arc::clone(&innertube),
    );
    live_wait.set_twitch_session(Arc::clone(&twitch_session));

    let isolated_scenario = if paths.isolated_perf {
        parse_isolated_perf_scenario(|key| std::env::var(key).ok())
    } else {
        None
    };
    let is_m2_refresh = matches!(isolated_scenario, Some(IsolatedPerfScenario::M2Refresh));

    // バックグラウンドポーラー起動（空 DB / 待機時はアイドル起床 0 回/分）
    // M2 ベンチ実行時は背景ポーリングの二重通信・非決定混入を防ぐ。
    if !is_m2_refresh {
        rt_handle.spawn(feed_poller.clone().run(shutdown.clone()));
        rt_handle.spawn(Arc::clone(&meta_resolver).run(shutdown.clone()));
        rt_handle.spawn(Arc::clone(&live_wait).run(shutdown.clone()));
    }

    let pending_urls = Arc::new(deep_link::PendingOpenUrls::new());

    if !paths.isolated_perf {
        // 単一インスタンス Named Pipe サーバ（現ユーザー SID 限定 ACL）
        if let Some(ref guard) = single_instance_guard {
            let pipe_name = guard.pipe_name().to_string();
            let pipe_pending = Arc::clone(&pending_urls);
            let pipe_events = Arc::clone(&event_sink);
            rt_handle.spawn(run_pipe_server(
                pipe_name,
                shutdown.clone(),
                Arc::new(move |received_argv| {
                    deep_link::handle_argv(&pipe_pending, pipe_events.as_ref(), &received_argv);
                }),
            ));
        }

        // Native Messaging ローカル IPC リスナ（YB_DATA_DIR 時は本番拡張 IPC と競合しないよう抑止）
        if host_policy.start_native_ipc {
            let spawner_handle = rt_handle.clone();
            let spawner: native_host::IpcSpawner = Arc::new(move |fut| {
                spawner_handle.spawn(fut);
            });
            let ipc_pending = Arc::clone(&pending_urls);
            let ipc_events = Arc::clone(&event_sink);
            let on_url: native_host::IpcUrlHandler = Arc::new(move |url| {
                deep_link::handle_open_url(&ipc_pending, ipc_events.as_ref(), &url);
            });
            native_host::start_ipc_listener(&paths.data_dir, spawner, on_url);
        } else {
            tracing::info!(
                "YB_DATA_DIR 分離モードのため単一インスタンス・Native Messaging IPC・レジストリ登録を抑止"
            );
        }

        // 起動時同期 I/O（Native Messaging 登録・deep-link 登録・履歴剪定・自動既読）を退避
        let nm_config_dir = paths.config_dir.clone();
        let bg_data_dir = paths.data_dir.clone();
        let bg_db = db.clone();
        let bg_poller = feed_poller.clone();
        rt_handle.spawn_blocking(move || {
            if host_policy.register_native_host {
                native_host::register(nm_config_dir, &bg_data_dir);
            }
            if host_policy.register_deep_link {
                if let Ok(exe) = std::env::current_exe() {
                    if let Err(e) = platform::deep_link::register_url_scheme_idempotent(&exe) {
                        tracing::warn!(error = %e, "yt-browser:// URL スキームの登録に失敗");
                    }
                }
            }
            if let Err(e) = bg_db.history_prune() {
                tracing::warn!(error = %e, "起動時の履歴剪定に失敗");
            }
            bg_poller.apply_auto_read();
        });
    } else {
        tracing::info!(
            "isolated_perf のため single-instance / IPC / Native Messaging / deep-link 登録を抑止"
        );
    }

    // cold start の argv deep link を取り込む
    deep_link::handle_argv(&pending_urls, event_sink.as_ref(), &argv);

    let ui_frame_perf = UiFramePerfGuard::from_env();
    let ui_frame_perf_handle = ui_frame_perf.as_ref().map(UiFramePerfGuard::handle);

    // isolated_perf 限定ベンチマークシナリオ起動フック（通常起動時は一切発火しない）
    if let Some(scenario) = isolated_scenario {
        let ytdl_format = db
            .setting_get(yt::SETTING_QUALITY_FORMAT)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        spawn_isolated_perf_scenario(
            Arc::clone(&players),
            feed_poller.clone(),
            Arc::clone(&innertube),
            ui_frame_perf_handle,
            &rt_handle,
            scenario,
            ytdl_format,
        );
    }

    util::perf::log_startup_phase("setup_done", util::perf::elapsed_ms(), None);

    let isolated_perf = paths.isolated_perf;
    // GPUI メインループ起動
    let shell_init = ShellInit {
        db: db.clone(),
        paths: paths.clone(),
        rt_handle: rt_handle.clone(),
        http_clients: http_clients.clone(),
        players: Arc::clone(&players),
        chat_poller: Arc::clone(&chat_poller),
        popup_registry,
        subscribe_events,
        ytdlp_resolver,
        ytapi,
        twitch_auth,
        twitch_session,
        innertube,
        ng,
        feed_poller,
        meta_resolver,
        live_wait,
        event_sink: Arc::clone(&event_sink),
        event_rx,
        pending_urls,
        notifier,
        monitor_provider,
        image_cache,
        initial_theme,
        initial_density,
        initial_ui_font,
        initial_lang,
        ui_frame_perf,
    };

    let init_slot = std::sync::Mutex::new(Some(shell_init));
    gpui_platform::application()
        .with_assets(nav_icons::NavIconAssets)
        .run(move |cx| {
            components::bind_keys(cx);
            let main_window_handle: Rc<Cell<Option<AnyWindowHandle>>> = Rc::new(Cell::new(None));
            let closing_children: Rc<Cell<bool>> = Rc::new(Cell::new(false));
            let main_for_close = Rc::clone(&main_window_handle);
            let closing_for_close = Rc::clone(&closing_children);
            cx.on_window_closed(move |cx, _closed_window_id| {
                // メインウィンドウ閉鎖時は開いている全チャットポップアップを確実に閉鎖し、
                // 最終 geometry を確定保存してからアプリを終了する
                if let Some(main_h) = main_for_close.get() {
                    if !cx.windows().contains(&main_h) && !closing_for_close.get() {
                        closing_for_close.set(true);
                        for h in cx.windows() {
                            if let Some(popup_h) = h.downcast::<pages::chat_popup::ChatPopupView>()
                            {
                                let _ = popup_h.update(cx, |view, window, _cx| {
                                    view.finalize_cleanup_with_bounds(window);
                                    window.remove_window();
                                });
                            } else {
                                let _ = h.update(cx, |_, window, _| {
                                    window.remove_window();
                                });
                            }
                        }
                    }
                }
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let bounds = Bounds::centered(None, size(px(960.0), px(640.0)), cx);
            let init = init_slot.lock().ok().and_then(|mut s| s.take());
            if let Some(init) = init {
                const MAIN_WINDOW_TITLE: &str = "yt-browser";
                let main_for_open = Rc::clone(&main_window_handle);
                let open_task = cx.open_window(
                    build_main_window_options(bounds, MAIN_WINDOW_TITLE, isolated_perf),
                    move |window, cx| {
                        // 初回描画・起動時タスクより前にメインハンドル・HWND・16x16 ICON_SMALL を同期登録する
                        main_for_open.set(Some(window.window_handle()));
                        if let Some(hwnd) =
                            platform::find_current_process_window_by_title(MAIN_WINDOW_TITLE)
                                .or_else(find_current_process_first_window)
                        {
                            register_main_window_hwnd(hwnd);
                            platform::apply_app_icon_to_hwnd(hwnd);
                        }
                        cx.new(|cx| ShellView::new(init, window, cx))
                    },
                );
                cx.spawn(async move |cx| match open_task.await {
                    Ok(_handle) => {
                        cx.update(|cx| cx.activate(true));
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "メインウィンドウの作成に失敗");
                        cx.update(|cx| cx.quit());
                    }
                })
                .detach();
            } else {
                cx.activate(true);
            }
        });

    // ---- 終了時クリーンアップ ----
    clear_main_window_hwnd();
    shutdown.cancel();
    platform::notification::shutdown_notification_worker(Duration::from_secs(2));
    popup_window_concrete.close_all_popups();
    rt.block_on(players.close_all());
    chat_poller.stop_all();
    if host_policy.start_native_ipc {
        native_host::cleanup_ipc_endpoint(&paths.data_dir);
    }
    db.wait_lock_release_briefly(Duration::from_millis(200));
    db.try_optimize_on_exit();
    db.try_wal_checkpoint_passive_on_exit();
    rt.shutdown_timeout(Duration::from_secs(2));
    drop(single_instance_guard);
    match platform::spawn_pending_installer_if_requested() {
        Ok(true) => {}
        Ok(false) => {
            if let Err(e) = platform::spawn_pending_restart_if_requested() {
                tracing::error!(error = %e, "再起動プロセスの起動に失敗");
                eprintln!("再起動プロセスの起動に失敗しました: {e}");
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "更新インストーラの起動に失敗");
            eprintln!("更新インストーラの起動に失敗しました: {e}");
        }
    }
}

/// `isolated_perf` 限定で排他起動するベンチマークシナリオ。
#[derive(Debug, Clone, PartialEq, Eq)]
enum IsolatedPerfScenario {
    M2Refresh,
    M4Single {
        video_id: String,
    },
    M5Paused {
        video_id: String,
    },
    QueueSwitch {
        first_video_id: String,
        second_video_id: String,
    },
    MultiPlay {
        video_ids: Vec<String>,
        duration_sec: u64,
    },
}

const DEFAULT_MULTI_PLAY_DURATION_SEC: u64 = 30;
const MAX_MULTI_PLAY_WINDOWS: usize = 4;

fn parse_isolated_perf_scenario<F>(get_env: F) -> Option<IsolatedPerfScenario>
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| {
        get_env(key)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if non_empty("YB_PERF_M2_REFRESH").as_deref() == Some("1") {
        return Some(IsolatedPerfScenario::M2Refresh);
    }
    if let Some(video_id) = non_empty("YB_PERF_M4_VIDEO_ID") {
        return Some(IsolatedPerfScenario::M4Single { video_id });
    }
    if let Some(video_id) = non_empty("YB_PERF_M5_PAUSE_VIDEO_ID") {
        return Some(IsolatedPerfScenario::M5Paused { video_id });
    }
    if let Some(raw) = non_empty("YB_PERF_QUEUE_SWITCH_VIDEOS") {
        let mut parts = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let (Some(first_video_id), Some(second_video_id)) = (parts.next(), parts.next()) {
            return Some(IsolatedPerfScenario::QueueSwitch {
                first_video_id,
                second_video_id,
            });
        }
    }
    if let Some(raw) = non_empty("YB_PERF_MULTI_VIDEO_IDS") {
        let video_ids: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(MAX_MULTI_PLAY_WINDOWS)
            .map(ToString::to_string)
            .collect();
        if !video_ids.is_empty() {
            let duration_sec = non_empty("YB_PERF_MULTI_DURATION_SEC")
                .and_then(|s| s.parse::<u64>().ok())
                .map(|v| v.clamp(1, 600))
                .unwrap_or(DEFAULT_MULTI_PLAY_DURATION_SEC);
            return Some(IsolatedPerfScenario::MultiPlay {
                video_ids,
                duration_sec,
            });
        }
    }
    None
}

async fn wait_for_file_loaded(
    rx: &mut tokio::sync::watch::Receiver<u64>,
    target_count: u64,
    timeout: Duration,
) -> bool {
    if *rx.borrow() >= target_count {
        return true;
    }
    tokio::time::timeout(timeout, async {
        loop {
            if rx.changed().await.is_err() {
                return false;
            }
            if *rx.borrow_and_update() >= target_count {
                return true;
            }
        }
    })
    .await
    .unwrap_or(false)
}

async fn wait_for_prefetch_settled(
    rx: &mut tokio::sync::watch::Receiver<ytb_core::mpv::PrefetchStatus>,
    target_video_id: &str,
    timeout: Duration,
) -> bool {
    let is_settled = |status: &ytb_core::mpv::PrefetchStatus| {
        matches!(
            status,
            ytb_core::mpv::PrefetchStatus::Ready(vid) | ytb_core::mpv::PrefetchStatus::Failed(vid)
                if vid == target_video_id
        )
    };
    if is_settled(&rx.borrow()) {
        return true;
    }
    tokio::time::timeout(timeout, async {
        loop {
            if rx.changed().await.is_err() {
                return false;
            }
            if is_settled(&rx.borrow_and_update()) {
                return true;
            }
        }
    })
    .await
    .unwrap_or(false)
}

fn spawn_isolated_perf_scenario(
    players: Arc<mpv::PlayerManager>,
    feed_poller: Arc<feed::FeedPoller>,
    innertube: Arc<innertube::InnerTube>,
    ui_frame_perf: Option<UiFramePerfHandle>,
    rt_handle: &tokio::runtime::Handle,
    scenario: IsolatedPerfScenario,
    ytdl_format: Option<String>,
) {
    match scenario {
        IsolatedPerfScenario::M2Refresh => {
            rt_handle.spawn(async move {
                feed_poller.poll_due().await;
                match innertube.related("jNQXAC9IVRw").await {
                    Ok(_) => {
                        util::perf::log_startup_phase("m2_done", util::perf::elapsed_ms(), None);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "M2 ベンチの InnerTube 取得に失敗");
                        util::perf::log_startup_phase("m2_error", util::perf::elapsed_ms(), None);
                    }
                }
            });
        }
        IsolatedPerfScenario::M4Single { video_id } => {
            rt_handle.spawn(async move {
                if let Err(e) = players.play(&video_id, 0.0, ytdl_format).await {
                    tracing::warn!(video_id = %video_id, error = %e, "M4 ベンチ再生開始に失敗");
                    util::perf::log_startup_phase("m4_error", util::perf::elapsed_ms(), None);
                }
            });
        }
        IsolatedPerfScenario::M5Paused { video_id } => {
            rt_handle.spawn(async move {
                let instance_id = match players.play(&video_id, 0.0, ytdl_format).await {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::warn!(video_id = %video_id, error = %e, "M5 一時停止ベンチ再生開始に失敗");
                        util::perf::log_startup_phase(
                            "m5_paused_error",
                            util::perf::elapsed_ms(),
                            None,
                        );
                        return;
                    }
                };
                let Some(mut rx) = players.subscribe_file_loaded(instance_id) else {
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "m5_paused_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                };
                if !wait_for_file_loaded(&mut rx, 1, Duration::from_secs(90)).await {
                    tracing::warn!(instance_id, "M5 一時停止ベンチの file-loaded 待機がタイムアウト");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "m5_paused_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                if let Err(e) = players
                    .control(
                        instance_id,
                        &ytb_core::model::PlayerAction::Pause { value: true },
                    )
                    .await
                {
                    tracing::warn!(instance_id, error = %e, "M5 一時停止ベンチの pause(true) に失敗");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "m5_paused_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                let mut pause_reflected = false;
                while tokio::time::Instant::now() < deadline {
                    if players
                        .list()
                        .iter()
                        .any(|p| p.instance_id == instance_id && p.pause)
                    {
                        pause_reflected = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                if !pause_reflected {
                    tracing::warn!(instance_id, "M5 一時停止ベンチの pause=true 反映確認がタイムアウト");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "m5_paused_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                util::perf::log_startup_phase(
                    "m5_paused_ready",
                    util::perf::elapsed_ms(),
                    None,
                );
            });
        }
        IsolatedPerfScenario::QueueSwitch {
            first_video_id,
            second_video_id,
        } => {
            rt_handle.spawn(async move {
                let instance_id = match players
                    .play(&first_video_id, 0.0, ytdl_format)
                    .await
                {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::warn!(video_id = %first_video_id, error = %e, "連続再生切替ベンチの 1 本目再生開始に失敗");
                        util::perf::log_startup_phase(
                            "queue_switch_error",
                            util::perf::elapsed_ms(),
                            None,
                        );
                        return;
                    }
                };
                let Some(mut rx) = players.subscribe_file_loaded(instance_id) else {
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "queue_switch_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                };
                if !wait_for_file_loaded(&mut rx, 1, Duration::from_secs(90)).await {
                    tracing::warn!(instance_id, "連続再生切替ベンチの 1 本目 file-loaded 待機がタイムアウト");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "queue_switch_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                let prefetch_rx = players.subscribe_prefetch_settled(instance_id);
                let queue = vec![ytb_core::model::QueueArmItem {
                    uid: 1,
                    video_id: second_video_id.clone(),
                }];
                if let Err(e) = players.set_queue(instance_id, queue, false, None).await {
                    tracing::warn!(instance_id, error = %e, "連続再生切替ベンチの arm_queue に失敗");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "queue_switch_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                if let Some(mut prx) = prefetch_rx {
                    let _ = wait_for_prefetch_settled(
                        &mut prx,
                        &second_video_id,
                        Duration::from_secs(30),
                    )
                    .await;
                } else {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let before_seq = *rx.borrow();
                if let Err(e) = players.switch(instance_id, &second_video_id, 0.0).await {
                    tracing::warn!(instance_id, error = %e, "連続再生切替ベンチの次項目切替に失敗");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "queue_switch_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                if !wait_for_file_loaded(&mut rx, before_seq + 1, Duration::from_secs(90)).await {
                    tracing::warn!(instance_id, "連続再生切替ベンチの 2 本目 file-loaded 待機がタイムアウト");
                    let _ = players.close(instance_id).await;
                    util::perf::log_startup_phase(
                        "queue_switch_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                }
            });
        }
        IsolatedPerfScenario::MultiPlay {
            video_ids,
            duration_sec,
        } => {
            rt_handle.spawn(async move {
                let mut play_tasks = Vec::with_capacity(video_ids.len());
                for vid in video_ids {
                    let p = Arc::clone(&players);
                    let fmt = ytdl_format.clone();
                    play_tasks.push(tokio::spawn(async move {
                        p.play(&vid, 0.0, fmt).await
                    }));
                }
                let mut instances = Vec::with_capacity(play_tasks.len());
                let mut play_failed = false;
                let mut idx = 0;
                while idx < play_tasks.len() {
                    let task = &mut play_tasks[idx];
                    idx += 1;
                    match task.await {
                        Ok(Ok(instance_id)) => {
                            let Some(rx) = players.subscribe_file_loaded(instance_id) else {
                                play_failed = true;
                                break;
                            };
                            instances.push((instance_id, rx));
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(error = %e, "マルチ再生ベンチのインスタンス起動に失敗");
                            play_failed = true;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "マルチ再生ベンチのタスク実行に失敗");
                            play_failed = true;
                            break;
                        }
                    }
                }
                if play_failed {
                    for rem in &play_tasks[idx..] {
                        rem.abort();
                    }
                    // 別ワーカースレッド上で進行中の spawn・登録完了を待ち切ってから close_all する
                    for rem in &mut play_tasks[idx..] {
                        let _ = rem.await;
                    }
                    players.close_all().await;
                    util::perf::log_startup_phase(
                        "multi_play_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                let mut wait_tasks = Vec::with_capacity(instances.len());
                let mut instance_ids = Vec::with_capacity(instances.len());
                for (inst_id, mut rx) in instances {
                    instance_ids.push(inst_id);
                    wait_tasks.push(tokio::spawn(async move {
                        wait_for_file_loaded(&mut rx, 1, Duration::from_secs(120)).await
                    }));
                }
                let mut wait_failed = false;
                let mut w_idx = 0;
                while w_idx < wait_tasks.len() {
                    let ok = (&mut wait_tasks[w_idx]).await.unwrap_or(false);
                    w_idx += 1;
                    if !ok {
                        tracing::warn!("マルチ再生ベンチの file-loaded 待機がタイムアウト");
                        wait_failed = true;
                        break;
                    }
                }
                if wait_failed {
                    for rem in &wait_tasks[w_idx..] {
                        rem.abort();
                    }
                    for rem in &mut wait_tasks[w_idx..] {
                        let _ = rem.await;
                    }
                    players.close_all().await;
                    util::perf::log_startup_phase(
                        "multi_play_error",
                        util::perf::elapsed_ms(),
                        None,
                    );
                    return;
                }
                for &inst_id in &instance_ids {
                    match players.frame_drop_snapshot(inst_id).await {
                        Ok(snap) => {
                            util::perf::log_frame_drop_snapshot(
                                inst_id,
                                "start",
                                snap.frame_drop_count,
                                snap.fps,
                                snap.time_pos,
                                snap.video_resolution.as_deref(),
                                snap.codec.as_deref(),
                            );
                        }
                        Err(e) => {
                            tracing::warn!(instance_id = inst_id, error = %e, "開始時 frame_drop_snapshot 取得に失敗");
                            players.close_all().await;
                            util::perf::log_startup_phase(
                                "multi_play_error",
                                util::perf::elapsed_ms(),
                                None,
                            );
                            return;
                        }
                    }
                }
                util::perf::log_startup_phase(
                    "multi_play_ready",
                    util::perf::elapsed_ms(),
                    None,
                );
                tokio::time::sleep(Duration::from_secs(duration_sec)).await;
                for &inst_id in &instance_ids {
                    match players.frame_drop_snapshot(inst_id).await {
                        Ok(snap) => {
                            util::perf::log_frame_drop_snapshot(
                                inst_id,
                                "end",
                                snap.frame_drop_count,
                                snap.fps,
                                snap.time_pos,
                                snap.video_resolution.as_deref(),
                                snap.codec.as_deref(),
                            );
                        }
                        Err(e) => {
                            tracing::warn!(instance_id = inst_id, error = %e, "終了時 frame_drop_snapshot 取得に失敗");
                            players.close_all().await;
                            util::perf::log_startup_phase(
                                "multi_play_error",
                                util::perf::elapsed_ms(),
                                None,
                            );
                            return;
                        }
                    }
                }
                // `_kill_perf_tree` 前に全ワーカーへ正常終了（quit IPC）を送り、`YB_PERF_PLAYER_STAGES=1` 等の終了時フラッシュを通過させる
                players.close_all().await;
                if let Some(perf) = ui_frame_perf {
                    perf.flush("multi_play_done");
                }
                util::perf::log_startup_phase(
                    "multi_play_done",
                    util::perf::elapsed_ms(),
                    None,
                );
            });
        }
    }
}

fn build_main_window_options(
    bounds: Bounds<gpui::Pixels>,
    title: &'static str,
    isolated_perf: bool,
) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(title)),
            appears_transparent: false,
            ..Default::default()
        }),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH_PX), px(MIN_WINDOW_HEIGHT_PX))),
        // 計測隔離時は他ウィンドウ前面化による非アクティブ 33.333 ms スロットリングの混入を防ぐ。
        // 通常起動時は省電力のため GPUI 既定値（約 30 fps 上限）を維持する。
        inactive_frame_interval: if isolated_perf {
            None
        } else {
            WindowOptions::default().inactive_frame_interval
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_paths(isolated_perf: bool, custom_data_dir: bool) -> platform::paths::AppPaths {
        platform::paths::AppPaths {
            data_dir: PathBuf::from(r"C:\tmp\ytb"),
            log_dir: PathBuf::from(r"C:\tmp\ytb\logs"),
            config_dir: Some(PathBuf::from(r"C:\Users\dev\AppData\Roaming")),
            socket_dir: PathBuf::from(r"C:\tmp\ytb\run"),
            thumb_cache_dir: PathBuf::from(r"C:\tmp\ytb\cache\thumbs"),
            managed_bin_dir: PathBuf::from(r"C:\tmp\ytb\bin"),
            isolated_perf,
            custom_data_dir,
        }
    }

    /// LI-01: `custom_data_dir` / `isolated_perf` 時は単一インスタンスを含むホスト OS 統合を抑止する。
    #[test]
    fn host_integration_policy_suppresses_on_custom_data_dir_and_isolated_perf() {
        let normal = resolve_host_integration_policy(&sample_paths(false, false), false, false);
        assert!(normal.acquire_single_instance);
        assert!(normal.register_native_host);
        assert!(normal.register_deep_link);
        assert!(normal.start_native_ipc);

        let env_suppressed =
            resolve_host_integration_policy(&sample_paths(false, false), true, true);
        assert!(env_suppressed.acquire_single_instance);
        assert!(!env_suppressed.register_native_host);
        assert!(!env_suppressed.register_deep_link);
        assert!(env_suppressed.start_native_ipc);

        let custom = resolve_host_integration_policy(&sample_paths(false, true), false, false);
        assert!(!custom.acquire_single_instance);
        assert!(!custom.register_native_host);
        assert!(!custom.register_deep_link);
        assert!(!custom.start_native_ipc);

        let perf = resolve_host_integration_policy(&sample_paths(true, false), false, false);
        assert!(!perf.acquire_single_instance);
        assert!(!perf.register_native_host);
        assert!(!perf.register_deep_link);
        assert!(!perf.start_native_ipc);
    }

    /// V41-PERF-003: `isolated_perf` シナリオ環境変数の排他解決とパラメータ解析。
    #[test]
    fn v41_perf_003_parse_isolated_perf_scenario_handles_all_modes_and_exclusivity() {
        let none = parse_isolated_perf_scenario(|_| None);
        assert_eq!(none, None);

        let m2 = parse_isolated_perf_scenario(|k| match k {
            "YB_PERF_M2_REFRESH" => Some("1".to_string()),
            "YB_PERF_M4_VIDEO_ID" => Some("ignored".to_string()),
            _ => None,
        });
        assert_eq!(m2, Some(IsolatedPerfScenario::M2Refresh));

        let m4 = parse_isolated_perf_scenario(|k| match k {
            "YB_PERF_M4_VIDEO_ID" => Some(" dQw4w9WgXcQ ".to_string()),
            "YB_PERF_M5_PAUSE_VIDEO_ID" => Some("ignored".to_string()),
            _ => None,
        });
        assert_eq!(
            m4,
            Some(IsolatedPerfScenario::M4Single {
                video_id: "dQw4w9WgXcQ".to_string()
            })
        );

        let m5 = parse_isolated_perf_scenario(|k| match k {
            "YB_PERF_M5_PAUSE_VIDEO_ID" => Some("vidPause01".to_string()),
            "YB_PERF_QUEUE_SWITCH_VIDEOS" => Some("a,b".to_string()),
            _ => None,
        });
        assert_eq!(
            m5,
            Some(IsolatedPerfScenario::M5Paused {
                video_id: "vidPause01".to_string()
            })
        );

        let qs = parse_isolated_perf_scenario(|k| match k {
            "YB_PERF_QUEUE_SWITCH_VIDEOS" => Some(" vid1 , vid2 , vid3 ".to_string()),
            _ => None,
        });
        assert_eq!(
            qs,
            Some(IsolatedPerfScenario::QueueSwitch {
                first_video_id: "vid1".to_string(),
                second_video_id: "vid2".to_string(),
            })
        );

        let qs_invalid = parse_isolated_perf_scenario(|k| match k {
            "YB_PERF_QUEUE_SWITCH_VIDEOS" => Some("only_one".to_string()),
            _ => None,
        });
        assert_eq!(qs_invalid, None);

        let multi = parse_isolated_perf_scenario(|k| match k {
            "YB_PERF_MULTI_VIDEO_IDS" => Some("v1, v2, v3, v4, v5".to_string()),
            "YB_PERF_MULTI_DURATION_SEC" => Some("45".to_string()),
            _ => None,
        });
        assert_eq!(
            multi,
            Some(IsolatedPerfScenario::MultiPlay {
                video_ids: vec![
                    "v1".to_string(),
                    "v2".to_string(),
                    "v3".to_string(),
                    "v4".to_string(),
                ],
                duration_sec: 45,
            })
        );
    }

    /// GPUI-OPT-01: Tokio ワーカースレッド数が常に 2〜4 へクランプされること。
    #[test]
    fn gpui_opt_01_resolve_tokio_worker_threads_clamps_to_2_4() {
        assert_eq!(resolve_tokio_worker_threads(None), 2);
        assert_eq!(resolve_tokio_worker_threads(Some(1)), 2);
        assert_eq!(resolve_tokio_worker_threads(Some(2)), 2);
        assert_eq!(resolve_tokio_worker_threads(Some(3)), 3);
        assert_eq!(resolve_tokio_worker_threads(Some(4)), 4);
        assert_eq!(resolve_tokio_worker_threads(Some(16)), 4);
    }

    /// GPUI-OPT-03: `init_tracing` の stderr レイヤー有効化条件が設計仕様どおりであること。
    #[test]
    fn gpui_opt_03_stderr_layer_enable_conditions() {
        use std::ffi::OsStr;

        assert!(!should_enable_stderr_layer_with(false, false, None, false));
        assert!(!should_enable_stderr_layer_with(
            false,
            false,
            Some(OsStr::new("0")),
            false
        ));
        assert!(should_enable_stderr_layer_with(true, false, None, false));
        assert!(should_enable_stderr_layer_with(false, true, None, false));
        assert!(should_enable_stderr_layer_with(
            false,
            false,
            Some(OsStr::new("1")),
            false
        ));
        assert!(should_enable_stderr_layer_with(false, false, None, true));
    }

    /// GPUI-02: 日次ローテーションログアペンダーが `MAX_LOG_FILES` を超える旧ログを剪定し、
    /// 無関係なファイルは保持すること。
    #[test]
    fn gpui_02_rolling_log_appender_accepts_max_log_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        const { assert!(MAX_LOG_FILES > 0 && MAX_LOG_FILES <= 14) };
        let old_count = MAX_LOG_FILES + 4;
        for day in 1..=old_count {
            let p = dir.path().join(format!("yt-browser.log.2026-11-{day:02}"));
            std::fs::write(&p, format!("old log {day}\n")).expect("seed old log");
        }
        let unrelated = dir.path().join("keep-me.log");
        std::fs::write(&unrelated, "keep\n").expect("seed unrelated");

        let appender = build_rolling_log_appender(dir.path()).expect("rolling appender");
        drop(appender);

        let matching: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("yt-browser.log.")
            })
            .collect();
        assert!(
            matching.len() <= MAX_LOG_FILES,
            "old log files must be pruned to <= MAX_LOG_FILES={MAX_LOG_FILES}, got {}",
            matching.len()
        );
        assert!(
            matching.len() < old_count,
            "expected pruning of seeded {old_count} log files, got {}",
            matching.len()
        );
        assert!(unrelated.exists(), "unrelated log file must not be deleted");
    }

    /// UI-PERF-01: `isolated_perf` 起動時のみ `inactive_frame_interval` を解除し、通常起動時は GPUI 既定値を維持する。
    #[test]
    fn ui_perf_01_build_main_window_options_disables_inactive_throttle_only_when_isolated() {
        let bounds = Bounds::new(gpui::point(px(0.0), px(0.0)), size(px(960.0), px(640.0)));
        let default_interval = WindowOptions::default().inactive_frame_interval;
        assert!(
            default_interval.is_some(),
            "GPUI default inactive_frame_interval should be Some"
        );

        let isolated = build_main_window_options(bounds, "yt-browser", true);
        assert_eq!(isolated.inactive_frame_interval, None);
        assert_eq!(
            isolated.titlebar.as_ref().and_then(|t| t.title.as_deref()),
            Some("yt-browser")
        );
        assert_eq!(
            isolated.window_min_size,
            Some(size(px(MIN_WINDOW_WIDTH_PX), px(MIN_WINDOW_HEIGHT_PX)))
        );

        let normal = build_main_window_options(bounds, "yt-browser", false);
        assert_eq!(normal.inactive_frame_interval, default_interval);
    }

    /// PANIC-01: パニックログ整形が時刻・スレッド名・発生位置・メッセージを含み、改行と秘匿値を除去する。
    #[test]
    fn panic_01_format_and_sanitize_panic_log_line() {
        let ts = std::time::UNIX_EPOCH + Duration::from_millis(123);
        assert_eq!(format_utc_timestamp(ts), "1970-01-01T00:00:00.123Z");
        let leap =
            std::time::UNIX_EPOCH + Duration::from_secs(1_709_210_096) + Duration::from_millis(789);
        assert_eq!(format_utc_timestamp(leap), "2024-02-29T12:34:56.789Z");

        let bearer_val = format!("{}{}", "tok_", "panic_bearer_val");
        let query_key_val = format!("{}{}", "AIza_", "panic_query_key");
        let client_secret_val = format!("{}{}", "sec_", "panic_client_val");
        let oauth_val = format!("{}{}", "irc_", "panic_oauth_val");
        let quoted_secret_val = format!("{}{}", "qsec_", "with space");
        let raw_msg = format!(
            "boom line1\nline2 Authorization: Bearer {bearer_val}, https://example.com/?key={query_key_val}&ok=1 client_secret={client_secret_val} oauth:{oauth_val} secret=\"{quoted_secret_val}\""
        );
        let line = format_panic_log_line(ts, "main", None, &raw_msg);
        assert!(line
            .starts_with("1970-01-01T00:00:00.123Z PANIC thread=main location=<unknown> message="));
        assert!(line.ends_with('\n'));
        assert!(!line.trim_end_matches('\n').contains('\n'));
        for leaked in [
            bearer_val.as_str(),
            query_key_val.as_str(),
            client_secret_val.as_str(),
            oauth_val.as_str(),
            quoted_secret_val.as_str(),
        ] {
            assert!(!line.contains(leaked), "leaked {leaked}: {line}");
        }
        assert!(line.contains("ok=1"), "{line}");
        assert!(line.contains("***"), "{line}");

        // 多バイト UTF-8 の境界で安全に切り詰められる
        let long_jp = "あ".repeat(MAX_PANIC_MSG_BYTES);
        let truncated = sanitize_panic_message(&long_jp);
        assert!(truncated.ends_with("...(truncated)"));
        assert!(truncated.len() <= MAX_PANIC_MSG_BYTES + "...(truncated)".len());

        // JSON 引用符付きキー、空白入り区切り、引用符付きヘッダ、Set-Cookie、複数 Cookie ペア、
        // Rust Debug の Some("...")、エスケープ引用符、単独 AIza キー、URL クエリ署名系、スレッド名改行
        let gapi_key = format!("{}{}", "AIzaSyD", "12345678901234567890123456789012");
        let json_msg = format!(
            concat!(
                r#"{{"access_token":"j_tok","refresh_token" : "j_ref","client_secret":"j_sec\"tail","#,
                r#""client_id":"j_cid","api_key":"j_api","x-goog-api-key":"j_xg","cookie":"SID=j_sid; SAPISID=j_sapi"}} "#,
                r#"x-goog-api-key: "h_xg" Authorization: "Basic h_basic" Authorization: Bearer "b_quoted" "#,
                r#"Cookie: session=c_one; SID=c_two; SAPISID=c_three, Set-Cookie: SID=sc_val; HttpOnly, "#,
                r#"x-goog-api-key=eq_xg client_secret: Some("dbg_sec") token: Some(dbg_raw) token: None "#,
                r#"invalid key {gapi_key} "#,
                r#"https://rr1.googlevideo.com/videoplayback?sig=q_sig&lsig=q_lsig&signature=q_sign&pot=q_pot&ip=198.51.100.7&ipbits=0&v=keep_v "#,
                r#"Authorization: Bearer keep_ctx_tok while loading key=Enter"#
            ),
            gapi_key = gapi_key,
        );
        let adv_line = format_panic_log_line(ts, "bad\nthread\rname", None, &json_msg);
        assert!(
            !adv_line.trim_end_matches('\n').contains('\n'),
            "{adv_line}"
        );
        assert!(!adv_line.contains('\r'), "{adv_line}");
        assert!(adv_line.contains("thread=bad thread name "), "{adv_line}");
        for leaked in [
            "j_tok",
            "j_ref",
            "j_sec",
            "tail",
            "j_cid",
            "j_api",
            "j_xg",
            "j_sid",
            "j_sapi",
            "h_xg",
            "h_basic",
            "b_quoted",
            "c_one",
            "c_two",
            "c_three",
            "sc_val",
            "eq_xg",
            "dbg_sec",
            "dbg_raw",
            gapi_key.as_str(),
            "q_sig",
            "q_lsig",
            "q_sign",
            "q_pot",
            "198.51.100.7",
            "keep_ctx_tok",
        ] {
            assert!(!adv_line.contains(leaked), "leaked {leaked}: {adv_line}");
        }
        assert!(
            adv_line.contains(r#"client_secret: Some("***")"#),
            "{adv_line}"
        );
        assert!(adv_line.contains("token: Some(***)"), "{adv_line}");
        assert!(adv_line.contains("token: None"), "{adv_line}");
        assert!(adv_line.contains("v=keep_v"), "{adv_line}");
        assert!(adv_line.contains("while loading"), "{adv_line}");
        assert!(adv_line.contains("key=Enter"), "{adv_line}");

        // Debug エスケープ引用符 JSON（値内部 `\\\"` および末尾 `\\\\\"` を含む）、
        // ドット区切り設定キー（`"twitch.access_token"` 等）、非引用 `Some(Bearer ...)` / `Some(Digest ...)`
        let dbg_tok = format!("{}{}", "dbg_at_", "9911");
        let dbg_ref = format!("{}{}", "dbg_rt_", "8822");
        let dbg_sig = format!("{}{}", "dbg_sg_", "7733");
        let dbg_sec_head = format!("{}{}", "dbg_sh_", "6644");
        let dbg_sec_tail = format!("{}{}", "dbg_st_", "5566");
        let dbg_end_bs = format!("{}{}", "dbg_bs_", "4477");
        let dbg_xg = format!("{}{}", "dbg_xg_", "3388");
        let dot_tw_tok = format!("{}{}", "dot_tw_", "2299");
        let dot_po_tok = format!("{}{}", "dot_po_", "1100");
        let dot_api_key = format!("{}{}", "dot_yt_", "0011");
        let dot_cid = format!("{}{}", "dot_ci_", "1234");
        let some_bearer = format!("{}{}", "sb_tok_", "5678");
        let some_digest = format!("{}{}", "sd_tok_", "9012");
        let dbg_raw = format!(
            concat!(
                r#"Err("HTTP 400: {{\"access_token\":\"{dbg_tok}\",\"refresh_token\":\"{dbg_ref}\","#,
                r#"\"client_secret\":\"{dbg_sec_head}\\\"{dbg_sec_tail}\",\"secret\":\"{dbg_end_bs}\\\\\","#,
                r#"\"sig\":\"{dbg_sig}\",\"x-goog-api-key\": \"{dbg_xg}\"}}") "#,
                r#"{{"twitch.access_token": "{dot_tw_tok}", "ytdlp.po_token": "{dot_po_tok}", "#,
                r#""youtube.api_key": "{dot_api_key}", "twitch.client_id": "{dot_cid}"}} "#,
                r#"Authorization: Some(Bearer {some_bearer}) Authorization: Some(Digest username="{some_digest}") "#,
                r#"keep_after_debug=ok"#
            ),
            dbg_tok = dbg_tok,
            dbg_ref = dbg_ref,
            dbg_sec_head = dbg_sec_head,
            dbg_sec_tail = dbg_sec_tail,
            dbg_end_bs = dbg_end_bs,
            dbg_sig = dbg_sig,
            dbg_xg = dbg_xg,
            dot_tw_tok = dot_tw_tok,
            dot_po_tok = dot_po_tok,
            dot_api_key = dot_api_key,
            dot_cid = dot_cid,
            some_bearer = some_bearer,
            some_digest = some_digest,
        );
        let dbg_line = format_panic_log_line(ts, "main", None, &dbg_raw);
        for leaked in [
            dbg_tok.as_str(),
            dbg_ref.as_str(),
            dbg_sec_head.as_str(),
            dbg_sec_tail.as_str(),
            dbg_end_bs.as_str(),
            dbg_sig.as_str(),
            dbg_xg.as_str(),
            dot_tw_tok.as_str(),
            dot_po_tok.as_str(),
            dot_api_key.as_str(),
            dot_cid.as_str(),
            some_bearer.as_str(),
            some_digest.as_str(),
        ] {
            assert!(!dbg_line.contains(leaked), "leaked {leaked}: {dbg_line}");
        }
        assert!(
            dbg_line.contains("Authorization: Some(Bearer ***)"),
            "{dbg_line}"
        );
        assert!(
            dbg_line.contains("Authorization: Some(Digest ***)"),
            "{dbg_line}"
        );
        assert!(dbg_line.contains("keep_after_debug=ok"), "{dbg_line}");

        // 4096 バイト境界を跨ぐ Google API キー（AIza + 35 文字）が先読みで完全伏せ字化されること
        let boundary_key = format!("{}{}", "AIzaSyB", "01234567890123456789012345678901");
        let boundary_prefix = "p".repeat(MAX_PANIC_MSG_BYTES - 10);
        let boundary_msg = format!("{boundary_prefix} {boundary_key} tail");
        let boundary_sanitized = sanitize_panic_message(&boundary_msg);
        assert!(
            !boundary_sanitized.contains("AIza"),
            "boundary key leaked: {boundary_sanitized}"
        );
        assert!(
            boundary_sanitized.ends_with("...(truncated)"),
            "{boundary_sanitized}"
        );

        // 改行前の Cookie / Digest / SAPISIDHASH のみ伏せ字化され、改行以降の後続行が保持されること
        let ml_cookie = format!("{}{}", "ml_sid_", "123");
        let ml_digest = format!("{}{}", "ml_dig_", "456");
        let ml_sapi = format!("{}{}", "ml_sap_", "789");
        let multiline_msg = format!(
            "Cookie: SID={ml_cookie}; SAPISID=keep_drop\nnext_after_cookie\nAuthorization: Digest realm=\"r\", response=\"{ml_digest}\"\nnext_after_digest\nAuthorization: SAPISIDHASH {ml_sapi}\nnext_after_sapi"
        );
        let ml_line = format_panic_log_line(ts, "main", None, &multiline_msg);
        for leaked in [
            ml_cookie.as_str(),
            "keep_drop",
            ml_digest.as_str(),
            ml_sapi.as_str(),
        ] {
            assert!(!ml_line.contains(leaked), "leaked {leaked}: {ml_line}");
        }
        assert!(ml_line.contains("next_after_cookie"), "{ml_line}");
        assert!(ml_line.contains("next_after_digest"), "{ml_line}");
        assert!(ml_line.contains("next_after_sapi"), "{ml_line}");
    }

    /// PANIC-02: パニックログ書き出しが正常追記・サイズ上限超過時のローテーションを行う。
    #[test]
    fn panic_02_write_panic_log_appends_and_rotates_on_size_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rotating = std::sync::atomic::AtomicBool::new(false);
        let first = "1970-01-01T00:00:00.000Z PANIC first entry\n";
        let second = "1970-01-01T00:00:01.000Z PANIC second entry\n";
        let third = "1970-01-01T00:00:02.000Z PANIC third entry\n";
        let fourth = "1970-01-01T00:00:03.000Z PANIC fourth entry\n";

        let limit = (first.len() + second.len() - 1) as u64;
        write_panic_log_with_limit(dir.path(), first, limit, &rotating);
        let active = dir.path().join(PANIC_LOG_FILE_NAME);
        let rotated = dir.path().join(PANIC_LOG_ROTATED_FILE_NAME);
        assert_eq!(std::fs::read_to_string(&active).unwrap(), first);
        assert!(!rotated.exists());

        // 2 回目で上限超過するため 1 回目を `.1` へローテーションする
        write_panic_log_with_limit(dir.path(), second, limit, &rotating);
        assert_eq!(std::fs::read_to_string(&rotated).unwrap(), first);
        assert_eq!(std::fs::read_to_string(&active).unwrap(), second);

        // 3 回目で再度ローテーションされ、`.1` は最新旧世代（second）へ置き換わる
        write_panic_log_with_limit(dir.path(), third, limit, &rotating);
        assert_eq!(std::fs::read_to_string(&rotated).unwrap(), second);
        assert_eq!(std::fs::read_to_string(&active).unwrap(), third);
        assert!(!rotating.load(std::sync::atomic::Ordering::Acquire));

        // 他スレッドがローテーション中（flag == true）ならブロックせず既存ファイルへ追記する
        rotating.store(true, std::sync::atomic::Ordering::Release);
        write_panic_log_with_limit(dir.path(), fourth, limit, &rotating);
        assert_eq!(
            std::fs::read_to_string(&active).unwrap(),
            format!("{third}{fourth}")
        );
        assert_eq!(std::fs::read_to_string(&rotated).unwrap(), second);
        assert!(rotating.load(std::sync::atomic::Ordering::Acquire));
    }

    /// PANIC-03: 書込不能パス（通常ファイルを log_dir として渡す）でもパニックしない。
    #[test]
    fn panic_03_write_panic_log_ignores_unwritable_path_without_panicking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").expect("create blocker file");
        let rotating = std::sync::atomic::AtomicBool::new(false);

        write_panic_log_with_limit(&blocker, "PANIC test\n", 128, &rotating);
        assert!(!rotating.load(std::sync::atomic::Ordering::Acquire));
    }
}
