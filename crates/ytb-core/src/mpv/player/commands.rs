//! 再生制御・プロパティ取得と状態反映（pause / seek / volume / speed / sid /
//! audio-device / ab-loop / screenshot / geometry・tile 等）。
//! 同梱 `ytb-player` 固有経路（`tile_window_id` 等）と共通 IPC 経路を分離する。
use super::{parse_frame_drop_count, FrameDropSnapshot, MpvPlayer, PWM_TRANSITION_WAIT};
use crate::model::{PlayStatus, PlayerAction};
use crate::mpv::player_args::{parse_sid, sid_of_prop, sub_tracks_of};
use crate::mpv::spawn::loadfile_replace;
use crate::mpv::{
    fit_tile_cell_geometry, foreground, is_valid_pip_geometry, mpv_version_tuple, IpcError,
    MpvError, PlayerBackend, MIN_TILE_MPV_VERSION,
};
use crate::util::lock;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::Ordering;

/// `ytb-player` 向け `set-smtc-meta` IPC コマンドの差分更新ペイロード（Issue #514）。
///
/// `None` のフィールドは送信対象から省略し、`Some(None)` は `null`（クリア）として送る。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmtcMetaUpdate {
    pub title: Option<Option<String>>,
    pub artist: Option<Option<String>>,
    pub can_next: Option<bool>,
    pub can_previous: Option<bool>,
    pub enabled: Option<bool>,
}

impl SmtcMetaUpdate {
    /// 全フィールドが未指定なら `true` を返す。
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.can_next.is_none()
            && self.can_previous.is_none()
            && self.enabled.is_none()
    }

    /// 既存スナップショットへ差分パッチを上書き反映する（`respawn` 再反映用）。
    pub(super) fn merge_from(&mut self, patch: &Self) {
        if let Some(ref title) = patch.title {
            self.title = Some(title.clone());
        }
        if let Some(ref artist) = patch.artist {
            self.artist = Some(artist.clone());
        }
        if let Some(can_next) = patch.can_next {
            self.can_next = Some(can_next);
        }
        if let Some(can_previous) = patch.can_previous {
            self.can_previous = Some(can_previous);
        }
        if let Some(enabled) = patch.enabled {
            self.enabled = Some(enabled);
        }
    }
}

/// PR 3A 契約の `["set-smtc-meta", {...}]` IPC コマンド配列を組み立てる。
/// 全フィールドが未指定のときは送信不要として `None` を返す。
pub(super) fn build_set_smtc_meta_command(
    update: &SmtcMetaUpdate,
) -> Option<Vec<serde_json::Value>> {
    if update.is_empty() {
        return None;
    }
    let mut payload = serde_json::Map::new();
    if let Some(ref title) = update.title {
        payload.insert(
            "title".to_string(),
            match title {
                Some(t) => json!(t),
                None => serde_json::Value::Null,
            },
        );
    }
    if let Some(ref artist) = update.artist {
        payload.insert(
            "artist".to_string(),
            match artist {
                Some(a) => json!(a),
                None => serde_json::Value::Null,
            },
        );
    }
    if let Some(can_next) = update.can_next {
        payload.insert("can_next".to_string(), json!(can_next));
    }
    if let Some(can_previous) = update.can_previous {
        payload.insert("can_previous".to_string(), json!(can_previous));
    }
    if let Some(enabled) = update.enabled {
        payload.insert("enabled".to_string(), json!(enabled));
    }
    Some(vec![
        json!("set-smtc-meta"),
        serde_json::Value::Object(payload),
    ])
}

/// `set-overlay-meta` で `ytb-player` へ渡す解決済み画質プリセット 1 件（Issue #741 Phase 3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayQualityOption {
    pub format: String,
    pub label: String,
    pub selected: bool,
}

