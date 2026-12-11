//! mpv プロセス管理と JSON IPC クライアント（設計書 §4.1）。
//! 1 再生 = 1 mpv プロセス + 1 IPC ソケット。マルチビューはインスタンスを増やすだけで済む
//! （仕様決定 B / FR-1）。再生制御はすべてこのモジュールを経由する。

mod backend;
mod devices;
mod error_diag;
mod foreground;
mod ipc;
mod manager;
pub(crate) mod player;
mod player_args;
mod player_events;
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
use ipc::{IpcError, IpcEvent};
pub use manager::{HistoryChannelHint, PlayerManager, VideoEndHook, VideoStartHook};
pub use player::FrameDropSnapshot;
pub(crate) use player_events::event_pump_boxed;
pub use prefetch::PrefetchStatus;
use thiserror::Error;

/// 未設定時の画質式（設計書 §4.3 の 1080p 上限プリセット）。
pub(crate) const DEFAULT_YTDL_FORMAT: &str = "bv*[height<=1080]+ba/b[height<=1080]";

/// ホイール分岐スクリプト（設計書 §4.2）。バイナリに埋め込み、
/// 起動時に app_data/mpv/wheel.lua へ書き出して `--script` で読ませる。
pub const WHEEL_LUA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/mpv/wheel.lua"));
/// 設定キー: ホイール音量の変化量（script-opts `wheel-volume_delta` に渡す）。
pub(crate) const SETTING_WHEEL_VOLUME_DELTA: &str = "wheel.volume_delta";
/// PiP 小窓の `--geometry` 値（設定キー `pip.geometry`）。
pub(crate) const SETTING_PIP_GEOMETRY: &str = "pip.geometry";
/// 設定キー: 再生の既定表示を PiP 小窓にするか（仕様決定 AJ）。
/// 値は "on" / "off"。未設定・その他の値は "on"（PiP が既定）として扱う。
pub const SETTING_PIP_DEFAULT: &str = "pip.default";
/// 設定キー: PiP 小窓のサイズを動画のアスペクト比に追従させるか（仕様決定 AL）。
/// 値は "on" / "off"。未設定・その他の値は "on"（追従する）として扱う。
pub const SETTING_PIP_FIT_ASPECT: &str = "pip.fit_aspect";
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

/// `pip.geometry` / 既定値として受け付ける mpv geometry 形式
/// （`WxH` と任意の `+-x+-y` のみ。mpv に渡す値なので曖昧な入力を残さない）。
pub(crate) fn is_valid_pip_geometry(s: &str) -> bool {
    crate::util::parse_ascii_geometry(s, false).is_some()
}

/// `pip.default` の保存値を解釈する（仕様決定 AJ）。
/// `off` / `false` / `0` / `no`（大小文字・前後空白を許容）だけが
/// 通常窓既定（false）で、それ以外と未設定は PiP 既定（true）を返す。
/// フロント側の同一解釈は `src/lib/pip.ts` の `pipDefaultEnabled`。
pub fn pip_default_enabled(value: Option<String>) -> bool {
    crate::util::setting_off_disabled(value)
}

