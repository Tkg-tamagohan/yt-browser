//! プレイヤーカードおよび再生画面 `/` の純粋判定・レイアウト計算ロジック。
//!
//! 兄弟 `logic/` サブモジュールおよび GPUI 型へ一切依存せず、
//! `ytb_core::model::PlayerState` のみを受け取って状態差分・診断展開・狭幅配置を判定する。

use std::sync::Arc;

use ytb_core::model::PlayerState;

/// `PlayerState` がビット単位で完全同値か判定する（`GPUI-OPT-14`）。
pub fn player_state_unchanged(prev: &PlayerState, next: &PlayerState) -> bool {
    prev.instance_id == next.instance_id
        && prev.video_id == next.video_id
        && prev.pause == next.pause
        && prev.position.to_bits() == next.position.to_bits()
        && prev.duration.to_bits() == next.duration.to_bits()
        && prev.fps.to_bits() == next.fps.to_bits()
        && prev.state == next.state
        && prev.volume.to_bits() == next.volume.to_bits()
        && prev.mute == next.mute
        && prev.speed.to_bits() == next.speed.to_bits()
        && prev.media_title == next.media_title
        && prev.format == next.format
        && prev.audio_device == next.audio_device
        && (Arc::ptr_eq(&prev.sub_tracks, &next.sub_tracks) || prev.sub_tracks == next.sub_tracks)
        && prev.sid == next.sid
        && prev.is_live == next.is_live
        && prev.backend == next.backend
}

/// プレイヤーカード本体の描画項目（動画 ID・再生状態・タイトル・音量・速度・画質/字幕/音声先・ライブ判定等）が
/// 変化したかを判定する（`GPUI-NEW-01`: 時刻表示は `SeekBar` 側が担うため再生位置の変化ではカード全体を再描画しない）。
pub fn player_card_display_changed(prev: &PlayerState, next: &PlayerState) -> bool {
    prev.video_id != next.video_id
        || prev.pause != next.pause
        || prev.duration.to_bits() != next.duration.to_bits()
        || prev.fps.to_bits() != next.fps.to_bits()
        || prev.state != next.state
        || prev.volume.to_bits() != next.volume.to_bits()
        || prev.mute != next.mute
        || prev.speed.to_bits() != next.speed.to_bits()
        || prev.media_title != next.media_title
        || prev.format != next.format
        || prev.audio_device != next.audio_device
        || (!Arc::ptr_eq(&prev.sub_tracks, &next.sub_tracks) && prev.sub_tracks != next.sub_tracks)
        || prev.sid != next.sid
        || prev.is_live != next.is_live
        || prev.backend != next.backend
}

/// プレイヤーカード周辺パネル（チャンネル・概要欄・関連動画・ライブチャット）のガード判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaPanelGuards {
    pub channel_lookup: bool,
    pub desc_resolve: bool,
    pub related_resolve: bool,
    pub live_chat: bool,
}

/// メディア ID から各パネル機能の起動可否ガードを純粋判定する。
pub fn resolve_media_panel_guards(video_id: &str) -> MediaPanelGuards {
    let media_id = ytb_core::model::MediaId::parse(video_id);
    let caps = media_id.as_ref().map(|m| m.capabilities());
    MediaPanelGuards {
        // Twitch は workflow::channel::playing_channel 側で外部 YouTube 解決を抑止し、
        // ローカル DB の既存 channel_title のみ返すため取得自体は起動する。
        channel_lookup: media_id.is_some(),
        desc_resolve: caps.is_some_and(|c| c.supports_video_desc_resolve),
        related_resolve: caps.is_some_and(|c| c.supports_innertube_related),
        live_chat: media_id.is_some_and(|m| m.supports_live_chat()),
    }
}

/// ライブチャット関連ボタン（埋め込み開閉・ポップアウト）を非活性化すべきか判定する。
/// 既に開いているパネル／ポップアップがある場合は閉じ操作・前面化を妨げないよう活性のまま保つ。
pub fn is_chat_button_disabled(video_id: &str, is_open: bool) -> bool {
    !ytb_core::model::supports_live_chat(video_id) && !is_open
}

