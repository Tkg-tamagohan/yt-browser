//! ライブチャットの共通ワークフロー（FR-6・FR-24・FR-27）。
//!
//! 埋め込みパネルのポーラー開始・停止およびポップアップ窓からパネル復帰時の
//! 事前検証＋利用者登録を UI 非依存で提供する。

use std::sync::Arc;

use crate::chat::{panel_consumer, ChatPoller};
use crate::mpv::PlayerManager;

use super::{parse_video_id, WorkflowError};

/// `chat_start` の共通ワークフロー。
/// 動画 ID（または URL）を正規化し、埋め込みパネルの利用者（`panel:<id>`）を登録して
/// 共有ポーラーを開始する。戻り値は正規化済みのメディア ID（YouTube 11 文字動画 ID または `tw:live:<login>`）。
pub fn chat_start(
    video_id: &str,
    instance_id: Option<u32>,
    poller: &Arc<ChatPoller>,
) -> Result<String, WorkflowError> {
    let id = parse_video_id(video_id)?;
    if !crate::model::supports_live_chat(&id) {
        return Err(WorkflowError::invalid_input(
            "このメディアのライブチャットは未対応です",
        ));
    }
    poller.acquire(&id, &panel_consumer(instance_id), instance_id);
    Ok(id)
}

/// `chat_stop` の共通ワークフロー。
/// 動画 ID（または URL）を正規化し、埋め込みパネルの利用者登録（`panel:<id>`）を解除する。
/// 同一動画に他パネルやポップアップ窓が残っていれば共有ポーラーは維持される。
pub fn chat_stop(
    video_id: &str,
    instance_id: Option<u32>,
    poller: &ChatPoller,
) -> Result<(), WorkflowError> {
    let id = parse_video_id(video_id)?;
    poller.release(&id, &panel_consumer(instance_id));
    Ok(())
}

/// `chat_popup_return` の事前検証とパネル利用者登録を行う共通ワークフロー。
///
/// 1. `video_id` を正規化する。
/// 2. `players.position_of_instance(instance_id, &id)` で起票元インスタンスが同一動画を
///    再生中であることを確認する（終了済み・別動画切替済みならエラー）。
/// 3. ポップアップ窓を閉じる前に `panel:<instance_id>` を先に `acquire` し、
///    切替中に共有ポーラーが途切れないようにする。
pub fn chat_popup_return_prepare(
    video_id: &str,
    instance_id: u32,
    poller: &Arc<ChatPoller>,
    players: &PlayerManager,
) -> Result<String, WorkflowError> {
    chat_popup_return_prepare_with(video_id, instance_id, poller, |inst, id| {
        players.position_of_instance(inst, id).is_some()
    })
}