/// `pip.fit_aspect` の保存値を解釈する（仕様決定 AL）。
/// `pip.default` と同じ受理集合: `off` / `false` / `0` / `no`
/// （大小文字・前後空白を許容）だけが追従なし（false）で、
/// それ以外と未設定は追従あり（true）を返す。
/// フロント側の同一解釈は `src/lib/pip.ts` の `pipFitAspectEnabled`。
pub fn pip_fit_aspect_enabled(value: Option<String>) -> bool {
    pip_default_enabled(value)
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

/// PiP 小窓のサイズを動画のアスペクト比へ追従させる（仕様決定 AL、FR-19）。
/// `base`（`pip.geometry` の `WxH±x±y`）の WxH を上限枠として、
/// 表示アスペクト比を保ったまま内接するサイズに丸める。位置サフィックスは
/// そのまま維持する（隅アンカーが変わらない）。`aspect` が未検出・不正
/// （0 以下・非有限）なら `base` をそのまま返す。
pub(crate) fn fit_pip_geometry(base: &str, aspect: Option<f64>) -> String {
    let Some((w, h, pos)) = split_pip_geometry(base) else {
        return base.to_string();
    };
    let (nw, nh) = compute_fit_size(w, h, aspect);
    format!("{nw}x{nh}{pos}")
}

/// PiP 小窓のサイズのみを動画のアスペクト比へ追従させる（FR-103、仕様決定 EJ）。
/// `video-params` 変化や設定変更の再適用時に位置オフセット（`±x±y`）を送らず
/// `WxH` だけを返すことで、ユーザーが手動移動した位置を維持する。
/// `aspect` が未検出・不正なら基底枠の `WxH`（位置なし）を返す。
pub(crate) fn fit_pip_size(base: &str, aspect: Option<f64>) -> String {
    let Some((w, h, _pos)) = split_pip_geometry(base) else {
        return base.to_string();
    };
    let (nw, nh) = compute_fit_size(w, h, aspect);
    format!("{nw}x{nh}")
}

/// 目標の `geometry` が直前の送信値 `sent` と実質同一かを判定する（FR-103、仕様決定 EJ）。
/// 完全一致に加えて、`target` が位置なし（`WxH` のみ）の場合は `sent` のサイズ部と
/// 一致していれば再送信を抑止する（例: PiP 起動時の `480x270-40-40` 後に 16:9 動画の
/// `video-params` で `480x270` が算出されたときに不要な再送信を避ける）。
pub(crate) fn geometry_already_applied(sent: Option<&str>, target: &str) -> bool {
    let Some(prev) = sent else {
        return false;
    };
    if prev == target {
        return true;
    }
    match (split_pip_geometry(prev), split_pip_geometry(target)) {
        (Some((pw, ph, _)), Some((tw, th, ""))) => pw == tw && ph == th,
        _ => false,
    }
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
    #[error("インスタンス {0} は PiP 表示ではありません")]
    NotPip(u32),
    #[error("PiP 窓の整列には mpv 0.38 以降が必要です（検出: {0}）")]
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
        demuxer_max_bytes_arg, fit_pip_geometry, fit_pip_size, geometry_already_applied,
        hwdec_mode, initial_speed, initial_volume, is_valid_demuxer_max_back_bytes,
        is_valid_demuxer_max_bytes, is_valid_hdr_compute_peak, is_valid_hwdec,
        is_valid_pip_geometry, is_valid_tone_mapping, mpv_version_tuple, network_timeout_ms,
        pip_default_enabled, pip_fit_aspect_enabled,
        player::{prune_mpv_logs, split_extra_args, video_aspect_of},
        screen_index_of, DEFAULT_DEMUXER_MAX_BACK_BYTES, DEFAULT_DEMUXER_MAX_BYTES, DEFAULT_HWDEC,
        DEFAULT_INITIAL_SPEED, DEFAULT_INITIAL_VOLUME, DEFAULT_NETWORK_TIMEOUT_MS,
    };

    /// 設計書 §4.5 の `pip.geometry` 受理形式（mpv に渡す値なので
    /// WxH 必須・符号付き座標は任意・曖昧な入力は残さない）。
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

    /// `pip.default` の解釈（仕様決定 AJ）。off 系のみ通常窓既定、
    /// それ以外と未設定は PiP 既定。
    #[test]
    fn pip_default_enabled_values() {
        for off in ["off", "OFF", " false ", "0", "no"] {
            assert!(
                !pip_default_enabled(Some(off.to_string())),
                "{off} は通常窓既定になるべき"
            );
        }
        for on in ["on", "true", "1", "yes", "", "  ", "invalid"] {
            assert!(
                pip_default_enabled(Some(on.to_string())),
                "{on} は PiP 既定になるべき"
            );
        }
        assert!(pip_default_enabled(None));
    }

    /// DB-PF-01: `pip.fit_aspect` の解釈（仕様決定 AL）。off 系のみ追従なし、
    /// それ以外と未設定は追従あり（既定 on）。
    #[test]
    fn pip_fit_aspect_enabled_values() {
        for off in ["off", "OFF", " false ", "0", "no"] {
            assert!(
                !pip_fit_aspect_enabled(Some(off.to_string())),
                "{off} は追従なしになるべき"
            );
        }
        for on in ["on", "true", "1", "yes", "", "  ", "invalid"] {
            assert!(
                pip_fit_aspect_enabled(Some(on.to_string())),
                "{on} は追従ありになるべき"
            );
        }
        assert!(pip_fit_aspect_enabled(None));
    }

    /// DB-PF-02: 枠内フィット（FR-19）。枠より横長の動画は高さが縮み、
    /// 位置サフィックスは維持される。
    #[test]
    fn fit_pip_geometry_wide() {
        // 2.39:1 相当（854x358）を 480x270 枠へ内接 → 480x201
        assert_eq!(
            fit_pip_geometry("480x270-40-40", Some(854.0 / 358.0)),
            "480x201-40-40"
        );
        // 位置部なしの geometry も受理される
        assert_eq!(fit_pip_geometry("480x270", Some(854.0 / 358.0)), "480x201");
    }

    /// DB-PF-03: 枠内フィット（FR-19）。枠より縦長の動画は幅が縮む。
    #[test]
    fn fit_pip_geometry_tall() {
        // 9:16（0.5625）を 480x270 枠へ内接 → 152x270
        assert_eq!(
            fit_pip_geometry("480x270-40-40", Some(9.0 / 16.0)),
            "152x270-40-40"
        );
        // 1:1 は 270x270
        assert_eq!(
            fit_pip_geometry("480x270-40-40", Some(1.0)),
            "270x270-40-40"
        );
    }

    /// DB-PF-04: 枠と同じ比率（16:9）はそのまま。丸めで 1px 未満にならない。
    #[test]
    fn fit_pip_geometry_same_and_tiny() {
        assert_eq!(
            fit_pip_geometry("480x270-40-40", Some(16.0 / 9.0)),
            "480x270-40-40"
        );
        // 極端な横長（100:1）でも高さは最低 1px を維持する
        assert_eq!(
            fit_pip_geometry("480x270-40-40", Some(100.0)),
            "480x5-40-40"
        );
    }

    /// FR-103（仕様決定 EJ）: 位置オフセットを含まないサイズ専用ヘルパー `fit_pip_size`。
    /// 座標 `±x±y` を除去して `WxH` のみを返し、手動移動した位置を保持する。
    #[test]
    fn fit_pip_size_drops_offset_and_fits_aspect() {
        assert_eq!(
            fit_pip_size("480x270-40-40", Some(854.0 / 358.0)),
            "480x201"
        );
        assert_eq!(fit_pip_size("480x270-40-40", Some(9.0 / 16.0)), "152x270");
        assert_eq!(fit_pip_size("480x270+100+200", Some(16.0 / 9.0)), "480x270");
        // aspect 未取得・不正時は基底枠のサイズ部のみを返す
        for bad in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            assert_eq!(fit_pip_size("480x270-40-40", bad), "480x270");
        }
        assert_eq!(fit_pip_size("garbage", Some(1.0)), "garbage");
    }

    /// FR-103（仕様決定 EJ）: `geometry_already_applied` の重複送信抑止。
    /// 位置なし目標 `WxH` は直前送信値のサイズ部一致で再送信を抑止し、
    /// 位置付き目標は位置変更を反映するため完全一致のみ抑止する。
    #[test]
    fn geometry_already_applied_deduplicates_size_only() {
        assert!(!geometry_already_applied(None, "480x270"));
        assert!(geometry_already_applied(
            Some("480x270-40-40"),
            "480x270-40-40"
        ));
        assert!(geometry_already_applied(Some("480x270-40-40"), "480x270"));
        assert!(!geometry_already_applied(Some("480x270-40-40"), "152x270"));
        // 位置指定あり（pip_tile や PiP 切替）はサイズ同一でも位置付き送信を通す
        assert!(!geometry_already_applied(
            Some("480x270"),
            "480x270+120+120"
        ));
        assert!(!geometry_already_applied(
            Some("480x270-40-40"),
            "480x270+120+120"
        ));
    }

    /// DB-PF-05: アスペクト未取得・不正値・不正 geometry はベース値をそのまま返す。
    #[test]
    fn fit_pip_geometry_fallback() {
        for base in ["480x270-40-40", "640x360"] {
            for bad in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
                assert_eq!(
                    fit_pip_geometry(base, bad),
                    base,
                    "{base} / {bad:?} はベース値を返すべき"
                );
            }
        }
        // 受理形式でない文字列は無加工で返す（呼び出し側は検証済み前提だが
        // 壊れた値を増幅させない）
        assert_eq!(fit_pip_geometry("garbage", Some(1.0)), "garbage");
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