/// Twitch ライブまたは配信中 Twitch VOD などブックマーク不可な再生状態かを返す。
pub fn is_bookmark_blocked_for_player(video_id: &str, is_live: bool) -> bool {
    ytb_core::model::MediaId::parse(video_id).is_some_and(|id| {
        id.is_live_id() || (id.service() == ytb_core::model::ServiceKind::Twitch && is_live)
    })
}

/// ブックマーク追加クリック時点で対象 `video_id` に一致するカードの最新再生位置を返す（`GPUI-NEW-01`）。
///
/// 描画時の再生位置キャプチャを撤去したため、終了済みカードや別動画へ切り替わったカードでの誤登録を防ぐ。
pub fn resolve_bookmark_position_for_card(
    state: Option<&PlayerState>,
    expected_video_id: &str,
) -> Option<f64> {
    state
        .filter(|st| {
            st.video_id == expected_video_id
                && !is_bookmark_blocked_for_player(&st.video_id, st.is_live)
        })
        .map(|st| st.position)
}

/// ライブ配信視聴中のみ「ライブへ戻る」ボタンを表示するか判定する。
pub fn should_show_jump_to_live_button(state: &PlayerState) -> bool {
    state.is_live
}

/// `yt-dlp` のパス解決と `--version` 応答取得の双方が成功しているか判定する。
pub fn is_ytdlp_ready(path: Option<&str>, version: Option<&str>) -> bool {
    path.is_some_and(|p| !p.trim().is_empty()) && version.is_some_and(|v| !v.trim().is_empty())
}

/// 再生入力カード下部診断行を詳細前面表示へ展開すべきか判定する。
///
/// DB スキーマ初期化済み・DB エラーなし・`yt-dlp` 確認/更新中でない・`yt-dlp` 実行確認済み
/// （パス解決かつバージョン応答取得済み）をすべて満たす正常時のみ `false`（コンパクト 1 行表示）を返す。
pub fn should_expand_play_diag(
    db_schema_version: Option<u32>,
    db_error: Option<&str>,
    ytdlp_checking: bool,
    ytdlp_updating: bool,
    ytdlp_ready: bool,
) -> bool {
    !(db_schema_version.is_some()
        && db_error.is_none()
        && !ytdlp_checking
        && !ytdlp_updating
        && ytdlp_ready)
}

/// 再生タブの実効幅計算で差し引くキューパネル幅（px）。
pub const PLAYER_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;

/// 再生カード内ドロップダウントリガーを狭幅上限へ切り替える実効幅閾値（px）。
pub const PLAYER_NARROW_CONTROLS_BREAKPOINT_PX: f32 = 420.0;

/// ビューポート幅とキューパネル開閉状態から再生タブの実効幅（px）を算出する。
pub fn player_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - PLAYER_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 再生タブ内の各カードヘッダ・診断フッタ・関連パネルを狭幅レイアウトで描画すべきか判定する。
///
/// 最小幅 `600px` かつ `QueuePanel` 展開時（実効幅 `260px`）の横溢れ・極小潰れを防ぐため、
/// 実効幅 `420px` 未満を狭幅と判定する。
pub fn player_is_narrow_layout(viewport_width: f32, queue_open: bool) -> bool {
    player_effective_width(viewport_width, queue_open) < PLAYER_NARROW_CONTROLS_BREAKPOINT_PX
}

