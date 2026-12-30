//! mpv 互換ワーカー（mpv / ytb-player）の起動引数構築、ログファイル管理、プロパティ値の純粋変換ロジック。
use super::{PlayerBackend, WHEEL_LUA};
use crate::model::SubTrack;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `PlayerManager::play` に渡す起動条件。再起動で再利用するため Clone 可能にする。
#[derive(Clone)]
pub(crate) struct SpawnOptions {
    /// 起動する再生バックエンド（`mpv` / `ytb-player`）。
    pub(crate) backend: PlayerBackend,
    /// 実際に起動する実行ファイルのパス（`mpv` または解決済み `ytb-player`）。
    pub(crate) worker_program: PathBuf,
    pub(crate) video_id: String,
    /// レジューム開始位置（秒）。0 なら先頭から。
    pub(crate) start_sec: f64,
    /// `--ytdl-format` に渡す画質式。
    pub(crate) ytdl_format: String,
    /// `ytdl_hook-ytdl_path` に渡す yt-dlp のパス。None なら mpv の既定解決に任せる。
    pub(crate) ytdlp_path: Option<String>,
    /// PO Token（設定 `ytdlp.po_token`、FR-86・仕様決定 DK）。mpv が ytdl_hook
    /// 経由で起動する yt-dlp へ `--ytdl-raw-options` で伝える値。
    /// 呼び出し側で設定値を解決済み。None なら引数を付けない。
    pub(crate) po_token: Option<String>,
    /// yt-dlp へ `--js-runtimes deno:<絶対パス>` で伝える deno（Issue #513）。
    /// 設定 `deno.path` またはアプリ管理ディレクトリ由来の絶対パスだけを呼び出し側で解決済み。
    /// None なら引数を付けず、yt-dlp 既定の PATH 探索に委ねる（従来互換）。
    pub(crate) js_runtime_deno: Option<PathBuf>,
    /// `--script` に渡す wheel.lua のパス（app_data/mpv/wheel.lua）。
    pub(crate) wheel_script: Option<PathBuf>,
    /// `wheel-volume_delta` に渡す音量変化量。None なら Lua 既定（2）。
    pub(crate) wheel_volume_delta: Option<String>,
    /// 再生窓の初期 `--geometry` 値（設定キー `pip.geometry`、未設定時は `480x270-40-40`）。
    pub(crate) window_geometry: String,
    /// `--tone-mapping` に渡す方式名（設定 `hdr.tone_mapping`、仕様決定 Y）。
    /// None なら mpv 既定（auto）。
    pub(crate) tone_mapping: Option<String>,
    /// `--hdr-compute-peak` に渡す値（設定 `hdr.compute_peak`、仕様決定 Y）。
    /// None なら mpv 既定（auto）。
    pub(crate) hdr_compute_peak: Option<String>,
    /// 空白区切りの追加 mpv 引数（設定 `mpv.extra_args`、仕様決定 Y）。
    /// spawn 引数の末尾に置いて固定引数を上書きできるようにする。
    pub(crate) extra_args: Option<String>,
    /// `--screen` に渡すディスプレイ番号（設定 `window.screen` 由来、
    /// FR-31・仕様決定 AZ）。呼び出し側でモニター名→列挙順へ解決済み。
    /// None なら mpv 既定の配置に任せる。
    pub(crate) screen: Option<u32>,
    /// ストリーム読み取りタイムアウト（ミリ秒、設定 `mpv.network_timeout_ms`、
    /// 仕様決定 BE）。0 なら引数を付けない（無効化）。
    pub(crate) network_timeout_ms: u64,
    /// `--hwdec` に渡す値（設定 `mpv.hwdec`、仕様決定 BE）。
    /// 呼び出し側で受理集合へ解決済み。d3d11va 系で応答停止する環境への
    /// 回避策として `no` を任意適用できるようにする設定。
    pub(crate) hwdec: String,
    /// `--demuxer-max-bytes` に渡す先読みキャッシュ上限（設定 `mpv.demuxer_max_bytes`、
    /// Issue #241・仕様決定 C）。`"mpv"` 選択時は `None`（引数省略）。
    pub(crate) demuxer_max_bytes: Option<String>,
    /// `--demuxer-max-back-bytes` に渡す巻き戻しキャッシュ上限（設定 `mpv.demuxer_max_back_bytes`、
    /// Issue #241・仕様決定 C）。`"mpv"` 選択時は `None`（引数省略）。
    pub(crate) demuxer_max_back_bytes: Option<String>,
    /// `--log-file` の出力先ディレクトリ（アプリログと同じ場所、仕様決定 BE）。
    /// None なら引数を付けない。
    pub(crate) log_dir: Option<PathBuf>,
    /// `--speed` に渡す初期再生速度（設定 `player.initial_speed`、
    /// FR-39・仕様決定 BO）。呼び出し側で受理範囲へ解決済み。
    pub(crate) initial_speed: f64,
    /// `--volume` に渡す初期音量（設定 `player.initial_volume`、
    /// FR-39・仕様決定 BO）。呼び出し側で受理範囲へ解決済み。
    pub(crate) initial_volume: f64,
    /// Windows SMTC 連携を有効にするか（設定 `player.smtc`、Issue #514）。
    /// `PlayerBackend::YtbPlayer` の起動時のみ `--smtc=yes` / `--smtc=no` として付与する。
    pub(crate) smtc_enabled: bool,
}

