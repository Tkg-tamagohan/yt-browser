//! mpv プロセス管理と JSON IPC クライアント（設計書 §4.1）。
//! 1 再生 = 1 mpv プロセス + 1 IPC ソケット。マルチビューはインスタンスを増やすだけで済む
//! （仕様決定 B / FR-1）。再生制御はすべてこのモジュールを経由する。

mod backend;
mod devices;
mod error_diag;
mod foreground;
mod ipc;
mod manager;
mod manifest_cache;
pub(crate) mod player;
mod player_args;
mod prefetch;
mod spawn;
mod terminal;

pub use backend::{
    is_valid_player_backend, player_backend, resolve_worker_program, resolve_ytb_player_path,
    PlayerBackend, ENV_YTB_PLAYER_PATH, SETTING_PLAYER_BACKEND,
};
pub(crate) use backend::{socket_timeout_error_for, spawn_error_for};
pub use devices::{list_audio_devices, list_audio_devices_for};
pub(crate) use ipc::IpcClient;
#[doc(hidden)]
pub use ipc::{decode_ipc_line, DecodedIpcLine};
use ipc::{IpcError, IpcEvent, IpcPropData};
#[cfg(test)]
pub(crate) use manager::RecordedPlayCall;
pub use manager::{HistoryChannelHint, PlayerManager, VideoEndHook, VideoStartHook};
pub(crate) use player::event_pump_boxed;
pub use player::{
    FrameDropSnapshot, OverlayMetaUpdate, OverlayQualityOption, OverlaySponsorSegment,
    SmtcMetaUpdate,
};
pub use prefetch::PrefetchStatus;
#[cfg(test)]
pub(crate) use prefetch::{
    IpcManifestPayload, IpcManifestStreamSource, PrefetchContext, PrefetchKey,
    PrefetchResolverHook, PrefetchedManifest,
};
use thiserror::Error;

/// 未設定時の画質式（設計書 §4.3 の 1080p 上限プリセット）。
pub(crate) const DEFAULT_YTDL_FORMAT: &str = "bv*[height<=1080]+ba/b[height<=1080]";

/// 再生用メディア ID から正規視聴 URL を返す。
/// 既存単体テストの短いダミー ID（非 `tw:` かつ `MediaId::parse` 不可）のみ
/// 従来の YouTube watch URL 形式へフォールバックし、不正な `tw:` プレフィックスは
/// YouTube URL へ誤変換しない。
pub(crate) fn watch_url_for_playback(video_id: &str) -> String {
    if let Some(id) = crate::model::MediaId::parse(video_id) {
        return id.watch_url();
    }
    if video_id.starts_with("tw:") {
        return String::new();
    }
    format!("https://www.youtube.com/watch?v={video_id}")
}

