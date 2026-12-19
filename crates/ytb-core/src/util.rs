//! モジュール横断で使う同期系の共有ユーティリティ。

pub mod dpapi;
pub mod http;
pub mod job_object;
pub mod perf;
pub mod shorts_cache;

use std::sync::{Mutex, MutexGuard};

/// Windows でコンソール系の子プロセス（mpv.exe / yt-dlp.exe）を spawn すると
/// 黒いコンソール窓が一瞬表示される。CREATE_NO_WINDOW で抑制する。
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Mutex のポイズンを握りつぶしてロックする。ロック保持中にパニックしない
/// 実装なので安全側に倒す。
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 未設定時は false とし、明示的なオン値（`on` / `true` / `1` / `yes`、
/// 前後空白・大文字小文字を許容）のときだけ true を返す。
pub fn setting_on_enabled(value: Option<String>) -> bool {
    match value {
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        ),
        None => false,
    }
}

/// 未設定時は true（既定オン）とし、明示的なオフ値（`off` / `false` / `0` / `no`、
/// 前後空白・大文字小文字を許容）のときだけ false を返す。
pub fn setting_off_disabled(value: Option<String>) -> bool {
    match value {
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "false" | "0" | "no"
        ),
        None => true,
    }
}

/// epoch ミリ秒を `"YYYY-MM-DDTHH:MM:SS+00:00"`（UTC の ISO 表記）へ戻す。
/// `iso8601_ms` の逆変換。civil-from-days（Howard Hinnant）で曜日を
/// 使わず日付を復元する。
pub fn iso_utc(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (h, mi, s) = (rem / 3_600_000, (rem / 60_000) % 60, (rem / 1_000) % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// `"YYYY-MM-DDTHH:MM:SS(.sss)?(Z|±HH:MM)"` を epoch ミリ秒へ変換する最小パーサ。
/// YouTube のタイムスタンプ形式（`liveBroadcastDetails` / Data API v3）を扱う。
pub fn iso8601_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |i: usize, n: usize| -> Option<i64> {
        let slice = b.get(i..i + n)?;
        if !slice.iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut x = 0i64;
        for c in slice {
            x = x * 10 + (c - b'0') as i64;
        }
        Some(x)
    };
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // days-from-civil（Howard Hinnant の式）で 1970-01-01 からの日数を得る
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let mut ms = (days * 86_400 + h * 3_600 + mi * 60 + sec) * 1_000;
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(|c| c.is_ascii_digit()) {
            i += 1;
        }
        let digits = i - start;
        if digits == 0 {
            return None;
        }
        // 小数秒はミリ秒（3 桁）へ丸める
        let f = num(start, digits.min(3))?;
        ms += f * 10i64.pow(3 - digits.min(3) as u32);
    }
    match b.get(i) {
        None => {}
        Some(&b'Z' | &b'z') => {
            if i + 1 != b.len() {
                return None;
            }
        }
        Some(sign @ (&b'+' | &b'-')) => {
            let has_colon = b.get(i + 3) == Some(&b':');
            let oh = num(i + 1, 2)?;
            let (om, end) = if has_colon {
                (num(i + 4, 2)?, i + 6)
            } else {
                (num(i + 3, 2)?, i + 5)
            };
            if end != b.len() || oh > 23 || om > 59 {
                return None;
            }
            let off = (oh * 3_600 + om * 60) * 1_000;
            ms += if *sign == b'+' { -off } else { off };
        }
        _ => return None,
    }
    Some(ms)
}