/// SpawnOptions から mpv の起動引数を組み立てる。初回 spawn と自動再起動
/// （仕様決定 BE）の両方で同じ手順を使う。
pub(super) fn mpv_args(
    opts: &SpawnOptions,
    socket_path: &Path,
    log_file: Option<PathBuf>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--idle=yes".into(),
        format!("--input-ipc-server={}", socket_path.display()),
        "--ytdl=yes".into(),
        format!("--ytdl-format={}", opts.ytdl_format),
        "--hr-seek=yes".into(),
        "--cache=yes".into(),
        // HW デコード方式は設定 `mpv.hwdec`（仕様決定 BE、既定 auto-safe）。
        // d3d11va がドライバ内で wedge する環境では `no` で回避できる
        format!("--hwdec={}", opts.hwdec),
        "--keep-open=yes".into(),
        // 連続再生時のウィンドウ位置・大きさおよびフルスクリーン維持（FR-103、仕様決定 EJ）。
        // 自動リサイズを全インスタンス既定で抑止し、VO 再生成によるフルスクリーン解除や
        // 位置リセットを防ぐため --force-window=yes を併用する（Phase 0 実機確認済み）
        "--auto-window-resize=no".into(),
        "--force-window=yes".into(),
        // 初期速度・初期音量（FR-39、仕様決定 BO）。稼働中インスタンスへの
        // 速度・音量変更は従来どおりセッション限り（DB へ保存しない）
        format!("--speed={}", opts.initial_speed),
        format!("--volume={}", opts.initial_volume),
        // アプリ識別のためタイトルに動画 ID を入れる
        format!("--title={}-yt-browser", opts.video_id),
    ];
    // ネットワーク読み取りタイムアウト（仕様決定 BE）。0 は無効化として省略する。
    // ffmpeg のプロトコル層オプションはマイクロ秒単位で、HLS デマクサが
    // 内部で張るセグメント接続にも伝播する
    if opts.network_timeout_ms > 0 {
        args.push(format!(
            "--stream-lavf-o-append=timeout={}",
            opts.network_timeout_ms.saturating_mul(1000)
        ));
    }
    // mpv 自身のログを常時保存して wedge 事象の直接証拠を残す（仕様決定 BE）
    if let Some(path) = log_file {
        args.push(format!("--log-file={}", path.display()));
    }
    // --script-opts はリスト型で、同じ指定を重ねると後が前を上書きする。
    // そのため全エントリを 1 つのカンマ区切り値にまとめて渡す。
    let mut script_opts = Vec::new();
    if let Some(path) = &opts.ytdlp_path {
        // 同梱 / システム混在環境でどちらを使うか確定させる（設計書 §4.1）
        if let Some(entry) = format_ytdl_path_script_opt(path) {
            script_opts.push(entry);
        } else {
            tracing::warn!("不正な yt-dlp パスを --script-opts から除外しました");
        }
    }
    if let Some(delta) = &opts.wheel_volume_delta {
        script_opts.push(format!("wheel-volume_delta={delta}"));
    }
    if !script_opts.is_empty() {
        args.push(format!("--script-opts={}", script_opts.join(",")));
    }
    // PO Token（FR-86、仕様決定 DK）。ストリーム解決は mpv の ytdl_hook が
    // 起動する yt-dlp が担うため、`ytdl-raw-options` 経由で yt-dlp 側へ
    // `--extractor-args "youtube:po_token=<値>"` を伝える
    // （mpv の key=value 形式で `extractor-args=<値>` とし、ytdl_hook が
    // `--extractor-args <値>` へ展開する）。
    // deno（Issue #513）は `js-runtimes="deno:<絶対パス>"` として同じリストへ並べる。
    // mpv では `--ytdl-raw-options=` を重ねると後勝ちで置き換わるため、必ず 1 引数にまとめる
    if let Some(raw) = ytdl_raw_options_value(opts) {
        args.push(format!("--ytdl-raw-options={raw}"));
    }
    if let Some(script) = &opts.wheel_script {
        args.push(format!("--script={}", script.display()));
    }
    // 起動ディスプレイ（FR-31、仕様決定 AZ）。geometry の位置は
    // 指定ディスプレイ上での相対座標として解釈される
    if let Some(screen) = opts.screen {
        args.push(format!("--screen={screen}"));
    }
    // 常時最前面ボーダーレス再生窓へ一本化（Issue #394）
    args.push("--ontop=yes".into());
    args.push("--border=no".into());
    args.push(format!("--geometry={}", opts.window_geometry));
    // HDR 関連（仕様決定 Y）。値は呼び出し側で受理集合に検証済み
    if let Some(tm) = &opts.tone_mapping {
        args.push(format!("--tone-mapping={tm}"));
    }
    if let Some(cp) = &opts.hdr_compute_peak {
        args.push(format!("--hdr-compute-peak={cp}"));
    }
    // デマクサキャッシュ上限と stats.lua 無効化（Issue #241・仕様決定 C）。
    // `mpv.extra_args` より前に配置して後勝ち上書きを維持する。
    if let Some(max_bytes) = &opts.demuxer_max_bytes {
        args.push(format!("--demuxer-max-bytes={max_bytes}"));
    }
    if let Some(max_back_bytes) = &opts.demuxer_max_back_bytes {
        args.push(format!("--demuxer-max-back-bytes={max_back_bytes}"));
    }
    args.push("--load-stats-overlay=no".into());
    // 再生開始時の字幕は既定オフとする（Issue #428）。
    // `mpv.extra_args` より前に配置して後勝ち上書きを維持する。
    args.push("--sid=no".into());
    // Windows SMTC 連携（Issue #514）。同梱 ytb-player 専用フラグのため外部 mpv へは絶対に渡さない。
    if opts.backend == PlayerBackend::YtbPlayer {
        let value = if opts.smtc_enabled { "yes" } else { "no" };
        args.push(format!("--smtc={value}"));
    }
    // 汎用追加引数は末尾に置き、必要なら固定引数を上書きできるようにする。
    // 無効な引数は mpv の起動失敗として MpvError::Spawn の通知経路に乗る（暫定）
    if let Some(extra) = &opts.extra_args {
        args.extend(split_extra_args(extra));
    }
    args
}