/// 指定メディアの `ServiceCapabilities` が `youtube:po_token` 付与を要するときだけ
/// 正規化済み PO Token を返す。Twitch では常に `None`。
pub(crate) fn effective_po_token_for_video(
    video_id: &str,
    po_token: Option<&str>,
) -> Option<String> {
    let supports =
        crate::model::MediaId::parse(video_id).is_none_or(|id| id.capabilities().supports_po_token);
    if !supports {
        return None;
    }
    po_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 指定メディアが SponsorBlock に対応しているか判定する（Twitch では `false`）。
pub(crate) fn supports_sponsorblock_for_video(video_id: &str) -> bool {
    crate::model::MediaId::parse(video_id).is_none_or(|id| id.capabilities().supports_sponsorblock)
}

/// 指定メディアがライブ先読み（`tw:live:*`）対象外か判定する。
pub(crate) fn should_skip_prefetch_for_video(video_id: &str) -> bool {
    let Some(id) = crate::model::MediaId::parse(video_id) else {
        return false;
    };
    id.is_live_id() && !id.capabilities().supports_live_prefetch
}

/// Twitch ライブ（`tw:live:*`）または配信中 Twitch VOD（`is_live == true`）か判定する。
pub(crate) fn is_twitch_live_media(video_id: &str, is_live: bool) -> bool {
    crate::model::MediaId::parse(video_id).is_some_and(|id| {
        id.is_live_id() || (id.service() == crate::model::ServiceKind::Twitch && is_live)
    })
}

/// ホイール分岐スクリプト（設計書 §4.2）。バイナリに埋め込み、
/// 起動時に app_data/mpv/wheel.lua へ書き出して `--script` で読ませる。
pub const WHEEL_LUA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/mpv/wheel.lua"));
/// 設定キー: ホイール音量の変化量（script-opts `wheel-volume_delta` に渡す）。
pub(crate) const SETTING_WHEEL_VOLUME_DELTA: &str = "wheel.volume_delta";
/// 再生窓の初期 `--geometry` 値（DB 設定キー `pip.geometry` を後方互換のため維持）。
pub(crate) const SETTING_PIP_GEOMETRY: &str = "pip.geometry";
/// 設定キー: HDR→SDR 変換のトーンマッピング方式（mpv `--tone-mapping`、仕様決定 Y）。
pub(crate) const SETTING_HDR_TONE_MAPPING: &str = "hdr.tone_mapping";
/// 設定キー: HDR ピーク輝度のフレーム計測（mpv `--hdr-compute-peak`、仕様決定 Y）。
pub(crate) const SETTING_HDR_COMPUTE_PEAK: &str = "hdr.compute_peak";
/// 設定キー: mpv への追加引数（空白区切りで spawn 引数の末尾へ、仕様決定 Y）。
pub const SETTING_MPV_EXTRA_ARGS: &str = "mpv.extra_args";
/// 設定キー: mpv のストリーム読み取りタイムアウト（ミリ秒、仕様決定 BE）。
/// `--stream-lavf-o-append=timeout=<マイクロ秒>` へ換算して渡す。
/// 未設定・空・非整数は既定値として扱い、0 は無効化（引数を付けない）。
pub(crate) const SETTING_MPV_NETWORK_TIMEOUT_MS: &str = "mpv.network_timeout_ms";
/// `mpv.network_timeout_ms` の既定値（30 秒、仕様決定 BE）。
pub(crate) const DEFAULT_NETWORK_TIMEOUT_MS: u64 = 30_000;
/// 設定キー: mpv の `--hwdec` 値（仕様決定 BE）。BG-5 の調査で
/// d3d11va ハードウェアデコードがドライバ内で応答停止（wedge）する事象を
/// 確認したため、回避経路として `no` などへの差し替えを設定化する。
/// 未設定・空・未知の値は `auto-safe`（現行動作）として扱う。
pub(crate) const SETTING_MPV_HWDEC: &str = "mpv.hwdec";
/// `mpv.hwdec` の既定値（仕様決定 BE）。mpv 側既定と同じ `auto-safe`。
pub(crate) const DEFAULT_HWDEC: &str = "auto-safe";
/// 設定キー: mpv の先読みキャッシュ上限（`--demuxer-max-bytes`、Issue #241・仕様決定 C）。
/// `"mpv"` のときは引数を省略し mpv 既定値へ任せる。未設定・空・未知値は `48MiB`。
pub(crate) const SETTING_MPV_DEMUXER_MAX_BYTES: &str = "mpv.demuxer_max_bytes";
/// `mpv.demuxer_max_bytes` の既定値（Issue #241・仕様決定 C）。
pub(crate) const DEFAULT_DEMUXER_MAX_BYTES: &str = "48MiB";
/// 設定キー: mpv の巻き戻しキャッシュ上限（`--demuxer-max-back-bytes`、Issue #241・仕様決定 C）。
/// `"mpv"` のときは引数を省略し mpv 既定値へ任せる。未設定・空・未知値は `16MiB`。
pub(crate) const SETTING_MPV_DEMUXER_MAX_BACK_BYTES: &str = "mpv.demuxer_max_back_bytes";
/// `mpv.demuxer_max_back_bytes` の既定値（Issue #241・仕様決定 C）。
pub(crate) const DEFAULT_DEMUXER_MAX_BACK_BYTES: &str = "16MiB";
/// デマクサキャッシュ上限を mpv 既定へ任せる（引数省略）指定値。
pub(crate) const DEMUXER_LIMIT_MPV_DEFAULT: &str = "mpv";
/// 設定キー: 再生窓を開くディスプレイ（仕様決定 AZ、FR-31）。
/// 値は `monitor_list` が列挙したモニター名。空・未設定は自動（mpv 既定）。
/// 保存名は mpv へ渡さず、起動時にモニター列のインデックスへ解決してから
/// `--screen` へ渡すため、任意の文字列をそのまま保存してよい。
pub(crate) const SETTING_WINDOW_SCREEN: &str = "window.screen";
/// 設定が無い・不正なときの既定値。画面右下寄せの 480x270。
pub(crate) const DEFAULT_PIP_GEOMETRY: &str = "480x270-40-40";
/// 設定キー: 新規インスタンスの初期再生速度（FR-39、仕様決定 BO）。
/// mpv 起動引数 `--speed` へ渡す。受理範囲は 0.25〜4.0 で、
/// 未設定・空・非数・範囲外は既定の 1.0 として扱う。
pub(crate) const SETTING_PLAYER_INITIAL_SPEED: &str = "player.initial_speed";
/// `player.initial_speed` の既定値（FR-39、仕様決定 BO）。
pub(crate) const DEFAULT_INITIAL_SPEED: f64 = 1.0;
/// 設定キー: 新規インスタンスの初期音量（FR-39、仕様決定 BO）。
/// mpv 起動引数 `--volume` へ渡す。受理範囲は 0〜130 で、
/// 未設定・空・非数・範囲外は既定の 100 として扱う。
pub(crate) const SETTING_PLAYER_INITIAL_VOLUME: &str = "player.initial_volume";
/// `player.initial_volume` の既定値（FR-39、仕様決定 BO）。
pub(crate) const DEFAULT_INITIAL_VOLUME: f64 = 100.0;
/// 設定キー: 再生完了時の自動クローズ（FR-43、仕様決定 BS）。
/// `on` のとき、継続再生を伴わない `reason=eof` の終端でインスタンス
/// （mpv 窓とプレイヤーカード）を自動的に畳む。既定は `off`（残す）。
/// 終端時点の設定値で都度判定する。
pub(crate) const SETTING_PLAYER_CLOSE_ON_EOF: &str = "player.close_on_eof";
/// 設定キー: Windows SMTC 連携の有効化（Issue #514）。
/// 既定はオン（`off` / `false` / `0` / `no` のみ無効）。
/// 同梱 `ytb-player` 起動時のみ `--smtc=yes|no` へ反映し、設定変更時は稼働中全 `ytb-player` へ即時適用する。
pub const SETTING_PLAYER_SMTC: &str = "player.smtc";

/// `pip.geometry` / 既定値として受け付ける mpv geometry 形式
/// （`WxH` と任意の `+-x+-y` のみ。mpv に渡す値なので曖昧な入力を残さない）。
pub(crate) fn is_valid_pip_geometry(s: &str) -> bool {
    crate::util::parse_ascii_geometry(s, false).is_some()
}

/// 既定 on の真偽設定値（`chat.popup_ontop` 等）を解釈する。
/// `off` / `false` / `0` / `no`（大小文字・前後空白を許容）だけが `false`、
/// それ以外と未設定は `true` を返す。
pub fn parse_default_on_bool(value: Option<String>) -> bool {
    crate::util::setting_off_disabled(value)
}

/// `WxH±x±y` 形式の geometry 文字列を `(w, h, 位置サフィックス)` に分解する。
/// `is_valid_pip_geometry` の受理形式のみ前提（呼び出し側で検証済み）。
/// 位置部が無い入力は `""` を返す。不正な入力は None。
fn split_pip_geometry(s: &str) -> Option<(u32, u32, &str)> {
    // WxH 部は数字と `x` だけなので、最初の `+`/`-` が位置部の始まり
    let pos_at = s.find(['+', '-']).unwrap_or(s.len());
    let (wh, pos) = s.split_at(pos_at);
    let (w, h) = wh.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?, pos))
}