fn chat_popup_return_prepare_with<F>(
    video_id: &str,
    instance_id: u32,
    poller: &Arc<ChatPoller>,
    has_matching_player: F,
) -> Result<String, WorkflowError>
where
    F: FnOnce(u32, &str) -> bool,
{
    let id = parse_video_id(video_id)?;
    if !crate::model::supports_live_chat(&id) {
        return Err(WorkflowError::invalid_input(
            "このメディアのライブチャットは未対応です",
        ));
    }
    if !has_matching_player(instance_id, &id) {
        return Err(WorkflowError::invalid_input(
            "戻り先のプレイヤーが見つかりません（終了済みか別の動画を再生中です）",
        ));
    }
    poller.acquire(&id, &panel_consumer(Some(instance_id)), Some(instance_id));
    Ok(id)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::chat::{panel_consumer, ChatPoller, POPUP_CONSUMER};
    use crate::db::Db;
    use crate::filter::NgMatcher;
    use crate::innertube::InnerTube;
    use crate::model::{ChatEvent, ChatKind, ChatReset, ChatStatus};
    use crate::mpv::PlayerManager;
    use crate::ports::{NoopEventSink, NoopMonitorProvider, NoopPopupWindow};
    use crate::yt::YtDlpResolver;

    use super::*;

    fn test_poller_and_players() -> (Arc<ChatPoller>, Arc<PlayerManager>) {
        let db = Db::connect_in_memory().expect("in-memory db");
        let events = Arc::new(NoopEventSink);
        let monitors = Arc::new(NoopMonitorProvider);
        let popup_window = Arc::new(NoopPopupWindow);
        let http = crate::util::http::HttpClients::new()
            .expect("http clients")
            .standard;
        let players = Arc::new(PlayerManager::new(
            events.clone(),
            monitors,
            db.clone(),
            PathBuf::from("."),
            YtDlpResolver::new(None),
            None,
            None,
            http.clone(),
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_| {}),
        ));
        let innertube = Arc::new(InnerTube::with_client(http));
        let ng = Arc::new(NgMatcher::new(db.clone(), events.clone()));
        let poller = Arc::new(ChatPoller::new(
            events,
            db,
            Arc::clone(&players),
            popup_window,
            innertube,
            ng,
        ));
        (poller, players)
    }

    /// WCH-01: `chat_start` / `chat_stop` は URL 正規化・複数利用者維持・全解放・不正 ID 拒否を満たす。
    #[tokio::test]
    async fn wch_01_chat_start_stop_normalizes_and_tracks_consumers() {
        let (poller, _players) = test_poller_and_players();

        // 不正 ID はエラー（登録なし）
        let err = chat_start("not-a-valid-video-id", Some(1), &poller).unwrap_err();
        assert!(matches!(err, WorkflowError::InvalidInput(_)));
        let stop_err = chat_stop("not-a-valid-video-id", Some(1), &poller).unwrap_err();
        assert!(matches!(stop_err, WorkflowError::InvalidInput(_)));

        // URL 形式を 11 文字 ID へ正規化して panel:1 を登録
        let id = chat_start(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            Some(1),
            &poller,
        )
        .expect("chat_start");
        assert_eq!(id, "jNQXAC9IVRw");
        assert!(poller.has_consumer(&id, &panel_consumer(Some(1))));
        assert_eq!(poller.consumer_count(&id), 1);

        // 別利用者（popup）が共存している間は panel:1 解放後も残る
        poller.acquire(&id, POPUP_CONSUMER, Some(1));
        assert_eq!(poller.consumer_count(&id), 2);

        chat_stop(&id, Some(1), &poller).expect("chat_stop panel:1");
        assert!(!poller.has_consumer(&id, &panel_consumer(Some(1))));
        assert!(poller.has_consumer(&id, POPUP_CONSUMER));
        assert_eq!(poller.consumer_count(&id), 1);

        // None 指定は panel:? で対称に開始・停止
        chat_start(&id, None, &poller).expect("chat_start none");
        assert!(poller.has_consumer(&id, &panel_consumer(None)));
        chat_stop(&id, None, &poller).expect("chat_stop none");
        assert!(!poller.has_consumer(&id, &panel_consumer(None)));

        poller.stop_all();
        assert_eq!(poller.consumer_count(&id), 0);
    }

    /// WCH-02: `chat_popup_return_prepare` は未再生インスタンスや不正 ID を拒否し、再生中のみ `panel:<id>` を登録する。
    #[tokio::test]
    async fn wch_02_chat_popup_return_prepare_validates_player_and_acquires_panel() {
        let (poller, players) = test_poller_and_players();

        // 不正動画 ID は拒否
        let bad = chat_popup_return_prepare("invalid", 7, &poller, &players).unwrap_err();
        assert!(matches!(bad, WorkflowError::InvalidInput(_)));

        // 実 PlayerManager に存在しないインスタンスは拒否し利用者登録しない
        let missing = chat_popup_return_prepare("jNQXAC9IVRw", 7, &poller, &players).unwrap_err();
        assert!(matches!(missing, WorkflowError::InvalidInput(_)));
        assert_eq!(poller.consumer_count("jNQXAC9IVRw"), 0);

        // 再生中と一致した場合は URL を正規化して panel:7 を acquire する
        let mut checked = None;
        let id = chat_popup_return_prepare_with(
            "https://youtu.be/jNQXAC9IVRw",
            7,
            &poller,
            |inst, vid| {
                checked = Some((inst, vid.to_string()));
                true
            },
        )
        .expect("return prepare succeeds");
        assert_eq!(id, "jNQXAC9IVRw");
        assert_eq!(checked, Some((7, "jNQXAC9IVRw".to_string())));
        assert!(poller.has_consumer("jNQXAC9IVRw", "panel:7"));

        poller.stop_all();
    }

    /// WCH-03: `ChatEvent` / `ChatStatus` / `ChatReset` の camelCase JSON 往復シリアライズを検証する。
    #[test]
    fn wch_03_chat_model_serde_roundtrip() {
        let ev = ChatEvent {
            item_id: "item-1".to_string(),
            video_id: "jNQXAC9IVRw".to_string(),
            posted_at_usec: 1_700_000_000_123_456,
            author_channel_id: Some("UC123".to_string()),
            author_name: Some("Alice".to_string()),
            kind: ChatKind::Superchat,
            message: "hello".to_string(),
            amount_display: Some("¥500".to_string()),
            ng: false,
            hl: true,
            video_offset_ms: Some(42_000),
        };
        let ev_val = serde_json::to_value(&ev).expect("serialize ChatEvent");
        assert_eq!(ev_val["itemId"], "item-1");
        assert_eq!(ev_val["videoId"], "jNQXAC9IVRw");
        assert_eq!(ev_val["kind"], "superchat");
        let ev_back: ChatEvent = serde_json::from_value(ev_val).expect("deserialize ChatEvent");
        assert_eq!(ev_back, ev);

        let st = ChatStatus {
            video_id: Some("jNQXAC9IVRw".to_string()),
            level: "warn".to_string(),
            message: "reconnecting".to_string(),
        };
        let st_back: ChatStatus =
            serde_json::from_value(serde_json::to_value(&st).expect("serialize ChatStatus"))
                .expect("deserialize ChatStatus");
        assert_eq!(st_back, st);

        let rst = ChatReset {
            video_id: "jNQXAC9IVRw".to_string(),
        };
        let rst_back: ChatReset =
            serde_json::from_value(serde_json::to_value(&rst).expect("serialize ChatReset"))
                .expect("deserialize ChatReset");
        assert_eq!(rst_back, rst);
    }

    /// WCH-04: Twitch ライブはチャット開始・復帰を許可して正規化し、VOD・クリップは拒否する（`chat_stop` は安全に no-op）。
    #[tokio::test]
    async fn wch_04_chat_start_and_return_allow_twitch_live_and_reject_vod_clip() {
        let (poller, _players) = test_poller_and_players();

        // Twitch ライブ（ID / URL）は受理・小文字正規化され panel:1 が登録される
        let live_id = chat_start("https://www.twitch.tv/Shroud", Some(1), &poller)
            .expect("twitch live url allowed");
        assert_eq!(live_id, "tw:live:shroud");
        assert!(poller.has_consumer("tw:live:shroud", &panel_consumer(Some(1))));

        let ret_id = chat_popup_return_prepare_with("tw:live:shroud", 2, &poller, |inst, vid| {
            inst == 2 && vid == "tw:live:shroud"
        })
        .expect("twitch live return allowed");
        assert_eq!(ret_id, "tw:live:shroud");
        assert!(poller.has_consumer("tw:live:shroud", &panel_consumer(Some(2))));

        chat_stop("tw:live:shroud", Some(1), &poller).expect("chat_stop live panel:1");
        assert!(!poller.has_consumer("tw:live:shroud", &panel_consumer(Some(1))));
        assert!(poller.has_consumer("tw:live:shroud", &panel_consumer(Some(2))));
        poller.stop_all();
        assert_eq!(poller.consumer_count("tw:live:shroud"), 0);

        // Twitch VOD・クリップは引き続き拒否し、利用者登録しない
        for input in [
            "tw:vod:123456789",
            "tw:clip:FunSlug-1",
            "https://www.twitch.tv/videos/123456789",
            "https://clips.twitch.tv/FunSlug-1",
        ] {
            let err = chat_start(input, Some(1), &poller).unwrap_err();
            assert!(matches!(err, WorkflowError::InvalidInput(_)));

            let ret_err =
                chat_popup_return_prepare_with(input, 1, &poller, |_, _| true).unwrap_err();
            assert!(matches!(ret_err, WorkflowError::InvalidInput(_)));

            chat_stop(input, Some(1), &poller).expect("chat_stop stays safe for twitch vod/clip");
        }

        assert_eq!(poller.consumer_count("tw:vod:123456789"), 0);
        assert_eq!(poller.consumer_count("tw:clip:FunSlug-1"), 0);
    }
}