/// `--ytdl-raw-options` の値（カンマ区切りの key=value リスト）を組み立てる。
/// PO Token と deno のいずれも無ければ None（引数を付けない）。
/// `ytdl_hook-ytdl_path` 用の `--script-opts` エントリを整形する。
/// 空文字列・制御文字・二重引用符（`"`）を含むパスは拒否し、
/// カンマ・連続バックスラッシュ（UNC 等）・単一引用符・末尾バックスラッシュを含む場合のみ
/// 二重引用符で囲む（通常パスは無クォート維持）。
pub(super) fn format_ytdl_path_script_opt(path: &str) -> Option<String> {
    if path.is_empty() || path.chars().any(|c| c.is_control() || c == '"') {
        return None;
    }
    let needs_quote =
        path.contains(',') || path.contains(r"\\") || path.contains('\'') || path.ends_with('\\');
    if needs_quote {
        Some(format!("ytdl_hook-ytdl_path=\"{path}\""))
    } else {
        Some(format!("ytdl_hook-ytdl_path={path}"))
    }
}

/// 起動引数 `--script-opts=ytdl_hook-ytdl_path=...` の受理可否に合わせて、
/// ワーカープロセスへ実適用される `yt-dlp` 実行ファイル名を正規化する。
pub(super) fn effective_ytdlp_program(ytdlp_path: Option<&str>) -> String {
    ytdlp_path
        .filter(|path| format_ytdl_path_script_opt(path).is_some())
        .map(str::to_string)
        .unwrap_or_else(|| "yt-dlp".to_string())
}

fn ytdl_raw_options_value(opts: &SpawnOptions) -> Option<String> {
    let po_token = super::effective_po_token_for_video(&opts.video_id, opts.po_token.as_deref());
    combine_ytdl_raw_options(po_token.as_deref(), opts.js_runtime_deno.as_deref())
}