/// ISO 8601 期間文字列（`"P0D"`, `"PT0S"`, `"P#DT#H#M#S"`）を秒数へ変換する。
/// ライブ配信の `"P0D"` / `"PT0S"` は `Some(0)` を返す。
/// 月・年・週（`Y`/`M`/`W` の日付部）や負数・逆順・空形式（`"P"`, `"PT"`）は拒否する。
pub(crate) fn parse_iso8601_duration(s: &str) -> Option<i64> {
    let rest = s.strip_prefix('P')?;
    if rest.is_empty() {
        return None;
    }
    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => {
            if t.is_empty() {
                return None;
            }
            (d, Some(t))
        }
        None => (rest, None),
    };
    let mut total: i64 = 0;
    let mut any = false;

    if !date_part.is_empty() {
        let days_str = date_part.strip_suffix('D')?;
        if days_str.is_empty() || !days_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let days: i64 = days_str.parse().ok()?;
        total = total.checked_add(days.checked_mul(86_400)?)?;
        any = true;
    }

    if let Some(t) = time_part {
        let mut cur = t;
        let mut stage = 0u8;
        while !cur.is_empty() {
            let num_end = cur.bytes().position(|b| !b.is_ascii_digit())?;
            if num_end == 0 {
                return None;
            }
            let val: i64 = cur[..num_end].parse().ok()?;
            let unit = cur.as_bytes()[num_end];
            let (next_stage, mult) = match unit {
                b'H' if stage < 1 => (1, 3_600),
                b'M' if stage < 2 => (2, 60),
                b'S' if stage < 3 => (3, 1),
                _ => return None,
            };
            stage = next_stage;
            total = total.checked_add(val.checked_mul(mult)?)?;
            any = true;
            cur = &cur[num_end + 1..];
        }
    }

    any.then_some(total)
}

/// アプリ終了をバックグラウンドポーラーへ伝える軽量キャンセルトークン（Phase 2A / Issue #239）。
/// `tokio::sync::watch` を利用するため、既にキャンセル済みでも取りこぼさず即時返却する。
#[derive(Clone)]
pub struct ShutdownToken {
    tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
    rx: tokio::sync::watch::Receiver<bool>,
}

impl Default for ShutdownToken {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownToken {
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::watch::channel(false);
        Self {
            tx: std::sync::Arc::new(tx),
            rx,
        }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        let _ = self.rx.wait_for(|&v| v).await;
    }
}

/// `parse_ascii_geometry` の解析結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedGeometry {
    pub w: u32,
    pub h: u32,
    pub offset: Option<(i32, i32)>,
}

/// 標準ライブラリのみの手書き ASCII geometry パーサ（決定 B / Phase 2A / Issue #239）。
///
/// BNF: `W "x" H [ ("+"|"-") X ("+"|"-") Y ]`
/// - 各数値は ASCII 数字のみ（先頭ゼロ許容・空白不可）。
/// - 幅・高さは 2〜5 桁、座標オフセットは 1〜5 桁。
/// - `require_offset` が `true` の場合は座標オフセットを必須とする。
pub(crate) fn parse_ascii_geometry(s: &str, require_offset: bool) -> Option<ParsedGeometry> {
    let b = s.as_bytes();
    let mut i = 0usize;

    let read_digits = |i: &mut usize, min_len: usize, max_len: usize| -> Option<&str> {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        let len = *i - start;
        if (min_len..=max_len).contains(&len) {
            Some(&s[start..*i])
        } else {
            None
        }
    };

    let w_str = read_digits(&mut i, 2, 5)?;
    if b.get(i) != Some(&b'x') {
        return None;
    }
    i += 1;
    let h_str = read_digits(&mut i, 2, 5)?;
    let w: u32 = w_str.parse().ok()?;
    let h: u32 = h_str.parse().ok()?;

    if i == b.len() {
        return if require_offset {
            None
        } else {
            Some(ParsedGeometry { w, h, offset: None })
        };
    }

    let read_signed = |i: &mut usize| -> Option<i32> {
        let sign = match b.get(*i) {
            Some(&b'+') => 1i32,
            Some(&b'-') => -1i32,
            _ => return None,
        };
        *i += 1;
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        let len = *i - start;
        if !(1..=5).contains(&len) {
            return None;
        }
        let mag: i32 = s[start..*i].parse().ok()?;
        Some(sign * mag)
    };

    let x = read_signed(&mut i)?;
    let y = read_signed(&mut i)?;
    if i != b.len() {
        return None;
    }
    Some(ParsedGeometry {
        w,
        h,
        offset: Some((x, y)),
    })
}