/// `set-overlay-meta` で `ytb-player` へ渡す解決済み SponsorBlock 区間 1 件（Issue #747）。
#[derive(Debug, Clone)]
pub struct OverlaySponsorSegment {
    pub start: f64,
    pub end: f64,
    pub color_rgb: u32,
    pub label: String,
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

impl PartialEq for OverlaySponsorSegment {
    fn eq(&self, other: &Self) -> bool {
        canonical_f64_bits(self.start) == canonical_f64_bits(other.start)
            && canonical_f64_bits(self.end) == canonical_f64_bits(other.end)
            && self.color_rgb == other.color_rgb
            && self.label == other.label
    }
}

impl Eq for OverlaySponsorSegment {}

/// `ytb-player` 向け `set-overlay-meta` IPC コマンドの差分更新ペイロード（Issue #741 Phase 2 / 3 / #747）。
///
/// `None` のフィールドは送信対象から省略する。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayMetaUpdate {
    pub lang: Option<String>,
    pub quality_options: Option<Vec<OverlayQualityOption>>,
    pub loop_mode: Option<String>,
    pub can_bookmark: Option<bool>,
    pub sponsor_segments: Option<Vec<OverlaySponsorSegment>>,
    pub can_chat_popout: Option<bool>,
}

impl OverlayMetaUpdate {
    /// 全フィールドが未指定なら `true` を返す。
    pub fn is_empty(&self) -> bool {
        self.lang.is_none()
            && self.quality_options.is_none()
            && self.loop_mode.is_none()
            && self.can_bookmark.is_none()
            && self.sponsor_segments.is_none()
            && self.can_chat_popout.is_none()
    }

    /// 既存スナップショットへ差分パッチを上書き反映する（`respawn` 再反映・直列化マージ用）。
    pub fn merge_from(&mut self, patch: &Self) {
        if let Some(ref lang) = patch.lang {
            self.lang = Some(lang.clone());
        }
        if let Some(ref options) = patch.quality_options {
            self.quality_options = Some(options.clone());
        }
        if let Some(ref loop_mode) = patch.loop_mode {
            self.loop_mode = Some(loop_mode.clone());
        }
        if let Some(can_bookmark) = patch.can_bookmark {
            self.can_bookmark = Some(can_bookmark);
        }
        if let Some(ref sponsor_segments) = patch.sponsor_segments {
            self.sponsor_segments = Some(sponsor_segments.clone());
        }
        if let Some(can_chat_popout) = patch.can_chat_popout {
            self.can_chat_popout = Some(can_chat_popout);
        }
    }
}

/// `["set-overlay-meta", {...}]` IPC コマンド配列を組み立てる。
/// 全フィールドが未指定のときは送信不要として `None` を返す。
const MAX_OVERLAY_SPONSOR_SEGMENTS: usize = 256;
const MAX_OVERLAY_SPONSOR_LABEL_LEN: usize = 256;

fn sanitize_overlay_sponsor_label(raw_label: &str) -> Option<String> {
    let filtered: String = raw_label.chars().filter(|c| !c.is_control()).collect();
    let trimmed = filtered.trim();
    let mut bytes = 0usize;
    let mut label = String::new();
    for ch in trimmed.chars() {
        let len = ch.len_utf8();
        if bytes + len > MAX_OVERLAY_SPONSOR_LABEL_LEN {
            break;
        }
        label.push(ch);
        bytes += len;
    }
    let label = label.trim().to_string();
    (!label.is_empty()).then_some(label)
}