/// 基底枠 `(w, h)` に表示アスペクト比 `aspect` を内接させたサイズ `(nw, nh)` を返す。
/// `aspect` が未検出・不正（0 以下・非有限）なら元の `(w, h)` を返す。
fn compute_fit_size(w: u32, h: u32, aspect: Option<f64>) -> (u32, u32) {
    let Some(ar) = aspect.filter(|a| a.is_finite() && *a > 0.0) else {
        return (w, h);
    };
    let box_ar = f64::from(w) / f64::from(h);
    if ar >= box_ar {
        (w, (f64::from(w) / ar).round().max(1.0) as u32)
    } else {
        ((f64::from(h) * ar).round().max(1.0) as u32, h)
    }
}

/// 一括整列の格子セル geometry（`WxH+x+y` 等）を上限枠として、動画の DAR に内接する寸法と
/// セル中央配置の新しい geometry を算出する。
/// `aspect` が未取得・不正、または `cell_geometry` が解析不能な場合は元の値を返す。
pub fn fit_tile_cell_geometry(cell_geometry: &str, aspect: Option<f64>) -> String {
    let Some((cell_w, cell_h, pos)) = split_pip_geometry(cell_geometry) else {
        return cell_geometry.to_string();
    };
    let (nw, nh) = compute_fit_size(cell_w, cell_h, aspect);
    if pos.is_empty() {
        return format!("{nw}x{nh}");
    }
    let Some((sx, x, sy, y)) = parse_signed_offset_pair(pos) else {
        return format!("{nw}x{nh}{pos}");
    };
    let dx = cell_w.saturating_sub(nw) / 2;
    let dy = cell_h.saturating_sub(nh) / 2;
    let nx = x.saturating_add(dx);
    let ny = y.saturating_add(dy);
    format!("{nw}x{nh}{sx}{nx}{sy}{ny}")
}

fn parse_signed_offset_pair(pos: &str) -> Option<(char, u32, char, u32)> {
    let mut chars = pos.chars();
    let sx = chars.next()?;
    if sx != '+' && sx != '-' {
        return None;
    }
    let rest = &pos[1..];
    let split = rest.find(['+', '-'])?;
    let x = rest[..split].parse::<u32>().ok()?;
    let second = &rest[split..];
    let sy = second.chars().next()?;
    if sy != '+' && sy != '-' {
        return None;
    }
    let y = second[1..].parse::<u32>().ok()?;
    Some((sx, x, sy, y))
}

/// `hdr.tone_mapping` として受理する値（mpv 0.41 の列挙値のうち、
/// 本アプリが GUI で出す実用的な集合）。`auto` と空文字は未指定として
/// mpv 既定（環境に応じた自動）に任せるためここには含めない。
pub(crate) fn is_valid_tone_mapping(s: &str) -> bool {
    matches!(
        s,
        "clip"
            | "mobius"
            | "reinhard"
            | "hable"
            | "gamma"
            | "linear"
            | "spline"
            | "bt.2390"
            | "bt.2446a"
    )
}

/// `hdr.compute_peak` として受理する値。`auto` と空文字は未指定扱いで
/// mpv 既定（ターゲットが HDR のときのみ計測）に任せる。
pub(crate) fn is_valid_hdr_compute_peak(s: &str) -> bool {
    matches!(s, "yes" | "no")
}

/// `mpv.hwdec` として受理する値（仕様決定 BE）。mpv の `--hwdec` が
/// 取り得る汎用モードと Windows 系メソッド名に限定し、任意文字列の
/// 混入を防ぐ。`no` は HW デコードを無効化する回避策。
pub(crate) fn is_valid_hwdec(s: &str) -> bool {
    matches!(
        s,
        "auto-safe"
            | "auto"
            | "auto-copy"
            | "d3d11va"
            | "d3d11va-copy"
            | "d3d12va"
            | "d3d12va-copy"
            | "dxva2"
            | "dxva2-copy"
            | "nvdec"
            | "nvdec-copy"
            | "vulkan"
            | "no"
    )
}

/// `mpv.hwdec` の保存値を解釈する（仕様決定 BE）。受理集合外は既定値へ戻す。
pub(crate) fn hwdec_mode(value: Option<String>) -> String {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| is_valid_hwdec(v))
        .unwrap_or_else(|| DEFAULT_HWDEC.to_string())
}

/// `mpv.demuxer_max_bytes` として受理する値（Issue #241・仕様決定 C）。
pub(crate) fn is_valid_demuxer_max_bytes(s: &str) -> bool {
    matches!(
        s,
        "16MiB" | "32MiB" | "48MiB" | "64MiB" | "128MiB" | "256MiB" | DEMUXER_LIMIT_MPV_DEFAULT
    )
}

/// `mpv.demuxer_max_bytes` の保存値を mpv 引数値へ解決する（Issue #241・仕様決定 C）。
/// `"mpv"` は `None`（引数省略）、未設定・空・未知値は既定値 `"48MiB"` へフォールバックする。
pub(crate) fn demuxer_max_bytes_arg(value: Option<String>) -> Option<String> {
    let resolved = value
        .map(|v| v.trim().to_string())
        .filter(|v| is_valid_demuxer_max_bytes(v))
        .unwrap_or_else(|| DEFAULT_DEMUXER_MAX_BYTES.to_string());
    if resolved == DEMUXER_LIMIT_MPV_DEFAULT {
        None
    } else {
        Some(resolved)
    }
}

/// `mpv.demuxer_max_back_bytes` として受理する値（Issue #241・仕様決定 C）。
pub(crate) fn is_valid_demuxer_max_back_bytes(s: &str) -> bool {
    matches!(
        s,
        "8MiB" | "16MiB" | "32MiB" | "64MiB" | "128MiB" | DEMUXER_LIMIT_MPV_DEFAULT
    )
}