/// 再生カードの画質／字幕および音声出力先ドロップダウントリガーの最大ラベル幅（px）を返す。
///
/// 最小幅 `600px` かつ `QueuePanel` 展開時（実効幅 `260px`）でも横溢れしないよう、
/// 実効幅 `420px` 未満では `(120.0, 140.0)` へ縮小する。
pub fn player_dropdown_max_widths(viewport_width: f32, queue_open: bool) -> (f32, f32) {
    if player_is_narrow_layout(viewport_width, queue_open) {
        (120.0, 140.0)
    } else {
        (160.0, 200.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytb_core::model::{PlayStatus, SubTrack};

    fn sample_player_state(is_live: bool, state: PlayStatus) -> PlayerState {
        PlayerState {
            instance_id: 1,
            video_id: "dQw4w9WgXcQ".to_string(),
            pause: false,
            position: 42.0,
            duration: 0.0,
            fps: 60.0,
            state,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: "Live Stream".to_string(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "no".to_string(),
            is_live,
            backend: ytb_core::model::PlayerBackend::YtbPlayer,
        }
    }

    #[test]
    fn jtl_ui_01_should_show_jump_to_live_button_only_when_live() {
        assert!(should_show_jump_to_live_button(&sample_player_state(
            true,
            PlayStatus::Playing
        )));
        assert!(should_show_jump_to_live_button(&sample_player_state(
            true,
            PlayStatus::Paused
        )));
        assert!(!should_show_jump_to_live_button(&sample_player_state(
            false,
            PlayStatus::Playing
        )));
        assert!(!should_show_jump_to_live_button(&sample_player_state(
            false,
            PlayStatus::Idle
        )));
    }

    /// PL-01: 正常時は診断行をコンパクト表示（`false`）にすること。
    #[test]
    fn pl_01_should_expand_play_diag_ready_is_compact() {
        assert!(!should_expand_play_diag(Some(10), None, false, false, true));
    }

    /// PL-02: DB エラー時および DB スキーマ未取得時は詳細展開（`true`）すること。
    #[test]
    fn pl_02_should_expand_play_diag_db_error_or_unready() {
        assert!(should_expand_play_diag(
            None,
            Some("sqlite open error"),
            false,
            false,
            true
        ));
        assert!(should_expand_play_diag(
            Some(10),
            Some("migration warning"),
            false,
            false,
            true
        ));
        assert!(should_expand_play_diag(None, None, false, false, true));
    }

    /// PL-03: `yt-dlp` 未検出時は詳細展開（`true`）すること。
    #[test]
    fn pl_03_should_expand_play_diag_ytdlp_missing() {
        assert!(should_expand_play_diag(Some(10), None, false, false, false));
    }

    /// PL-04: `yt-dlp` 確認中および更新中は詳細展開（`true`）すること。
    #[test]
    fn pl_04_should_expand_play_diag_ytdlp_busy() {
        assert!(should_expand_play_diag(Some(10), None, true, false, true));
        assert!(should_expand_play_diag(Some(10), None, false, true, true));
    }

    /// PL-06: `ytdlp.path` に不正パスや起動不能バイナリ（`path: Some`, `version: None`/空）がある場合は正常縮約せず展開すること。
    #[test]
    fn pl_06_invalid_ytdlp_path_without_version_is_not_ready_and_expands() {
        assert!(!is_ytdlp_ready(Some("/invalid/yt-dlp"), None));
        assert!(!is_ytdlp_ready(Some("/invalid/yt-dlp"), Some("")));
        assert!(!is_ytdlp_ready(Some("/invalid/yt-dlp"), Some("   ")));
        assert!(!is_ytdlp_ready(Some(""), Some("2025.01.01")));
        assert!(!is_ytdlp_ready(None, Some("2025.01.01")));
        assert!(should_expand_play_diag(
            Some(10),
            None,
            false,
            false,
            is_ytdlp_ready(Some("/invalid/yt-dlp"), None)
        ));

        let ready = is_ytdlp_ready(Some("/usr/bin/yt-dlp"), Some("2025.01.01"));
        assert!(ready);
        assert!(!should_expand_play_diag(
            Some(10),
            None,
            false,
            false,
            ready
        ));
    }

    /// PL-07: 最小幅 600px × キュー開閉で狭幅縦積み判定とプレイヤーカード内プルダウン最大幅が切り替わること。
    #[test]
    fn pl_07_player_dropdown_max_widths_handle_min_window_and_queue_panel() {
        assert_eq!(player_effective_width(600.0, false), 600.0);
        assert_eq!(player_effective_width(600.0, true), 260.0);
        assert_eq!(player_effective_width(200.0, true), 0.0);

        // 狭幅レイアウト判定（カードヘッダ 2 段化・診断フッタ折り返し・関連動画アクション配置）
        assert!(!player_is_narrow_layout(600.0, false));
        assert!(player_is_narrow_layout(600.0, true));
        assert!(player_is_narrow_layout(419.9, false));
        assert!(!player_is_narrow_layout(420.0, false));
        assert!(player_is_narrow_layout(759.9, true));
        assert!(!player_is_narrow_layout(760.0, true));

        // 最小幅 600px + キュー閉（実効 600px >= 420px）は通常上限
        assert_eq!(player_dropdown_max_widths(600.0, false), (160.0, 200.0));
        // 最小幅 600px + キュー開（実効 260px < 420px）は狭幅上限
        assert_eq!(player_dropdown_max_widths(600.0, true), (120.0, 140.0));
        // 境界 420px（キュー開時は 760px）
        assert_eq!(player_dropdown_max_widths(759.9, true), (120.0, 140.0));
        assert_eq!(player_dropdown_max_widths(760.0, true), (160.0, 200.0));
        assert_eq!(player_dropdown_max_widths(1280.0, true), (160.0, 200.0));
    }

    /// PL-08: 状態差分判定の境界値（非有限位置・`-0.0`/`+0.0`・別 `Arc` 同値/異値・全フィールド変化・負幅クランプ）を検証する。
    #[test]
    fn pl_08_player_state_and_layout_boundary_cases() {
        let mut base = sample_player_state(false, PlayStatus::Playing);
        base.position = 0.0;
        let track_a = SubTrack {
            id: 1,
            title: Some("日本語".to_string()),
            lang: Some("ja".to_string()),
        };
        let track_b = SubTrack {
            id: 2,
            title: Some("English".to_string()),
            lang: Some("en".to_string()),
        };
        base.sub_tracks = Arc::from([track_a.clone()]);

        // -0.0 vs +0.0 はビット不一致（状態変化あり）かつ位置無視によりカード表示変化なし
        let mut neg_zero = base.clone();
        neg_zero.position = -0.0;
        assert!(!player_state_unchanged(&base, &neg_zero));
        assert!(!player_card_display_changed(&base, &neg_zero));

        // 負の小数秒から 0.0 への遷移も位置変化のみのためカード表示変化なし
        let mut neg_frac = base.clone();
        neg_frac.position = -0.1;
        assert!(!player_state_unchanged(&neg_frac, &base));
        assert!(!player_card_display_changed(&neg_frac, &base));

        // 非有限値（NaN / +inf）も state_unchanged のみ検出し、カード表示変化には影響しない
        let mut nan_pos = base.clone();
        nan_pos.position = f64::NAN;
        let mut inf_pos = base.clone();
        inf_pos.position = f64::INFINITY;
        assert!(!player_state_unchanged(&base, &nan_pos));
        assert!(!player_card_display_changed(&base, &nan_pos));
        assert!(!player_state_unchanged(&nan_pos, &inf_pos));
        assert!(!player_card_display_changed(&nan_pos, &inf_pos));

        // 同一内容の別 Arc インスタンスは同値扱い、内容差異は変化あり
        let mut same_tracks_new_arc = base.clone();
        same_tracks_new_arc.sub_tracks = Arc::from([track_a]);
        assert!(player_state_unchanged(&base, &same_tracks_new_arc));
        assert!(!player_card_display_changed(&base, &same_tracks_new_arc));

        let mut diff_tracks = base.clone();
        diff_tracks.sub_tracks = Arc::from([track_b]);
        assert!(!player_state_unchanged(&base, &diff_tracks));
        assert!(player_card_display_changed(&base, &diff_tracks));

        // instance_id は state_unchanged のみ比較し card_display_changed には影響しない
        let mut diff_instance = base.clone();
        diff_instance.instance_id = 2;
        assert!(!player_state_unchanged(&base, &diff_instance));
        assert!(!player_card_display_changed(&base, &diff_instance));

        // 残り 13 表示フィールド（video_id / pause / duration / fps / state / volume / mute / speed / media_title / format / audio_device / sid / is_live）
        let mut video_id = base.clone();
        video_id.video_id = "aqz-KE-bpKQ".to_string();
        let mut pause = base.clone();
        pause.pause = !pause.pause;
        let mut duration = base.clone();
        duration.duration = 120.0;
        let mut fps = base.clone();
        fps.fps = 30.0;
        let mut status = base.clone();
        status.state = PlayStatus::Paused;
        let mut volume = base.clone();
        volume.volume += 5.0;
        let mut mute = base.clone();
        mute.mute = true;
        let mut speed = base.clone();
        speed.speed = 1.5;
        let mut media_title = base.clone();
        media_title.media_title = "別のタイトル".to_string();
        let mut fmt = base.clone();
        fmt.format = "bestvideo+bestaudio".to_string();
        let mut audio = base.clone();
        audio.audio_device = "wasapi/speakers".to_string();
        let mut sid = base.clone();
        sid.sid = "1".to_string();
        let mut is_live = base.clone();
        is_live.is_live = true;
        for changed in [
            &video_id,
            &pause,
            &duration,
            &fps,
            &status,
            &volume,
            &mute,
            &speed,
            &media_title,
            &fmt,
            &audio,
            &sid,
            &is_live,
        ] {
            assert!(!player_state_unchanged(&base, changed));
            assert!(player_card_display_changed(&base, changed));
        }

        // 負幅およびキューパネル幅ちょうどでの実効幅クランプ境界
        assert_eq!(player_effective_width(-10.0, false), 0.0);
        assert_eq!(
            player_effective_width(PLAYER_QUEUE_PANEL_WIDTH_PX, true),
            0.0
        );
        assert!(player_is_narrow_layout(-10.0, false));
        assert_eq!(player_dropdown_max_widths(-10.0, false), (120.0, 140.0));
        assert!(!is_ytdlp_ready(None, None));
        assert!(!is_ytdlp_ready(Some("   "), Some("2025.01.01")));
    }

    /// PL-DISP-01: 再生位置（小数秒・整数秒跨ぎ・非有限値）の変化でカード再描画せず、メタ変化のみ検出することを検証する。
    #[test]
    fn pl_disp_01_card_display_ignores_position_ticks_and_keeps_meta_changes() {
        let base = sample_player_state(false, PlayStatus::Playing);
        assert!(player_state_unchanged(&base, &base));
        assert!(!player_card_display_changed(&base, &base));

        // 同一整数秒内の小数秒更新（12.25 -> 12.75）は state 変化あり・カード表示変化なし
        let mut tick_subsec = base.clone();
        tick_subsec.position = base.position.floor() + 0.25;
        let mut tick_subsec2 = base.clone();
        tick_subsec2.position = base.position.floor() + 0.75;
        assert!(!player_state_unchanged(&tick_subsec, &tick_subsec2));
        assert!(!player_card_display_changed(&tick_subsec, &tick_subsec2));

        // 整数秒跨ぎ・大幅シーク（12.75 -> 13.0 -> 300.5）もカード表示変化なし
        let mut next_sec = tick_subsec2.clone();
        next_sec.position = base.position.floor() + 1.0;
        let mut jumped = next_sec.clone();
        jumped.position = 300.5;
        assert!(!player_state_unchanged(&tick_subsec2, &next_sec));
        assert!(!player_card_display_changed(&tick_subsec2, &next_sec));
        assert!(!player_state_unchanged(&next_sec, &jumped));
        assert!(!player_card_display_changed(&next_sec, &jumped));

        // paused / title / volume / speed / is_live 変化時は同一秒でもカード表示変化あり
        let mut paused = tick_subsec.clone();
        paused.pause = !paused.pause;
        assert!(player_card_display_changed(&tick_subsec, &paused));

        let mut titled = tick_subsec.clone();
        titled.media_title = "別のタイトル".to_string();
        assert!(player_card_display_changed(&tick_subsec, &titled));

        let mut vol = tick_subsec.clone();
        vol.volume += 5.0;
        assert!(player_card_display_changed(&tick_subsec, &vol));

        let mut spd = tick_subsec.clone();
        spd.speed = 1.5;
        assert!(player_card_display_changed(&tick_subsec, &spd));

        let mut live = tick_subsec.clone();
        live.is_live = true;
        assert!(player_card_display_changed(&tick_subsec, &live));
    }

    /// PL-BM-POS-01: ブックマーク追加位置が最新 `PlayerState` と `video_id` 一致検証から解決されることを検証する。
    #[test]
    fn pl_bm_pos_01_resolve_bookmark_position_for_card_checks_video_id() {
        let mut state = sample_player_state(false, PlayStatus::Playing);
        state.position = 123.75;
        let vid = state.video_id.clone();

        // 存在しないカード（終了済み）は None
        assert_eq!(resolve_bookmark_position_for_card(None, &vid), None);

        // 同一 video_id はクリック時点の最新再生位置を返す
        assert_eq!(
            resolve_bookmark_position_for_card(Some(&state), &vid),
            Some(123.75)
        );

        // 位置が 0.0 へシーク済みでも video_id 一致なら Some(0.0)
        state.position = 0.0;
        assert_eq!(
            resolve_bookmark_position_for_card(Some(&state), &vid),
            Some(0.0)
        );

        // 動画が切り替わった後（video_id 不一致）は誤登録防止のため None
        assert_eq!(
            resolve_bookmark_position_for_card(Some(&state), "aqz-KE-bpKQ"),
            None
        );
        assert_eq!(resolve_bookmark_position_for_card(Some(&state), ""), None);

        // Twitch ライブおよび配信中 VOD はブックマーク対象外、アーカイブ VOD は許可
        let mut tw_live = sample_player_state(true, PlayStatus::Playing);
        tw_live.video_id = "tw:live:shroud".to_string();
        tw_live.position = 50.0;
        assert_eq!(
            resolve_bookmark_position_for_card(Some(&tw_live), "tw:live:shroud"),
            None
        );

        let mut tw_vod_live = sample_player_state(true, PlayStatus::Playing);
        tw_vod_live.video_id = "tw:vod:123456789".to_string();
        tw_vod_live.position = 50.0;
        assert_eq!(
            resolve_bookmark_position_for_card(Some(&tw_vod_live), "tw:vod:123456789"),
            None
        );

        let mut tw_vod_arch = sample_player_state(false, PlayStatus::Playing);
        tw_vod_arch.video_id = "tw:vod:123456789".to_string();
        tw_vod_arch.position = 50.0;
        assert_eq!(
            resolve_bookmark_position_for_card(Some(&tw_vod_arch), "tw:vod:123456789"),
            Some(50.0)
        );
        assert!(is_bookmark_blocked_for_player("tw:live:shroud", false));
        assert!(is_bookmark_blocked_for_player("tw:vod:123456789", true));
        assert!(!is_bookmark_blocked_for_player("tw:vod:123456789", false));
        assert!(!is_bookmark_blocked_for_player("jNQXAC9IVRw", true));
    }

    /// PLAYER-GUARD-01: YouTube / Twitch ライブ・VOD・クリップ / 不正 ID に対するパネルガード判定とチャットボタン非活性制御。
    #[test]
    fn player_guard_01_media_panel_guards_and_chat_button_disabled() {
        assert_eq!(
            resolve_media_panel_guards("dQw4w9WgXcQ"),
            MediaPanelGuards {
                channel_lookup: true,
                desc_resolve: true,
                related_resolve: true,
                live_chat: true,
            }
        );
        assert_eq!(
            resolve_media_panel_guards("tw:live:shroud"),
            MediaPanelGuards {
                channel_lookup: true,
                desc_resolve: false,
                related_resolve: false,
                live_chat: true,
            }
        );
        assert_eq!(
            resolve_media_panel_guards("tw:vod:123456789"),
            MediaPanelGuards {
                channel_lookup: true,
                desc_resolve: false,
                related_resolve: false,
                live_chat: false,
            }
        );
        assert_eq!(
            resolve_media_panel_guards("tw:clip:FunSlug-1"),
            MediaPanelGuards {
                channel_lookup: true,
                desc_resolve: false,
                related_resolve: false,
                live_chat: false,
            }
        );
        assert_eq!(
            resolve_media_panel_guards("invalid"),
            MediaPanelGuards {
                channel_lookup: false,
                desc_resolve: false,
                related_resolve: false,
                live_chat: false,
            }
        );

        assert!(!is_chat_button_disabled("dQw4w9WgXcQ", false));
        assert!(!is_chat_button_disabled("tw:live:shroud", false));
        assert!(is_chat_button_disabled("tw:vod:123456789", false));
        assert!(is_chat_button_disabled("tw:clip:FunSlug-1", false));
        assert!(is_chat_button_disabled("", false));
        // 既に開いているパネル／ポップアップがある場合は閉じ操作・前面化のため非活性化しない
        assert!(!is_chat_button_disabled("tw:vod:123456789", true));
        assert!(!is_chat_button_disabled("tw:clip:FunSlug-1", true));
    }

    #[test]
    fn p1_gpui_01_backend_change_detected_by_state_helpers() {
        let mut a = sample_player_state(false, PlayStatus::Playing);
        a.backend = ytb_core::model::PlayerBackend::YtbPlayer;
        let mut b = a.clone();
        b.backend = ytb_core::model::PlayerBackend::Mpv;
        assert!(player_state_unchanged(&a, &a));
        assert!(!player_card_display_changed(&a, &a));
        assert!(!player_state_unchanged(&a, &b));
        assert!(player_card_display_changed(&a, &b));
    }
}