pub(super) fn build_set_overlay_meta_command(
    update: &OverlayMetaUpdate,
) -> Option<Vec<serde_json::Value>> {
    if update.is_empty() {
        return None;
    }
    let mut payload = serde_json::Map::new();
    if let Some(ref lang) = update.lang {
        payload.insert("lang".to_string(), json!(lang));
    }
    if let Some(ref options) = update.quality_options {
        let serialized = options
            .iter()
            .map(|opt| {
                json!({
                    "format": opt.format,
                    "label": opt.label,
                    "selected": opt.selected,
                })
            })
            .collect();
        payload.insert(
            "quality_options".to_string(),
            serde_json::Value::Array(serialized),
        );
    }
    if let Some(ref loop_mode) = update.loop_mode {
        payload.insert("loop_mode".to_string(), json!(loop_mode));
    }
    if let Some(can_bookmark) = update.can_bookmark {
        payload.insert("can_bookmark".to_string(), json!(can_bookmark));
    }
    if let Some(ref segments) = update.sponsor_segments {
        let serialized = segments
            .iter()
            .filter_map(|seg| {
                if !seg.start.is_finite()
                    || !seg.end.is_finite()
                    || seg.start < 0.0
                    || seg.end <= seg.start
                {
                    return None;
                }
                let label = sanitize_overlay_sponsor_label(&seg.label)?;
                let start = if seg.start == 0.0 { 0.0 } else { seg.start };
                Some(json!({
                    "start": start,
                    "end": seg.end,
                    "color_rgb": seg.color_rgb & 0x00FF_FFFF,
                    "label": label,
                }))
            })
            .take(MAX_OVERLAY_SPONSOR_SEGMENTS)
            .collect();
        payload.insert(
            "sponsor_segments".to_string(),
            serde_json::Value::Array(serialized),
        );
    }
    if let Some(can_chat_popout) = update.can_chat_popout {
        payload.insert("can_chat_popout".to_string(), json!(can_chat_popout));
    }
    Some(vec![
        json!("set-overlay-meta"),
        serde_json::Value::Object(payload),
    ])
}

impl MpvPlayer {
    /// `ytb-player` / 外部 `mpv` 双方で共通の `set_property` IPC を送信する。
    async fn set_property_ipc(
        &self,
        property: &'static str,
        value: serde_json::Value,
    ) -> Result<(), MpvError> {
        self.ipc
            .read()
            .await
            .command(vec![json!("set_property"), json!(property), value])
            .await?;
        Ok(())
    }

    /// `ytb-player` / 外部 `mpv` 双方で共通の `get_property` IPC を送信する。
    async fn get_property_ipc(
        &self,
        property: &'static str,
    ) -> Result<serde_json::Value, IpcError> {
        self.ipc
            .read()
            .await
            .command(vec![json!("get_property"), json!(property)])
            .await
    }