/// `mpv.demuxer_max_back_bytes` の保存値を mpv 引数値へ解決する（Issue #241・仕様決定 C）。
/// `"mpv"` は `None`（引数省略）、未設定・空・未知値は既定値 `"16MiB"` へフォールバックする。
pub(crate) fn demuxer_max_back_bytes_arg(value: Option<String>) -> Option<String> {
    let resolved = value
        .map(|v| v.trim().to_string())
        .filter(|v| is_valid_demuxer_max_back_bytes(v))
        .unwrap_or_else(|| DEFAULT_DEMUXER_MAX_BACK_BYTES.to_string());
    if resolved == DEMUXER_LIMIT_MPV_DEFAULT {
        None
    } else {
        Some(resolved)
    }
}

/// `mpv.network_timeout_ms` の保存値を解釈する（仕様決定 BE）。
/// 非負の整数だけを受理し、未設定・空・非整数（負数・小数・桁溢れを含む）は
/// 既定値へ戻す。0 は無効化としてそのまま返す。
pub(crate) fn network_timeout_ms(value: Option<String>) -> u64 {
    let Some(v) = value else {
        return DEFAULT_NETWORK_TIMEOUT_MS;
    };
    v.trim()
        .parse::<u64>()
        .unwrap_or(DEFAULT_NETWORK_TIMEOUT_MS)
}

/// `player.initial_speed` の保存値を解釈する（FR-39、仕様決定 BO）。
/// 0.25〜4.0 の数値だけを受理し、未設定・空・非数・範囲外・非有限は既定値へ戻す。
pub(crate) fn initial_speed(value: Option<String>) -> f64 {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && (0.25..=4.0).contains(v))
        .unwrap_or(DEFAULT_INITIAL_SPEED)
}

/// `player.initial_volume` の保存値を解釈する（FR-39、仕様決定 BO）。
/// 0〜130 の数値だけを受理し、未設定・空・非数・範囲外・非有限は既定値へ戻す。
pub(crate) fn initial_volume(value: Option<String>) -> f64 {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && (0.0..=130.0).contains(v))
        .unwrap_or(DEFAULT_INITIAL_VOLUME)
}

/// 実行時の `set_property geometry` で窓の位置オフセット（`±x±y`）が
/// 効く最低 mpv バージョン（仕様決定 BU）。win32 は 0.38 で実行時
/// geometry 更新、x11 は 0.38 で位置修正・0.40 で xy 指定時の移動整理
/// が入っている。それ未満ではサイズだけが適用され位置が残るため、
/// 整列は適用前に拒否する（FR-41、仕様決定 BQ）。
pub(crate) const MIN_TILE_MPV_VERSION: (u32, u32) = (0, 38);

/// `mpv-version` プロパティの文字列（`mpv 0.41.0-...` 形式）から
/// (major, minor) を取り出す。git ビルドなど解釈できない形式は None
/// （その場合は適用可否を判定せず処理を続ける）。
pub(crate) fn mpv_version_tuple(version: &str) -> Option<(u32, u32)> {
    let rest = version.trim().strip_prefix("mpv")?.trim_start();
    let mut it = rest.split('.');
    let major = leading_digits(it.next()?)?.parse().ok()?;
    let minor = leading_digits(it.next()?)?.parse().ok()?;
    Some((major, minor))
}

/// 先頭の連続する ASCII 数字を取り出す。先頭が数字でなければ None。
fn leading_digits(s: &str) -> Option<&str> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    (end > 0).then(|| &s[..end])
}

/// mpv 窓の移動・前面化が関わる操作の可否判定に使う表示環境の分類
/// （FR-41・FR-42、仕様決定 BQ・BR）。値は `windows` / `x11` / `wayland`
/// / `other`。Wayland はプロトコル上クライアント・第三者とも窓の
/// 絶対位置と前面化を決められない恒久制限（仕様決定 BU）。
/// `XDG_SESSION_TYPE` を優先し、未設定では `WAYLAND_DISPLAY` /
/// `DISPLAY` の有無で推す。
pub fn windowing_system() -> &'static str {
    if cfg!(windows) {
        return "windows";
    }
    match std::env::var("XDG_SESSION_TYPE").ok().as_deref() {
        Some("wayland") => return "wayland",
        Some("x11") => return "x11",
        _ => {}
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        return "wayland";
    }
    if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        return "x11";
    }
    "other"
}

/// `player.close_on_eof` の保存値を解釈する（FR-43、仕様決定 BS）。
/// 受理集合は `feed.show_shorts` と同じく明示的な on 系値のみ。
/// 未設定・その他の値は off（既定）として false を返す。
pub(crate) fn close_on_eof_enabled(value: Option<String>) -> bool {
    crate::util::setting_on_enabled(value)
}

/// 終端イベント後にインスタンスを畳む（mpv 窓とカードを閉じる）かの判定
/// （FR-43、仕様決定 BS）。継続再生へ進んだインスタンスは常に残す。
/// 非継続の `reason=eof`（キュー消化完了を含む）だけは `close_on_eof` に従い、
/// `on` なら閉じて `off`（既定）なら残す。eof 以外の終端（error・stop・
/// process_exit 等）は設定に関わらず従来どおり閉じる。
pub(crate) fn close_instance_on_end(reason: &str, continued: bool, close_on_eof: bool) -> bool {
    if continued {
        return false;
    }
    !(reason == "eof" && !close_on_eof)
}

/// `window.screen` に保存したモニター名を、現在接続中のモニター列の
/// インデックスへ解決する（FR-31、仕様決定 AZ）。`--screen` の番号は
/// `available_monitors()` の列挙順と同じ並びを前提とする。
/// 同名モニターが複数あるときは先頭を返す。未設定（空）・現在接続中の
/// モニターに名前が無い場合は None（mpv 既定の配置に任せる）。
pub(crate) fn screen_index_of(names: &[Option<String>], saved: &str) -> Option<u32> {
    if saved.is_empty() {
        return None;
    }
    names
        .iter()
        .position(|n| n.as_deref() == Some(saved))
        .map(|i| i as u32)
}