/// 同一キー（`video_id` 等）の並列重複実行を抑止する RAII ガード付き集合（仕様決定 DY）。
#[derive(Clone, Default)]
pub struct InFlightSet {
    inner: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// `InFlightSet::try_acquire` が返す RAII ガード。ドロップ時にキーを自動解放する。
pub struct InFlightGuard {
    inner: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        lock(&self.inner).remove(&self.key);
    }
}

impl InFlightSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// `key` が未登録なら登録して RAII ガードを返す。既に実行中なら `None`。
    pub fn try_acquire(&self, key: &str) -> Option<InFlightGuard> {
        let owned = key.to_string();
        if !lock(&self.inner).insert(owned.clone()) {
            return None;
        }
        Some(InFlightGuard {
            inner: std::sync::Arc::clone(&self.inner),
            key: owned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_on_enabled_accepts_explicit_on_values() {
        for v in ["on", "ON", " true ", "1", "Yes"] {
            assert!(
                setting_on_enabled(Some(v.to_string())),
                "expected true for {v:?}"
            );
        }
        for v in ["off", "false", "0", "no", "", "maybe"] {
            assert!(
                !setting_on_enabled(Some(v.to_string())),
                "expected false for {v:?}"
            );
        }
        assert!(!setting_on_enabled(None));
    }

    #[test]
    fn setting_off_disabled_defaults_true_unless_explicit_off() {
        assert!(setting_off_disabled(None));
        for v in ["on", "true", "1", "yes", "", "maybe"] {
            assert!(
                setting_off_disabled(Some(v.to_string())),
                "expected true for {v:?}"
            );
        }
        for v in ["off", "OFF", " false ", "0", "No"] {
            assert!(
                !setting_off_disabled(Some(v.to_string())),
                "expected false for {v:?}"
            );
        }
    }

    /// P2A-07: 手書き ASCII geometry パーサの境界値テスト（決定 B / Issue #239）。
    /// 0 桁・1 桁・5 桁・6 桁・先頭ゼロ・空白・非 ASCII・負座標・オフセット必須/任意を検証する。
    #[test]
    fn p2a_07_parse_ascii_geometry_boundaries() {
        assert_eq!(
            parse_ascii_geometry("10x10", false),
            Some(ParsedGeometry {
                w: 10,
                h: 10,
                offset: None,
            })
        );
        assert_eq!(
            parse_ascii_geometry("99999x99999+0-0", false),
            Some(ParsedGeometry {
                w: 99999,
                h: 99999,
                offset: Some((0, 0)),
            })
        );
        assert_eq!(
            parse_ascii_geometry("00480x00270+00001-99999", true),
            Some(ParsedGeometry {
                w: 480,
                h: 270,
                offset: Some((1, -99999)),
            })
        );
        assert_eq!(
            parse_ascii_geometry("360x560-120+8", true),
            Some(ParsedGeometry {
                w: 360,
                h: 560,
                offset: Some((-120, 8)),
            })
        );
        assert_eq!(parse_ascii_geometry("360x560", true), None);

        for ng in [
            "",
            "x100",
            "100x",
            "9x100",
            "100x9",
            "100000x100",
            "100x100000",
            "100x100+",
            "100x100+10",
            "100x100+10+",
            "100x100+100000+0",
            "100x100+0-100000",
            " 100x100",
            "100x100 ",
            "100 x100",
            "100x100 +0+0",
            "100X100",
            "４８０x２７０",
            "480x270+１０+１０",
            "-480x270+0+0",
            "480x270+0+0+0",
        ] {
            assert_eq!(
                parse_ascii_geometry(ng, false),
                None,
                "require_offset=false で {ng:?} は拒否されるべき"
            );
            assert_eq!(
                parse_ascii_geometry(ng, true),
                None,
                "require_offset=true で {ng:?} は拒否されるべき"
            );
        }
    }
}