    /// `player_control` の操作を mpv コマンドへ変換して送る。
    pub(crate) async fn control(&self, action: &PlayerAction) -> Result<(), MpvError> {
        match action {
            PlayerAction::Pause { value } => {
                if *value {
                    self.prefetch.cancel_in_flight_on_pause();
                }
                self.set_property_ipc("pause", json!(value)).await?;
            }
            PlayerAction::Seek { seconds } => {
                self.ipc
                    .read()
                    .await
                    .command(vec![json!("seek"), json!(seconds), json!("absolute")])
                    .await?;
            }
            PlayerAction::Volume { value } => {
                let v = value.clamp(0.0, 130.0);
                self.set_property_ipc("volume", json!(v)).await?;
            }
            PlayerAction::Mute { value } => {
                self.set_property_ipc("mute", json!(value)).await?;
            }
            PlayerAction::Speed { value } => {
                let v = value.clamp(0.1, 16.0);
                self.set_property_ipc("speed", json!(v)).await?;
            }
            PlayerAction::Quality { format } => {
                // プレイヤーカード上の明示画質変更: `explicit_format` を設定して現在位置でリロードする
                self.reload_with_quality(format, true).await?;
            }
            PlayerAction::FrameStep => {
                // コマ送りは wheel.lua の無音化ラッパへ委譲する（FR-22、仕様決定 AO）。
                // スクリプト未搭載時は素の frame-step へ縮退する（縮退経路でも
                // UI のコマ送り自体は動くべきで、無音化だけが欠ける状態に留める）
                let cmd = if self.has_wheel_script {
                    vec![json!("script-message"), json!("yb_frame_step")]
                } else {
                    vec![json!("frame-step")]
                };
                self.ipc.read().await.command(cmd).await?;
            }
            PlayerAction::FrameBackStep => {
                let cmd = if self.has_wheel_script {
                    vec![json!("script-message"), json!("yb_frame_back_step")]
                } else {
                    vec![json!("frame-back-step")]
                };
                self.ipc.read().await.command(cmd).await?;
            }
            PlayerAction::Tile { geometry } => {
                self.set_tile_geometry(geometry).await?;
            }
            PlayerAction::AudioDevice { device } => {
                // 実行時変更可（mpv 0.41 で実機確認）。未知のデバイス名も
                // プロパティ自体は受理され、AO の初期化時に mpv 側が
                // フォールバックする。状態への反映は監視プロパティ経由
                self.set_property_ipc("audio-device", json!(device)).await?;
            }
            PlayerAction::AbLoopSetA => {
                self.set_ab_point("ab-loop-a").await?;
            }
            PlayerAction::AbLoopSetB => {
                self.set_ab_point("ab-loop-b").await?;
            }
            PlayerAction::AbLoopClear => {
                self.clear_ab_points().await?;
            }
            PlayerAction::SubTrack { sid } => {
                // 字幕選択（FR-40、仕様決定 BP）。mpv の sid プロパティへ
                // "no"/"auto"/トラック ID を渡す。セッション内のみ有効。
                // 状態への反映は監視プロパティ経由で行う
                if let Some(v) = parse_sid(sid) {
                    self.set_property_ipc("sid", v).await?;
                }
            }
            PlayerAction::FocusWindow => {
                self.focus_window().await?;
            }
            PlayerAction::JumpToLive => {
                let backend = lock(&self.spawn_opts).backend;
                match backend {
                    PlayerBackend::YtbPlayer => {
                        self.ipc
                            .read()
                            .await
                            .command(vec![json!("jump-to-live")])
                            .await?;
                    }
                    PlayerBackend::Mpv => {
                        self.ipc
                            .read()
                            .await
                            .command(vec![json!("seek"), json!(100), json!("absolute-percent")])
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// `/settings` の全体画質保存を個別画質未指定インスタンスへ適用する（仕様決定 X）。
    /// `explicit_format` をラッチせず（`None` のまま維持）全体画質でリロードする。
    pub(crate) async fn apply_global_quality(&self, global_format: &str) -> Result<(), MpvError> {
        let effective = self
            .prefetch
            .resolve_global_quality_for_instance(global_format);
        self.reload_with_quality(&effective, false).await
    }

    async fn reload_with_quality(
        &self,
        format: &str,
        mark_explicit_override: bool,
    ) -> Result<(), MpvError> {
        // 画質式を差し替え、現在位置を保持してリロードする（設計書 §4.3）
        let _switch = self.video_switch_op.lock().await;
        self.current_file_loaded.store(false, Ordering::Release);
        if mark_explicit_override {
            *lock(&self.explicit_format) = Some(format.to_string());
        }
        self.reevaluate_prefetch();
        self.set_property_ipc("ytdl-format", json!(format)).await?;
        *lock(&self.applied_ytdl_format) = format.to_string();
        let pos = self.snapshot().position;
        let url = crate::mpv::watch_url_for_playback(&self.video_id());
        // 未アンロード時だけ replace 予約を張り、既に end-file(error) 済みの場合は
        // ended_reason のみ解除して新ロードの失敗が飲み込まれるのを防ぐ（FR-95）
        let armed_replace = self.terminal.prepare_replace();
        let options = json!({ "start": format!("{}", pos) });
        self.clear_load_requested_at();
        let quality_key = (self.backend == crate::mpv::PlayerBackend::YtbPlayer).then(|| {
            // `reload_with_quality` は `ytdl-format` のみを更新し `ytdl-raw-options` や
            // 起動時 `ytdlp_path` は変更しないため、還流キーはワーカー実適用状態から組み立てる。
            let mut key = self.applied_prefetch_key(self.video_id());
            key.ytdl_format = format.trim().to_string();
            key
        });
        self.arm_load_with_prefetch_key(&url, options.clone(), quality_key);
        if let Err(e) = loadfile_replace(&*self.ipc.read().await, &url, options).await {
            self.clear_pending_loadfile_key();
            self.terminal.cancel_prepared_replace(armed_replace);
            self.end_loading();
            return Err(MpvError::Ipc(e));
        }
        // 適用済みの画質式を反映し、EOF 後の Ended 状態から再読み込みする場合のみ Idle へ戻す
        // （一時停止中の画質変更で Paused が Idle に上書きされて残るのを防ぐ）
        self.mutate_state(|st| {
            let mut changed = false;
            if st.format != format {
                st.format = format.to_string();
                changed = true;
            }
            if st.state == PlayStatus::Ended {
                st.state = PlayStatus::Idle;
                changed = true;
            }
            ((), changed)
        });
        Ok(())
    }

    /// A-B リピートの地点を現在位置へ設定する（FR-37、仕様決定 BM）。
    /// 現在位置は `get_property time-pos` で都度読み、状態スナップショット
    /// （300ms 間隔のサンプリング）の遅れを入れない。未取得（未ロード等）
    /// のときはスナップショットの位置へ退く。
    async fn set_ab_point(&self, prop: &'static str) -> Result<(), MpvError> {
        let pos = self
            .get_property_ipc("time-pos")
            .await?
            .as_f64()
            .unwrap_or_else(|| self.snapshot().position);
        self.set_property_ipc(prop, json!(pos)).await
    }

    /// A-B リピートを解除する。`ab-loop-a` / `ab-loop-b` は loadfile しても
    /// mpv が自動解除しないため、ボタンの解除と読み替え時の引き継ぎ防止の
    /// 両方で両方へ `"no"` を送る（FR-37、仕様決定 BM）。
    async fn clear_ab_points(&self) -> Result<(), MpvError> {
        let ipc = self.ipc.read().await;
        for prop in ["ab-loop-a", "ab-loop-b"] {
            ipc.command(vec![json!("set_property"), json!(prop), json!("no")])
                .await?;
        }
        Ok(())
    }

    /// 現在フレームを字幕込み PNG で `path` へ保存する（FR-38、仕様決定 BN）。
    /// 保存先はフルパス指定で、mpv 側のファイル名生成には委ねない。
    pub(crate) async fn screenshot(&self, path: &Path) -> Result<(), MpvError> {
        self.ipc
            .read()
            .await
            .command(vec![
                json!("screenshot-to-file"),
                json!(path.to_string_lossy().to_string()),
                json!("subtitles"),
            ])
            .await?;
        Ok(())
    }

    /// `get_property` を短い読取ロックで発行する。mpv/ワーカー側のプロパティ未提供（`IpcError::Mpv`）
    /// のみ `Ok(None)` へフォールバックし、切断・タイムアウト・I/O エラーはそのまま伝播する。
    async fn get_optional_property(
        &self,
        property: &'static str,
    ) -> Result<Option<serde_json::Value>, MpvError> {
        match self.get_property_ipc(property).await {
            Ok(v) => Ok(Some(v)),
            Err(IpcError::Mpv(_)) => Ok(None),
            Err(e) => Err(MpvError::Ipc(e)),
        }
    }

    /// `isolated_perf` 用に `frame-drop-count`・`fps`・`time-pos` を IPC から取得する。
    pub(crate) async fn query_frame_drop_snapshot(&self) -> Result<FrameDropSnapshot, MpvError> {
        let frame_drop_count = self
            .get_optional_property("frame-drop-count")
            .await?
            .as_ref()
            .and_then(parse_frame_drop_count);
        let snap = self.snapshot();
        let time_pos = self
            .get_optional_property("time-pos")
            .await?
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(snap.position);
        let video_params = self.get_optional_property("video-params").await?;
        let video_resolution = video_params.as_ref().and_then(|v| {
            let w = v.get("w").and_then(|x| {
                x.as_u64().or_else(|| {
                    x.as_f64()
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .map(|f| f.round() as u64)
                })
            })?;
            let h = v.get("h").and_then(|x| {
                x.as_u64().or_else(|| {
                    x.as_f64()
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .map(|f| f.round() as u64)
                })
            })?;
            (w > 0 && h > 0).then(|| format!("{w}x{h}"))
        });
        let mut fps = snap.fps;
        if !(fps.is_finite() && fps > 0.0) {
            fps = video_params
                .as_ref()
                .and_then(|v| v.get("fps").and_then(|f| f.as_f64()))
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0);
        }
        if !(fps.is_finite() && fps > 0.0) {
            fps = self
                .get_optional_property("container-fps")
                .await?
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0);
        }
        // 外部 mpv は短縮識別子を `video-format`（`video-codec` は長文説明）で返すため、
        // `video-format` を優先し、未提供時（`ytb-player` 等）は `video-codec` へフォールバックする。
        let parse_non_empty_str = |v: serde_json::Value| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        let codec = match self
            .get_optional_property("video-format")
            .await?
            .and_then(parse_non_empty_str)
        {
            Some(c) => Some(c),
            None => self
                .get_optional_property("video-codec")
                .await?
                .and_then(parse_non_empty_str),
        };
        Ok(FrameDropSnapshot {
            frame_drop_count,
            fps,
            time_pos,
            video_resolution,
            codec,
        })
    }

    /// mpv 窓の前面化（FR-42、仕様決定 BR）。
    /// `window-id`（x11: 0.36+ の XID、win32: 0.37+ の HWND）を先に読み、
    /// Windows では取れなければプロセス ID の可視トップレベル窓列挙へ退く。
    /// 起動直後・アイドル中など窓未作成のとき、x11 では window-id が唯一の
    /// 特定経路のため `WindowNotReady`、Windows では列挙も見つからなければ
    /// 同じく `WindowNotReady` を返す。Wayland・その他の環境は恒久制限
    /// （仕様決定 BU）として `UnsupportedWindowing` で拒否する。
    async fn focus_window(&self) -> Result<(), MpvError> {
        let ws = crate::mpv::windowing_system();
        if ws != "windows" && ws != "x11" {
            return Err(MpvError::UnsupportedWindowing(ws.to_string()));
        }
        // window-id は窓ができるまでプロパティ自体が取れない。IPC エラー
        // （切断中等）もここでは未取得として扱い、OS 側の経路へ委ねる
        let window_id = self
            .get_property_ipc("window-id")
            .await
            .ok()
            .and_then(|v| v.as_i64());
        let pid = self.child.lock().await.id();
        foreground::focus_mpv_window(ws, window_id, pid, self.instance_id)
    }

    /// 一括整列時の現在モニター特定向けに `window-id`（Windows では HWND）を返す。
    /// 外部 `mpv` は対象外のため `None` を返し、呼び出し側のフォールバック配置へ委ねる。
    pub(crate) async fn tile_window_id(&self) -> Option<u64> {
        match self.backend {
            PlayerBackend::YtbPlayer => self
                .get_property_ipc("window-id")
                .await
                .ok()
                .and_then(|v| v.as_i64())
                .and_then(foreground::native_window_id),
            PlayerBackend::Mpv => None,
        }
    }

    /// 最新の SMTC 有効フラグを `spawn_opts` と再反映スナップショットへ記録する。
    /// 外部 `mpv` では何もせず `false` を返す。
    pub(crate) fn record_smtc_enabled(&self, enabled: bool) -> bool {
        if self.backend != PlayerBackend::YtbPlayer {
            return false;
        }
        lock(&self.spawn_opts).smtc_enabled = enabled;
        lock(&self.last_smtc_meta).enabled = Some(enabled);
        true
    }

    /// 同梱 `ytb-player` へ `set-smtc-meta` IPC を送信する（外部 `mpv` 時は no-op）。
    /// `respawn` 時に最新状態を再反映できるよう、IPC 送信前に内部スナップショットと
    /// `spawn_opts.smtc_enabled` を更新する。
    pub(crate) async fn set_smtc_meta(&self, update: &SmtcMetaUpdate) -> Result<(), MpvError> {
        if self.backend != PlayerBackend::YtbPlayer {
            return Ok(());
        }
        lock(&self.last_smtc_meta).merge_from(update);
        if let Some(enabled) = update.enabled {
            lock(&self.spawn_opts).smtc_enabled = enabled;
        }
        let Some(cmd) = build_set_smtc_meta_command(update) else {
            return Ok(());
        };
        self.ipc.read().await.command(cmd).await?;
        Ok(())
    }

    /// 同梱 `ytb-player` へ `set-overlay-meta` IPC を送信する（外部 `mpv` 時は no-op）。
    /// `respawn` 時に最新状態を再反映できるよう、IPC 送信前に内部スナップショットを更新する。
    pub(crate) async fn set_overlay_meta(
        &self,
        update: &OverlayMetaUpdate,
    ) -> Result<(), MpvError> {
        if self.backend != PlayerBackend::YtbPlayer {
            return Ok(());
        }
        lock(&self.last_overlay_meta).merge_from(update);
        let Some(cmd) = build_set_overlay_meta_command(update) else {
            return Ok(());
        };
        self.ipc.read().await.command(cmd).await?;
        Ok(())
    }

    /// 再生窓の一括整列。格子セル geometry（`WxH+x+y`）を上限枠として動画 DAR へ
    /// 内接・中央配置した寸法と座標を適用する。フルスクリーン・最大化中であれば
    /// 先に解除（`mark_explicit_exit()` 含む）してから適用する。
    async fn set_tile_geometry(&self, geometry: &str) -> Result<(), MpvError> {
        let _op = self.tile_op.lock().await;
        if !is_valid_pip_geometry(geometry) {
            return Err(MpvError::InvalidGeometry(geometry.to_string()));
        }
        // バージョン文字列を解釈できない構成（mpv-git 等）は判定を保留して適用を続ける。
        let version = self
            .get_property_ipc("mpv-version")
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        if let Some(v) = version.as_deref() {
            if let Some((major, minor)) = mpv_version_tuple(v) {
                if (major, minor) < MIN_TILE_MPV_VERSION {
                    return Err(MpvError::MpvTooOld(v.to_string()));
                }
            }
        }
        let fullscreen = self
            .get_property_ipc("fullscreen")
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| lock(&self.fs_track).active);
        let maximized = self
            .get_property_ipc("window-maximized")
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if fullscreen {
            self.set_property_ipc("fullscreen", json!(false)).await?;
            lock(&self.fs_track).mark_explicit_exit();
        }
        if maximized {
            self.set_property_ipc("window-maximized", json!(false))
                .await?;
        }
        if fullscreen || maximized {
            tokio::time::sleep(PWM_TRANSITION_WAIT).await;
        }
        let target = fit_tile_cell_geometry(geometry, *lock(&self.video_aspect));
        self.set_property_ipc("geometry", json!(target)).await
    }

    pub(super) fn apply_property(&self, name: &str, data: impl Into<crate::mpv::IpcPropData>) {
        let data = data.into();
        match name {
            "time-pos" => {
                let next = data.as_f64().unwrap_or(0.0);
                self.mutate_state(|st| {
                    let changed = st.position.to_bits() != next.to_bits();
                    st.position = next;
                    ((), changed)
                });
            }
            "duration" => {
                let next = data.as_f64().unwrap_or(0.0);
                self.mutate_state(|st| {
                    let changed = st.duration.to_bits() != next.to_bits();
                    st.duration = next;
                    ((), changed)
                });
            }
            "is-live" => {
                let next = data.as_bool().unwrap_or(false);
                self.mutate_state(|st| {
                    let changed = st.is_live != next;
                    st.is_live = next;
                    ((), changed)
                });
            }
            "media-title" => {
                let next = data.as_str().unwrap_or_default();
                self.mutate_state(|st| {
                    if st.media_title != next {
                        st.media_title.clear();
                        st.media_title.push_str(next);
                        ((), true)
                    } else {
                        ((), false)
                    }
                });
            }
            "volume" => {
                self.mutate_state(|st| {
                    let next = data.as_f64().unwrap_or(st.volume);
                    let changed = st.volume.to_bits() != next.to_bits();
                    st.volume = next;
                    ((), changed)
                });
            }
            "mute" => {
                let next = data.as_bool().unwrap_or(false);
                self.mutate_state(|st| {
                    let changed = st.mute != next;
                    st.mute = next;
                    ((), changed)
                });
            }
            "speed" => {
                self.mutate_state(|st| {
                    let next = data.as_f64().unwrap_or(st.speed);
                    let changed = st.speed.to_bits() != next.to_bits();
                    st.speed = next;
                    ((), changed)
                });
            }
            // 出力先の現在値（FR-32）。文字列プロパティ
            "audio-device" => {
                let next = data.as_str().unwrap_or_default();
                self.mutate_state(|st| {
                    if st.audio_device != next {
                        st.audio_device.clear();
                        st.audio_device.push_str(next);
                        ((), true)
                    } else {
                        ((), false)
                    }
                });
            }
            // 字幕選択（FR-40）。track-list から sub トラックを抽出し、
            // sid の現在値を "no"/"auto"/ID 文字列で保持する
            "track-list" => {
                let next = data
                    .as_json()
                    .map(sub_tracks_of)
                    .unwrap_or_else(|| std::sync::Arc::from([]));
                self.mutate_state(|st| {
                    if st.sub_tracks != next {
                        st.sub_tracks = next;
                        ((), true)
                    } else {
                        ((), false)
                    }
                });
            }
            "sid" => {
                let s = sid_of_prop(&data);
                if !s.is_empty() {
                    self.mutate_state(|st| {
                        if st.sid != s {
                            st.sid = s;
                            ((), true)
                        } else {
                            ((), false)
                        }
                    });
                }
            }
            "paused-for-cache" => {
                let buffering = data.as_bool().unwrap_or(false);
                self.mutate_state(|st| {
                    let prev = st.state;
                    if buffering {
                        st.state = PlayStatus::Buffering;
                    } else if st.state == PlayStatus::Buffering {
                        st.state = if st.pause {
                            PlayStatus::Paused
                        } else {
                            PlayStatus::Playing
                        };
                    }
                    ((), st.state != prev)
                });
            }
            "video-params" => {
                self.mutate_state(|st| {
                    let next = data
                        .as_json()
                        .and_then(|v| v.get("fps"))
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(st.fps);
                    let changed = st.fps.to_bits() != next.to_bits();
                    st.fps = next;
                    ((), changed)
                });
            }
            "eof-reached" => {
                let eof = data.as_bool().unwrap_or(false);
                let prev_eof = self.eof_reached.swap(eof, Ordering::AcqRel);
                self.mutate_state(|st| {
                    let prev = st.state;
                    if eof {
                        st.state = PlayStatus::Ended;
                    } else if st.state == PlayStatus::Ended {
                        st.state = if st.pause {
                            PlayStatus::Paused
                        } else if st.duration > 0.0
                            || st.is_live
                            || self.current_file_loaded.load(Ordering::Acquire)
                        {
                            PlayStatus::Playing
                        } else {
                            PlayStatus::Idle
                        };
                    }
                    ((), st.state != prev)
                });
                if eof {
                    // 連続再生キューに次項目が武装済みなら直後の `continue_video` が
                    // `InFlight` 先読みへ合流できるよう温存する（非継続時は `rearm_after_eof` で解放）。
                    if lock(&self.armed).peek_next().is_none() {
                        self.prefetch.cancel_in_flight_on_pause();
                    }
                } else if prev_eof {
                    self.reevaluate_prefetch();
                }
            }
            "pause" => {
                let now_paused = data.as_bool().unwrap_or(false);
                let prev_pause = self.mutate_state(|st| {
                    let prev_pause = st.pause;
                    let prev_state = st.state;
                    st.pause = now_paused;
                    // Ended / Buffering は上書きしない
                    if st.state != PlayStatus::Ended && st.state != PlayStatus::Buffering {
                        st.state = if st.pause {
                            PlayStatus::Paused
                        } else if st.duration > 0.0
                            || st.is_live
                            || self.current_file_loaded.load(Ordering::Acquire)
                        {
                            PlayStatus::Playing
                        } else {
                            PlayStatus::Idle
                        };
                    }
                    (prev_pause, st.pause != prev_pause || st.state != prev_state)
                });
                if now_paused {
                    // `--keep-open=yes` の EOF 直後に付随する `pause=true` では、次項目武装中なら
                    // 直後の `continue_video` 合流のため `InFlight` を温存する。
                    // 通常の一時停止や次項目なし EOF では即座に `InFlight` をキャンセルし M5 を維持する。
                    let continuing_at_eof = self.eof_reached.load(Ordering::Acquire)
                        && lock(&self.armed).peek_next().is_some();
                    if !continuing_at_eof {
                        self.prefetch.cancel_in_flight_on_pause();
                    }
                } else if prev_pause {
                    self.reevaluate_prefetch();
                }
            }
            _ => {}
        }
    }
}