#[derive(Debug, Error)]
pub enum MpvError {
    #[error("mpv の起動に失敗: {0}。mpv がインストールされているか確認してください")]
    Spawn(#[source] std::io::Error),
    #[error("mpv の IPC ソケットが時間内に作成されなかった（mpv 起動失敗の可能性）")]
    SocketTimeout,
    #[error("mpv IPC: {0}")]
    Ipc(#[from] ipc::IpcError),
    #[error("インスタンス {0} は存在しない（既に終了した可能性がある）")]
    NoSuchInstance(u32),
    #[error("geometry 値が不正です: {0}")]
    InvalidGeometry(String),
    #[error("再生窓の整列には mpv 0.38 以降が必要です（検出: {0}）")]
    MpvTooOld(String),
    #[error(
        "インスタンス {0} の mpv 窓がまだありません（起動直後・窓のない状態では前面化できません）"
    )]
    WindowNotReady(u32),
    #[error("この表示環境（{0}）では mpv 窓の前面化に対応していません")]
    UnsupportedWindowing(String),
    #[error("mpv 窓の前面化に失敗しました: {0}")]
    ForegroundFailed(String),
    #[error("{backend} が見つかりません: {detail}")]
    BackendNotFound {
        backend: PlayerBackend,
        detail: String,
    },
    #[error("{backend} の起動に失敗: {source}")]
    BackendSpawn {
        backend: PlayerBackend,
        #[source]
        source: std::io::Error,
    },
    #[error("{backend} の IPC ソケットが時間内に作成されなかった（{backend} 起動失敗の可能性）")]
    BackendSocketTimeout { backend: PlayerBackend },
}