/// `po_token` と `js_runtime_deno` を結合して `--ytdl-raw-options` の単一値を構築する。
/// いずれも未設定または無効なら None（引数省略または `clr` 対象）を返す。
pub(super) fn combine_ytdl_raw_options(
    po_token: Option<&str>,
    js_runtime_deno: Option<&Path>,
) -> Option<String> {
    let mut items = Vec::new();
    if let Some(arg) = crate::yt::po_token_extractor_arg(po_token) {
        items.push(format!("extractor-args={arg}"));
    }
    if let Some(item) = crate::yt::js_runtime_raw_option(js_runtime_deno) {
        items.push(item);
    }
    (!items.is_empty()).then(|| items.join(","))
}

/// `wheel.lua` を埋め込み内容と同期する（既存一致時は書き込みスキップ）。
/// `player.backend = "mpv"` の再生開始時にのみ呼び出し、`ytb-player` 時は実行しない。
pub(crate) fn sync_wheel_lua(path: &Path) -> Option<PathBuf> {
    if let Ok(existing) = std::fs::read(path) {
        if existing == WHEEL_LUA.as_bytes() {
            return Some(path.to_path_buf());
        }
    }
    let write_res = path
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .and_then(|_| std::fs::write(path, WHEEL_LUA));
    match write_res {
        Ok(()) => Some(path.to_path_buf()),
        Err(e) => {
            tracing::warn!(error = %e, "wheel.lua の書き出しに失敗");
            None
        }
    }
}

/// ワーカーログの出力パス（`<log_dir>/<mpv|ytb-player>-<アプリpid>-<instance>-<世代>.log`、
/// 仕様決定 BE）。世代番号で再起動前の wedge 状態のログを温存する。
pub(super) fn log_file_path(
    opts: &SpawnOptions,
    instance_id: u32,
    generation: u32,
) -> Option<PathBuf> {
    opts.log_dir.as_ref().map(|dir| {
        dir.join(format!(
            "{}{}-{instance_id}-{generation}.log",
            opts.backend.log_prefix(),
            std::process::id()
        ))
    })
}

/// mpv ログファイルを事前に所有者限定権限（Unix: `0600`）で用意する（FR-95、仕様決定 EA）。
/// `--verbose` 付きの yt-dlp 出力には認証付きプロキシ URL や PO Token が含まれ得るため、
/// mpv が既定 umask で他ユーザーから読めるログファイルを作るのを防ぐ。
/// 失敗時は mpv 自体の起動を止めず警告ログのみ残す。
pub(super) fn prepare_mpv_log_file(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(
                path = %parent.display(),
                error = %e,
                "mpv ログディレクトリの作成に失敗"
            );
            return;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) => {
                if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "mpv ログファイルの権限設定に失敗"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "mpv ログファイルの事前作成に失敗"
                );
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// アプリ起動時に残しておく mpv ログの世代数（仕様決定 BE）。
/// 再生・再起動のたびに新ファイルができるため、起動ごとに古い分を掃除して
/// 無制限の蓄積を防ぐ。稼働中インスタンスのログを誤って消さないよう、
/// spawn/respawn 時ではなく「まだ自アプリの mpv が存在しない」起動時にのみ
/// 実行する。
pub(crate) const MPV_LOG_KEEP: usize = 10;

/// `log_dir` の `mpv-*.log` および `ytb-player-*.log` を更新時刻の新しい順に `keep` 件だけ残して掃除する。
/// 現在プロセスの PID プレフィックス（`mpv-{pid}-`・`ytb-player-{pid}-`）を持つログは
/// バックグラウンド掃除と再生開始が並行しても誤削除しないよう常に除外する。
/// 失敗しても起動は止めない（ベストエフォート）。署名入りストリーム URL
/// がデバッグ出力へ残り得るため、保持数で露出範囲も抑える。
pub(crate) fn prune_mpv_logs(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let pid = std::process::id();
    let current_mpv_prefix = format!("mpv-{pid}-");
    let current_ytb_prefix = format!("ytb-player-{pid}-");
    let mut logs: Vec<(PathBuf, std::time::SystemTime)> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                (n.starts_with("mpv-") || n.starts_with("ytb-player-"))
                    && n.ends_with(".log")
                    && !n.starts_with(&current_mpv_prefix)
                    && !n.starts_with(&current_ytb_prefix)
            })
        })
        .filter_map(|p| {
            std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .map(|t| (p, t))
        })
        .collect();
    if logs.len() <= keep {
        return;
    }
    logs.sort_by_key(|(_, t)| *t);
    for (p, _) in logs.iter().take(logs.len() - keep) {
        let _ = std::fs::remove_file(p);
    }
}