impl MpvError {
    /// 再生バックエンドの未検出・起動失敗・IPC タイムアウトか（FR-95 診断トースト判定用）。
    pub fn is_backend_startup_error(&self) -> bool {
        matches!(
            self,
            Self::BackendNotFound { .. }
                | Self::BackendSpawn { .. }
                | Self::BackendSocketTimeout { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        close_instance_on_end, close_on_eof_enabled, demuxer_max_back_bytes_arg,
        demuxer_max_bytes_arg, fit_tile_cell_geometry, hwdec_mode, initial_speed, initial_volume,
        is_valid_demuxer_max_back_bytes, is_valid_demuxer_max_bytes, is_valid_hdr_compute_peak,
        is_valid_hwdec, is_valid_pip_geometry, is_valid_tone_mapping, mpv_version_tuple,
        network_timeout_ms, parse_default_on_bool,
        player::{prune_mpv_logs, split_extra_args, video_aspect_of},
        screen_index_of, DEFAULT_DEMUXER_MAX_BACK_BYTES, DEFAULT_DEMUXER_MAX_BYTES, DEFAULT_HWDEC,
        DEFAULT_INITIAL_SPEED, DEFAULT_INITIAL_VOLUME, DEFAULT_NETWORK_TIMEOUT_MS,
    };

    /// `pip.geometry` 受理形式（WxH 必須・符号付き座標は任意・曖昧な入力は残さない）。
    #[test]
    fn pip_geometry_validation() {
        for ok in [
            "480x270",
            "480x270-40-40",
            "1920x1080+0+0",
            "640x360+200-100",
        ] {
            assert!(is_valid_pip_geometry(ok), "{ok} は受理されるべき");
        }
        for ng in [
            "",
            "480",
            "x270",
            "480x",
            "480x270+",
            "480x270+10",
            "abc x 123",
            "480x270+10+10; rm -rf",
            "480*270",
            "-480x270",
        ] {
            assert!(!is_valid_pip_geometry(ng), "{ng} は拒否されるべき");
        }
    }

    /// 既定 on 真偽値パーサ（`chat.popup_ontop` 等）。off 系のみ false、それ以外と未設定は true。
    #[test]
    fn parse_default_on_bool_values() {
        for off in ["off", "OFF", " false ", "0", "no"] {
            assert!(
                !parse_default_on_bool(Some(off.to_string())),
                "{off} は false になるべき"
            );
        }
        for on in ["on", "true", "1", "yes", "", "  ", "invalid"] {
            assert!(
                parse_default_on_bool(Some(on.to_string())),
                "{on} は true になるべき"
            );
        }
        assert!(parse_default_on_bool(None));
    }

    /// P11-TILE-001: 一括整列セルへの DAR 内接＋中央配置計算。
    #[test]
    fn p11_tile_001_fit_tile_cell_geometry_inscribed_and_centered() {
        // 2x2 (1920x1080 -> 960x540 セル) へ 16:9 動画: 隙間なく一致
        assert_eq!(
            fit_tile_cell_geometry("960x540+0+0", Some(16.0 / 9.0)),
            "960x540+0+0"
        );
        assert_eq!(
            fit_tile_cell_geometry("960x540+960+540", Some(16.0 / 9.0)),
            "960x540+960+540"
        );

        // 2x1 (1920x1080 -> 960x1080 セル) へ 16:9 動画: 960x540 で上下中央 (+0+270 / +960+270)
        assert_eq!(
            fit_tile_cell_geometry("960x1080+0+0", Some(16.0 / 9.0)),
            "960x540+0+270"
        );
        assert_eq!(
            fit_tile_cell_geometry("960x1080+960+0", Some(16.0 / 9.0)),
            "960x540+960+270"
        );

        // 9:16 縦長動画を 960x540 セルへ配置: 304x540 で左右中央 (dx = (960 - 304) / 2 = 328)
        assert_eq!(
            fit_tile_cell_geometry("960x540+960+0", Some(9.0 / 16.0)),
            "304x540+1288+0"
        );

        // アスペクト未取得・不正値・不正 geometry はフォールバック
        for bad in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            assert_eq!(fit_tile_cell_geometry("960x540+0+0", bad), "960x540+0+0");
        }
        assert_eq!(fit_tile_cell_geometry("garbage", Some(1.0)), "garbage");
    }

    /// DB-PF-06: `video-params` からのアスペクト取得（FR-19）。`aspect`
    /// を優先し、無効値（0・負・非数）は `dw`/`dh`、さらに `w`/`h` へ
    /// フォールバックする。全候補が無効なら None。
    #[test]
    fn video_aspect_of_fallbacks() {
        use serde_json::json;
        // aspect 優先
        assert_eq!(
            video_aspect_of(&json!({"aspect": 2.385, "w": 854, "h": 358})),
            Some(2.385)
        );
        // aspect が 0/負/非数でも dw/dh へ落ちる（or_else の前に有効性判定する）
        for bad in [json!(0), json!(-1.0), json!("x")] {
            assert_eq!(
                video_aspect_of(&json!({"aspect": bad, "dw": 854, "dh": 358})),
                Some(854.0 / 358.0),
                "{bad} なら dw/dh を使うべき"
            );
        }
        // dw/dh が無ければ w/h へ
        assert_eq!(
            video_aspect_of(&json!({"w": 854, "h": 358})),
            Some(854.0 / 358.0)
        );
        // 寸法が 0・欠損・非数なら None
        for bad in [
            json!({}),
            json!(null),
            json!({"w": 854, "h": 0}),
            json!({"aspect": -2.0, "w": 0, "h": 358}),
        ] {
            assert_eq!(video_aspect_of(&bad), None, "{bad} は None になるべき");
        }
    }

    /// HDR 設定の受理集合（仕様決定 Y）。`auto`/空/未定義値は未指定扱いにするため拒否。
    #[test]
    fn hdr_settings_validation() {
        for ok in [
            "clip", "mobius", "reinhard", "hable", "gamma", "linear", "spline", "bt.2390",
            "bt.2446a",
        ] {
            assert!(is_valid_tone_mapping(ok), "{ok} は受理されるべき");
        }
        for ng in ["", "auto", "yes", "no", "ACES", "hable; rm -rf"] {
            assert!(!is_valid_tone_mapping(ng), "{ng} は拒否されるべき");
        }
        for ok in ["yes", "no"] {
            assert!(is_valid_hdr_compute_peak(ok), "{ok} は受理されるべき");
        }
        for ng in ["", "auto", "true", "1", "clip"] {
            assert!(!is_valid_hdr_compute_peak(ng), "{ng} は拒否されるべき");
        }
    }

    /// `mpv.extra_args` の分割（仕様決定 Y）。引用符内の空白は保持し、
    /// バックスラッシュはエスケープに解釈しない（Windows パスをそのまま書ける）。
    /// 引用開始は引数先頭または `=` 直後のみで、値の途中の引用符はリテラル。
    #[test]
    fn extra_args_split() {
        // 単純な空白区切り
        assert_eq!(
            split_extra_args("--target-colorspace-hint=yes --gpu-api=d3d11"),
            vec!["--target-colorspace-hint=yes", "--gpu-api=d3d11"]
        );
        // 空白を含む値は引用符で 1 引数にまとまる（ICC プロファイルパス想定）
        assert_eq!(
            split_extra_args(r#"--icc-profile="C:\Color Profiles\display.icc" --flag"#),
            vec![r#"--icc-profile=C:\Color Profiles\display.icc"#, "--flag"]
        );
        // 単引用符も同様。連続空白・前後空白は無視
        assert_eq!(
            split_extra_args("  --a='x y'   --b  "),
            vec!["--a=x y", "--b"]
        );
        // 未終端の引用符は残り全体を 1 引数として扱う
        assert_eq!(split_extra_args("--a=\"x y"), vec!["--a=x y"]);
        // 値の途中のアポストロフィはリテラル（引用開始は先頭または `=` 直後のみ）
        assert_eq!(
            split_extra_args("--icc-profile=/home/O'Brien/d.icc --gpu-api=opengl"),
            vec!["--icc-profile=/home/O'Brien/d.icc", "--gpu-api=opengl"]
        );
        // 引数先頭の引用符は区切りとして働く
        assert_eq!(split_extra_args("--a 'x y' --b"), vec!["--a", "x y", "--b"]);
        // 空・空白のみは引数なし
        assert!(split_extra_args("").is_empty());
        assert!(split_extra_args("   ").is_empty());
    }

    /// DB-PF-07: `mpv.network_timeout_ms` の解釈（仕様決定 BE）。
    /// 0 は無効化、正整数はそのまま、未設定・空・非整数は既定値へ戻す。
    #[test]
    fn network_timeout_ms_values() {
        assert_eq!(network_timeout_ms(None), DEFAULT_NETWORK_TIMEOUT_MS);
        assert_eq!(network_timeout_ms(Some("0".to_string())), 0);
        assert_eq!(network_timeout_ms(Some("5000".to_string())), 5_000);
        assert_eq!(network_timeout_ms(Some("  1500  ".to_string())), 1_500);
        // 先頭の `+` は整数パースで受理される
        assert_eq!(network_timeout_ms(Some("+5".to_string())), 5);
        for bad in ["", "  ", "abc", "-1", "1.5", "18446744073709551616"] {
            assert_eq!(
                network_timeout_ms(Some(bad.to_string())),
                DEFAULT_NETWORK_TIMEOUT_MS,
                "{bad} は既定値へ戻すべき"
            );
        }
    }

    /// DB-PF-08: `mpv.hwdec` の受理集合と解釈（仕様決定 BE）。
    /// 受理集合外・未設定・空は `auto-safe`（現行動作）へ戻す。
    #[test]
    fn hwdec_mode_values() {
        for ok in [
            "auto-safe",
            "auto",
            "auto-copy",
            "d3d11va",
            "d3d11va-copy",
            "d3d12va",
            "d3d12va-copy",
            "dxva2",
            "dxva2-copy",
            "nvdec",
            "nvdec-copy",
            "vulkan",
            "no",
        ] {
            assert!(is_valid_hwdec(ok), "{ok} は受理されるべき");
        }
        for ng in ["", "yes", "AUTO-SAFE", "vaapi; rm -rf", "bogus"] {
            assert!(!is_valid_hwdec(ng), "{ng} は拒否されるべき");
        }
        assert_eq!(hwdec_mode(None), DEFAULT_HWDEC);
        assert_eq!(hwdec_mode(Some("no".to_string())), "no");
        assert_eq!(hwdec_mode(Some("  dxva2  ".to_string())), "dxva2");
        assert_eq!(
            hwdec_mode(Some("  d3d12va-copy  ".to_string())),
            "d3d12va-copy"
        );
        for bad in ["", "  ", "AUTO-SAFE", "bogus"] {
            assert_eq!(
                hwdec_mode(Some(bad.to_string())),
                DEFAULT_HWDEC,
                "{bad} は既定値へ戻すべき"
            );
        }
    }

    /// DEMUX-01: `mpv.demuxer_max_bytes` の受理集合と解決（Issue #241・仕様決定 C）。
    /// `"mpv"` は `None`（引数省略）、未設定・空・未知値は `"48MiB"` へフォールバックする。
    #[test]
    fn demuxer_max_bytes_values() {
        for ok in [
            "16MiB", "32MiB", "48MiB", "64MiB", "128MiB", "256MiB", "mpv",
        ] {
            assert!(is_valid_demuxer_max_bytes(ok), "{ok} は受理されるべき");
        }
        for ng in ["", "8MiB", "512MiB", "48mib", "48M", "auto", "48MiB --flag"] {
            assert!(!is_valid_demuxer_max_bytes(ng), "{ng} は拒否されるべき");
        }
        assert_eq!(
            demuxer_max_bytes_arg(None).as_deref(),
            Some(DEFAULT_DEMUXER_MAX_BYTES)
        );
        assert_eq!(demuxer_max_bytes_arg(Some("mpv".to_string())), None);
        assert_eq!(demuxer_max_bytes_arg(Some("  mpv  ".to_string())), None);
        assert_eq!(
            demuxer_max_bytes_arg(Some("  128MiB  ".to_string())).as_deref(),
            Some("128MiB")
        );
        for bad in ["", "  ", "8MiB", "512MiB", "48mib", "bogus"] {
            assert_eq!(
                demuxer_max_bytes_arg(Some(bad.to_string())).as_deref(),
                Some(DEFAULT_DEMUXER_MAX_BYTES),
                "{bad} は既定値へ戻すべき"
            );
        }
    }

    /// DEMUX-02: `mpv.demuxer_max_back_bytes` の受理集合と解決（Issue #241・仕様決定 C）。
    /// `"mpv"` は `None`（引数省略）、未設定・空・未知値は `"16MiB"` へフォールバックする。
    #[test]
    fn demuxer_max_back_bytes_values() {
        for ok in ["8MiB", "16MiB", "32MiB", "64MiB", "128MiB", "mpv"] {
            assert!(is_valid_demuxer_max_back_bytes(ok), "{ok} は受理されるべき");
        }
        for ng in ["", "4MiB", "48MiB", "256MiB", "16mib", "auto", "16MiB;x"] {
            assert!(
                !is_valid_demuxer_max_back_bytes(ng),
                "{ng} は拒否されるべき"
            );
        }
        assert_eq!(
            demuxer_max_back_bytes_arg(None).as_deref(),
            Some(DEFAULT_DEMUXER_MAX_BACK_BYTES)
        );
        assert_eq!(demuxer_max_back_bytes_arg(Some("mpv".to_string())), None);
        assert_eq!(
            demuxer_max_back_bytes_arg(Some("  mpv  ".to_string())),
            None
        );
        assert_eq!(
            demuxer_max_back_bytes_arg(Some("  64MiB  ".to_string())).as_deref(),
            Some("64MiB")
        );
        for bad in ["", "  ", "48MiB", "256MiB", "16mib", "bogus"] {
            assert_eq!(
                demuxer_max_back_bytes_arg(Some(bad.to_string())).as_deref(),
                Some(DEFAULT_DEMUXER_MAX_BACK_BYTES),
                "{bad} は既定値へ戻すべき"
            );
        }
    }

    /// DB-PF-09: mpv ログの保持数上限（仕様決定 BE）。更新時刻の古い順に消えて
    /// 最新 `keep` 世代と `mpv-*.log` 以外のファイルが残る。
    #[test]
    fn prune_mpv_logs_keeps_newest() {
        use std::time::{Duration, SystemTime};
        let dir = tempfile::tempdir().unwrap();
        // mtime を明示して新旧を確定させる（gen 番号が大きいほど新しい）
        let base = SystemTime::now() - Duration::from_secs(10_000);
        for i in 0..5u64 {
            let p = dir.path().join(format!("mpv-100-1-{i}.log"));
            let f = std::fs::File::create(&p).unwrap();
            f.set_modified(base + Duration::from_secs(i)).unwrap();
        }
        // mpv ログ以外のファイルは対象外
        std::fs::write(dir.path().join("app.log"), "x").unwrap();
        std::fs::write(dir.path().join("mpv-notes.txt"), "x").unwrap();

        prune_mpv_logs(dir.path(), 3);
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        // 最新 3 世代（gen 2,3,4）+ 対象外 2 件が残り、古い 0,1 は消える
        assert_eq!(
            names,
            [
                "app.log",
                "mpv-100-1-2.log",
                "mpv-100-1-3.log",
                "mpv-100-1-4.log",
                "mpv-notes.txt",
            ]
        );
        // keep 件以下なら何も消さない
        prune_mpv_logs(dir.path(), 10);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 5);
    }

    /// DB-PF-10: `player.initial_speed` の解釈（FR-39、仕様決定 BO）。
    /// 0.25〜4.0 のみ受理、未設定・非数・範囲外は既定の 1.0 へ戻す。
    #[test]
    fn initial_speed_values() {
        for (input, expected) in [
            (None, DEFAULT_INITIAL_SPEED),
            (Some("1.0"), 1.0),
            (Some("0.25"), 0.25),
            (Some("4.0"), 4.0),
            (Some(" 2.5 "), 2.5),
        ] {
            assert_eq!(
                initial_speed(input.map(|s| s.to_string())),
                expected,
                "{input:?} は {expected} になるべき"
            );
        }
        for bad in [
            "", "  ", "abc", "0", "0.1", "0.24", "4.1", "8", "-1", "inf", "NaN",
        ] {
            assert_eq!(
                initial_speed(Some(bad.to_string())),
                DEFAULT_INITIAL_SPEED,
                "{bad} は既定値へ戻すべき"
            );
        }
    }

    /// DB-PF-11: `player.initial_volume` の解釈（FR-39、仕様決定 BO）。
    /// 0〜130 のみ受理、未設定・非数・範囲外は既定の 100 へ戻す。
    #[test]
    fn initial_volume_values() {
        for (input, expected) in [
            (None, DEFAULT_INITIAL_VOLUME),
            (Some("100"), 100.0),
            (Some("0"), 0.0),
            (Some("130"), 130.0),
            (Some(" 60.5 "), 60.5),
        ] {
            assert_eq!(
                initial_volume(input.map(|s| s.to_string())),
                expected,
                "{input:?} は {expected} になるべき"
            );
        }
        for bad in ["", "  ", "abc", "-1", "130.1", "200", "inf", "NaN"] {
            assert_eq!(
                initial_volume(Some(bad.to_string())),
                DEFAULT_INITIAL_VOLUME,
                "{bad} は既定値へ戻すべき"
            );
        }
    }

    /// DB-PF-12: `player.close_on_eof` の解釈（FR-43、仕様決定 BS）。
    /// 明示的な on 系値のみ true。未設定・その他は off（既定）で false。
    #[test]
    fn close_on_eof_enabled_values() {
        for on in ["on", "true", "1", "yes", "ON", " on "] {
            assert!(
                close_on_eof_enabled(Some(on.to_string())),
                "{on} は on として受理するべき"
            );
        }
        for off in ["off", "false", "0", "no", "", "x"] {
            assert!(
                !close_on_eof_enabled(Some(off.to_string())),
                "{off} は off として扱うべき"
            );
        }
        assert!(!close_on_eof_enabled(None));
    }

    /// DB-PF-13: EOF 自動クローズの終端判定（FR-43、仕様決定 BS）。
    /// 非継続の reason=eof だけが設定に従い、それ以外の終端は常に閉じる。
    #[test]
    fn close_instance_on_end_values() {
        // 設定 off + eof + 非継続 → 残す（窓とカードが残る既定挙動）
        assert!(!close_instance_on_end("eof", false, false));
        // 設定 on + eof + 非継続 → 閉じる（キュー消化完了の eof も同じ経路）
        assert!(close_instance_on_end("eof", false, true));
        // 継続再生へ進んだ終端は設定に関わらず残す
        assert!(!close_instance_on_end("eof", true, true));
        assert!(!close_instance_on_end("eof", true, false));
        // eof 以外の終端（error/stop/process_exit）は設定に関わらず閉じる
        for reason in ["error", "stop", "process_exit", "unknown"] {
            assert!(
                close_instance_on_end(reason, false, false),
                "off でも {reason} 終端は閉じるべき"
            );
            assert!(
                close_instance_on_end(reason, false, true),
                "on で {reason} 終端は閉じるべき"
            );
        }
    }

    /// `window.screen` の保存名 → モニター列インデックスの解決
    /// （FR-31、仕様決定 AZ）。空・未検出は mpv 既定（None）。
    #[test]
    fn screen_index_resolution() {
        let names = vec![
            Some("\\\\.\\DISPLAY1".to_string()),
            Some("\\\\.\\DISPLAY2".to_string()),
        ];
        assert_eq!(screen_index_of(&names, "\\\\.\\DISPLAY2"), Some(1));
        assert_eq!(screen_index_of(&names, ""), None);
        // 切断済み・未知の名前は mpv 既定にフォールバックする
        assert_eq!(screen_index_of(&names, "\\\\.\\DISPLAY9"), None);
        // 名前が取れないモニターは一致対象にしない
        let mixed = vec![None, Some("HDMI-1".to_string())];
        assert_eq!(screen_index_of(&mixed, "HDMI-1"), Some(1));
        // 同名モニターは先頭側を返す
        let dup = vec![Some("M".to_string()), Some("M".to_string())];
        assert_eq!(screen_index_of(&dup, "M"), Some(0));
    }

    /// DB-PT-01: `mpv-version` 文字列の (major, minor) 抽出（FR-41、
    /// 仕様決定 BU の 0.38 判定に使う）。ビルド接尾辞や空白を許容し、
    /// git ビルドなど解釈不能な形式は None。
    #[test]
    fn mpv_version_tuple_parse() {
        assert_eq!(mpv_version_tuple("mpv 0.41.0"), Some((0, 41)));
        assert_eq!(
            mpv_version_tuple("mpv 0.38.0-UNKNOWN-gabcdef"),
            Some((0, 38))
        );
        assert_eq!(mpv_version_tuple("mpv 0.34.1"), Some((0, 34)));
        assert_eq!(mpv_version_tuple("  mpv 0.38+beta  "), Some((0, 38)));
        assert_eq!(mpv_version_tuple("mpv 0.9"), Some((0, 9)));
        for bad in ["mpv", "mpv ", "mpv-git-abcdef", "0.38.0", "mpv x.y"] {
            assert_eq!(mpv_version_tuple(bad), None, "{bad} は None になるべき");
        }
    }
}