/// `mpv.extra_args`（仕様決定 Y の汎用追加引数）を引数列へ分割する。
/// 空白区切りに加えて `"..."` と `'...'` による空白保護だけを実装する
/// （Devin Review BUG: 空白を含む ICC プロファイルパス等を渡せない問題への対応）。
/// バックスラッシュはエスケープとして解釈しないため、Windows パスがそのまま書ける。
/// 引用符は引数の先頭または `=` の直後でのみ引用開始とみなし、値の途中の
/// アポストロフィ等はリテラルとして残す（`O'Brien` のようなパスを壊さないため）。
/// 未終端の引用符は残り全体を 1 引数として扱う（mpv 側で起動失敗になる入力を
/// ここで黙って潰さず、そのまま渡す方針）。
pub(crate) fn split_extra_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_arg = false;
    for c in input.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => {
                // 引用開始は「引数の先頭」か「`=` の直後」のみ。
                // 値の途中の引用符（O'Brien 等）はリテラルとして残す
                if (c == '"' || c == '\'') && (cur.is_empty() || cur.ends_with('=')) {
                    quote = Some(c);
                    has_arg = true;
                } else if c.is_whitespace() {
                    if has_arg {
                        out.push(std::mem::take(&mut cur));
                        has_arg = false;
                    }
                } else {
                    cur.push(c);
                    has_arg = true;
                }
            }
        }
    }
    if has_arg {
        out.push(cur);
    }
    out
}

/// スクリーンショットの保存ファイル名（FR-38、仕様決定 BN）。
/// `ytb-<videoId>-<yyyymmddHHMMSS>.png`。
/// Windows ファイル名禁止文字（`<>:"/\|?*`）および制御文字は `_` へ置換する。
pub(crate) fn screenshot_file_name(video_id: &str, timestamp: &str) -> String {
    let sanitized: String = video_id
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    format!("ytb-{sanitized}-{timestamp}.png")
}

/// `video-params` プロパティから表示アスペクト比を取る（FR-19）。
/// `aspect`（表示比率）を優先し、無効・未取得なら `dw`/`dh`、さらに
/// `w`/`h` から算出する。各候補は正の有限値だけ受理し、非正値・非有限・
/// 取得不能は次の候補へフォールバックする。
pub(crate) fn video_aspect_of(data: &serde_json::Value) -> Option<f64> {
    let dim_ratio = |w: Option<f64>, h: Option<f64>| match (w, h) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
        _ => None,
    };
    let f = |k: &str| data.get(k).and_then(|v| v.as_f64());
    let valid = |a: Option<f64>| a.filter(|v| v.is_finite() && *v > 0.0);
    valid(f("aspect"))
        .or_else(|| dim_ratio(f("dw"), f("dh")))
        .or_else(|| dim_ratio(f("w"), f("h")))
}

/// `track-list` プロパティ値から字幕（`type=sub`）トラックを抽出する
/// （FR-40、仕様決定 BP）。id が整数として取れないエントリは落とす。
/// mpv のエントリ形にない入力（配列以外・欠損フィールド）は空を返す。
pub(crate) fn sub_tracks_of(data: &serde_json::Value) -> Arc<[SubTrack]> {
    data.as_array()
        .map(|list| {
            list.iter()
                .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("sub"))
                .filter_map(|t| {
                    let id = t.get("id").and_then(|v| v.as_i64())?;
                    Some(SubTrack {
                        id,
                        title: t
                            .get("title")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        lang: t
                            .get("lang")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    })
                })
                .collect::<Vec<_>>()
                .into()
        })
        .unwrap_or_else(|| Arc::from([]))
}

/// `sid` プロパティ値を表示用の文字列へ正規化する（FR-40）。
/// false（無効）は "no"、文字列（"auto" 等）はそのまま、数値はトラック ID の
/// 文字列へ。取れない入力は空文字を返す（呼び出し側で無視する）。
pub(crate) fn sid_of(data: &serde_json::Value) -> String {
    match data {
        serde_json::Value::Bool(false) | serde_json::Value::Null => "no".to_string(),
        serde_json::Value::Bool(true) => "auto".to_string(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn sid_of_prop(data: &crate::mpv::IpcPropData) -> String {
    match data {
        crate::mpv::IpcPropData::Bool(false) | crate::mpv::IpcPropData::Null => "no".to_string(),
        crate::mpv::IpcPropData::Bool(true) => "auto".to_string(),
        crate::mpv::IpcPropData::Str(s) => s.clone(),
        crate::mpv::IpcPropData::F64(n) => {
            if n.is_finite()
                && n.fract() == 0.0
                && *n >= (i64::MIN as f64)
                && *n <= (i64::MAX as f64)
            {
                (*n as i64).to_string()
            } else {
                n.to_string()
            }
        }
        crate::mpv::IpcPropData::Json(v) => sid_of(v),
    }
}

/// `sub_track` アクションの `sid` 文字列を mpv へ渡す値へ変換する（FR-40）。
/// "no"/"auto" は文字列、数字はトラック ID の数値として送る。
/// 受理できない文字列は None（呼び出し側で送信を見送る）。
pub(super) fn parse_sid(sid: &str) -> Option<serde_json::Value> {
    match sid {
        "no" | "auto" => Some(json!(sid)),
        _ => sid.parse::<u64>().ok().map(|n| json!(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_path_uses_backend_prefix() {
        let dir = PathBuf::from("/tmp/logs");
        let mut opts = SpawnOptions {
            backend: PlayerBackend::Mpv,
            worker_program: PathBuf::from("mpv"),
            video_id: "vid".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: None,
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: crate::mpv::DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: Some(dir.clone()),
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        let mpv_log = log_file_path(&opts, 1, 1).unwrap();
        assert!(mpv_log
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("mpv-"));

        opts.backend = PlayerBackend::YtbPlayer;
        let ytb_log = log_file_path(&opts, 1, 1).unwrap();
        assert!(ytb_log
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("ytb-player-"));
    }

    #[test]
    fn prune_mpv_logs_prunes_both_mpv_and_ytb_player_logs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mpv-1-1-1.log"), b"a").unwrap();
        std::fs::write(dir.path().join("ytb-player-1-1-1.log"), b"b").unwrap();
        std::fs::write(dir.path().join("ytb-player-1-2-1.log"), b"c").unwrap();
        std::fs::write(dir.path().join("yt-browser.log"), b"app").unwrap();

        prune_mpv_logs(dir.path(), 1);

        let worker_logs: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("mpv-") || n.starts_with("ytb-player-"))
            .collect();
        assert_eq!(worker_logs.len(), 1);
        assert!(dir.path().join("yt-browser.log").exists());
    }

    #[test]
    fn prune_mpv_logs_excludes_current_pid_logs() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let cur_mpv = dir.path().join(format!("mpv-{pid}-1-1.log"));
        let cur_ytb = dir.path().join(format!("ytb-player-{pid}-1-1.log"));
        let old_mpv = dir.path().join("mpv-1-1-1.log");
        let old_ytb = dir.path().join("ytb-player-1-1-1.log");
        std::fs::write(&cur_mpv, b"cur-m").unwrap();
        std::fs::write(&cur_ytb, b"cur-y").unwrap();
        std::fs::write(&old_mpv, b"old-m").unwrap();
        std::fs::write(&old_ytb, b"old-y").unwrap();

        prune_mpv_logs(dir.path(), 0);

        assert!(cur_mpv.exists());
        assert!(cur_ytb.exists());
        assert!(!old_mpv.exists());
        assert!(!old_ytb.exists());
    }

    #[test]
    fn sync_wheel_lua_writes_and_skips_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("mpv").join("wheel.lua");
        let first = sync_wheel_lua(&target).unwrap();
        assert_eq!(first, target);
        assert_eq!(std::fs::read(&target).unwrap(), WHEEL_LUA.as_bytes());
        let second = sync_wheel_lua(&target).unwrap();
        assert_eq!(second, target);
    }

    #[test]
    fn ytb_player_omits_wheel_script_but_keeps_wheel_volume_delta() {
        let opts = SpawnOptions {
            backend: PlayerBackend::YtbPlayer,
            worker_program: PathBuf::from("ytb-player"),
            video_id: "vid".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: Some("yt-dlp".into()),
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: Some("5".into()),
            window_geometry: crate::mpv::DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        let args = mpv_args(&opts, Path::new("/tmp/test.sock"), None);
        assert!(
            !args.iter().any(|a| a.starts_with("--script=")),
            "ytb-player では --script を渡さないこと"
        );
        assert!(
            args.iter()
                .any(|a| a == "--script-opts=ytdl_hook-ytdl_path=yt-dlp,wheel-volume_delta=5"),
            "ytb-player でも --script-opts に wheel-volume_delta を渡すこと: {args:?}"
        );
    }

    /// DB-JR-05: PO Token と deno を 1 つの `--ytdl-raw-options` 引数へまとめ、
    /// deno 未指定時は従来どおり PO Token だけ（両方無ければ引数なし）とする（Issue #513）。
    #[test]
    fn mpv_args_merge_po_token_and_js_runtime_into_single_raw_options() {
        let mut opts = SpawnOptions {
            backend: PlayerBackend::Mpv,
            worker_program: PathBuf::from("mpv"),
            video_id: "vid".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: None,
            po_token: Some("web.gvs+TOKEN".into()),
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: crate::mpv::DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        let raw_args = |opts: &SpawnOptions| -> Vec<String> {
            mpv_args(opts, Path::new("/tmp/test.sock"), None)
                .into_iter()
                .filter(|a| a.starts_with("--ytdl-raw-options"))
                .collect()
        };
        assert_eq!(
            raw_args(&opts),
            vec!["--ytdl-raw-options=extractor-args=youtube:po_token=web.gvs+TOKEN".to_string()]
        );

        #[cfg(windows)]
        let deno = PathBuf::from(r"C:\Program Files\a,b\deno dir\deno.exe");
        #[cfg(not(windows))]
        let deno = PathBuf::from("/opt/a,b/deno dir/deno");
        opts.js_runtime_deno = Some(deno.clone());
        let merged = raw_args(&opts);
        assert_eq!(
            merged.len(),
            1,
            "--ytdl-raw-options は 1 引数にまとめること: {merged:?}"
        );
        assert_eq!(
            merged[0],
            format!(
                "--ytdl-raw-options=extractor-args=youtube:po_token=web.gvs+TOKEN,js-runtimes=\"deno:{}\"",
                deno.display()
            )
        );

        opts.po_token = None;
        assert_eq!(
            raw_args(&opts),
            vec![format!(
                "--ytdl-raw-options=js-runtimes=\"deno:{}\"",
                deno.display()
            )]
        );

        // 相対パスは伝達しない
        opts.js_runtime_deno = Some(PathBuf::from("deno"));
        assert!(raw_args(&opts).is_empty());
    }

    #[test]
    fn mpv_args_defaults_sid_to_no_before_extra_args() {
        let opts = SpawnOptions {
            backend: PlayerBackend::Mpv,
            worker_program: PathBuf::from("mpv"),
            video_id: "vid".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: None,
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: crate::mpv::DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: Some("--sid=auto".into()),
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        let args = mpv_args(&opts, Path::new("/tmp/test.sock"), None);
        let default_pos = args
            .iter()
            .position(|a| a == "--sid=no")
            .expect("--sid=no が既定引数に含まれること");
        let extra_pos = args
            .iter()
            .position(|a| a == "--sid=auto")
            .expect("extra_args の --sid=auto が含まれること");
        assert!(
            default_pos < extra_pos,
            "--sid=no は extra_args より手前に配置して後勝ち上書きを維持すること: {args:?}"
        );
    }

    #[test]
    fn mpv_args_passes_smtc_only_for_ytb_player() {
        let base = |backend: PlayerBackend, smtc_enabled: bool| SpawnOptions {
            backend,
            worker_program: PathBuf::from(if backend == PlayerBackend::YtbPlayer {
                "ytb-player"
            } else {
                "mpv"
            }),
            video_id: "vid".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: None,
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: crate::mpv::DEFAULT_PIP_GEOMETRY.to_string(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled,
        };

        let ytb_on = mpv_args(
            &base(PlayerBackend::YtbPlayer, true),
            Path::new("/tmp/test.sock"),
            None,
        );
        assert!(ytb_on.iter().any(|a| a == "--smtc=yes"));
        assert!(!ytb_on.iter().any(|a| a == "--smtc=no"));

        let ytb_off = mpv_args(
            &base(PlayerBackend::YtbPlayer, false),
            Path::new("/tmp/test.sock"),
            None,
        );
        assert!(ytb_off.iter().any(|a| a == "--smtc=no"));
        assert!(!ytb_off.iter().any(|a| a == "--smtc=yes"));

        for smtc in [true, false] {
            let mpv = mpv_args(
                &base(PlayerBackend::Mpv, smtc),
                Path::new("/tmp/test.sock"),
                None,
            );
            assert!(
                !mpv.iter().any(|a| a.starts_with("--smtc")),
                "外部 mpv へ --smtc を渡さないこと: {mpv:?}"
            );
        }
    }

    /// CR-05: `format_ytdl_path_script_opt` が通常パスを無クォートのまま保ち、
    /// カンマ・連続バックスラッシュ（UNC 等）・単一引用符・末尾バックスラッシュを
    /// 二重引用符で囲み、空・制御文字・`"` を拒否することを検証する。
    #[test]
    fn cr05_script_opts_quotes_comma_and_unc_and_rejects_dquote() {
        use super::{format_ytdl_path_script_opt, mpv_args};
        use crate::mpv::player::SpawnOptions;
        use crate::mpv::PlayerBackend;
        use std::path::Path;

        assert_eq!(
            format_ytdl_path_script_opt("yt-dlp").as_deref(),
            Some("ytdl_hook-ytdl_path=yt-dlp")
        );
        assert_eq!(
            format_ytdl_path_script_opt(r"C:\tools\yt-dlp.exe").as_deref(),
            Some(r"ytdl_hook-ytdl_path=C:\tools\yt-dlp.exe")
        );
        assert_eq!(
            format_ytdl_path_script_opt(r"C:\a,b\yt-dlp.exe").as_deref(),
            Some(r#"ytdl_hook-ytdl_path="C:\a,b\yt-dlp.exe""#)
        );
        assert_eq!(
            format_ytdl_path_script_opt(r"\\server\share\yt-dlp.exe").as_deref(),
            Some(r#"ytdl_hook-ytdl_path="\\server\share\yt-dlp.exe""#)
        );
        assert_eq!(
            format_ytdl_path_script_opt(r"C:\O'Brien\yt-dlp.exe").as_deref(),
            Some(r#"ytdl_hook-ytdl_path="C:\O'Brien\yt-dlp.exe""#)
        );
        assert_eq!(
            format_ytdl_path_script_opt(r"C:\tools\").as_deref(),
            Some(r#"ytdl_hook-ytdl_path="C:\tools\""#)
        );

        for invalid in [
            "",
            "C:\\bad\nytdlp.exe",
            "C:\\bad\0ytdlp.exe",
            r#"C:\a"b\yt.exe"#,
        ] {
            assert_eq!(
                format_ytdl_path_script_opt(invalid),
                None,
                "{invalid:?} は拒否されること"
            );
        }

        let make_opts = |ytdlp_path: &str| SpawnOptions {
            backend: PlayerBackend::YtbPlayer,
            worker_program: "ytb-player".into(),
            video_id: "dQw4w9WgXcQ".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: Some(ytdlp_path.to_string()),
            po_token: None,
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: Some("5".into()),
            window_geometry: "640x360+0+0".into(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };

        let comma_args = mpv_args(&make_opts(r"C:\a,b\yt-dlp.exe"), Path::new("/tmp/s"), None);
        assert!(comma_args.iter().any(|a| a
            == r#"--script-opts=ytdl_hook-ytdl_path="C:\a,b\yt-dlp.exe",wheel-volume_delta=5"#));

        let unc_args = mpv_args(
            &make_opts(r"\\server\share\yt-dlp.exe"),
            Path::new("/tmp/s"),
            None,
        );
        assert!(unc_args
            .iter()
            .any(|a| a == r#"--script-opts=ytdl_hook-ytdl_path="\\server\share\yt-dlp.exe",wheel-volume_delta=5"#));

        let bad_args = mpv_args(
            &make_opts(r#"C:\a"b\yt-dlp.exe"#),
            Path::new("/tmp/s"),
            None,
        );
        assert!(bad_args
            .iter()
            .any(|a| a == "--script-opts=wheel-volume_delta=5"));
    }

    #[test]
    fn ytdl_raw_options_omits_po_token_for_twitch() {
        let opts = SpawnOptions {
            backend: PlayerBackend::Mpv,
            worker_program: "mpv".into(),
            video_id: "tw:live:shroud".into(),
            start_sec: 0.0,
            ytdl_format: "best".into(),
            ytdlp_path: None,
            po_token: Some("web.gvs+SECRET".into()),
            js_runtime_deno: None,
            wheel_script: None,
            wheel_volume_delta: None,
            window_geometry: "640x360+0+0".into(),
            tone_mapping: None,
            hdr_compute_peak: None,
            extra_args: None,
            screen: None,
            network_timeout_ms: 0,
            hwdec: "auto-safe".into(),
            demuxer_max_bytes: None,
            demuxer_max_back_bytes: None,
            log_dir: None,
            initial_speed: 1.0,
            initial_volume: 100.0,
            smtc_enabled: true,
        };
        assert_eq!(ytdl_raw_options_value(&opts), None);
    }
}
