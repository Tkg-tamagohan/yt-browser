use super::*;
use crate::chat::poller::{
    first_replay_posted_ms, premiere_correction_decide, premiere_correction_ms, with_gen,
    PremiereCorrection,
};
use serde_json::json;

fn text_action(id: &str, author: &str, ch: &str, usec: &str, msg: &str) -> Value {
    json!({
        "addChatItemAction": {"item": {"liveChatTextMessageRenderer": {
            "id": id, "timestampUsec": usec,
            "authorName": {"simpleText": author},
            "authorExternalChannelId": ch,
            "message": {"runs": [{"text": msg}]}
        }}}
    })
}

/// CH-01: テキストアクションの正規化（id・時刻・投稿者・本文）。
#[test]
fn normalize_text_action() {
    let a = text_action("id1", "@alice", "UCxxxx", "1700000000000000", "hello");
    let mut items = Vec::new();
    iter_action_items(&a, None, &mut items);
    assert_eq!(items.len(), 1);
    let ev = match &items[0] {
        ActionItem::Item { v, offset_ms } => renderer_to_event("vid123", v, *offset_ms).unwrap(),
        _ => panic!("expected item"),
    };
    assert_eq!(ev.kind, ChatKind::Text);
    assert_eq!(ev.item_id, "id1");
    assert_eq!(ev.author_name.as_deref(), Some("@alice"));
    assert_eq!(ev.author_channel_id.as_deref(), Some("UCxxxx"));
    assert_eq!(ev.posted_at_usec, 1700000000000000);
    assert_eq!(ev.message, "hello");
}

/// CH-02: スパチャは金額と色分類を持つ。
#[test]
fn normalize_superchat() {
    let a = json!({"addChatItemAction": {"item": {"liveChatPaidMessageRenderer": {
        "id": "sc1", "timestampUsec": "1700000000000001",
        "authorName": {"simpleText": "@bob"},
        "message": {"runs": [{"text": "nice!"}]},
        "purchaseAmountText": {"simpleText": "¥500"}
    }}}});
    let mut items = Vec::new();
    iter_action_items(&a, None, &mut items);
    let ev = match &items[0] {
        ActionItem::Item { v, offset_ms } => renderer_to_event("v", v, *offset_ms).unwrap(),
        _ => panic!(),
    };
    assert_eq!(ev.kind, ChatKind::Superchat);
    assert_eq!(ev.amount_display.as_deref(), Some("¥500"));
    assert_eq!(ev.message, "nice!");
}

/// CH-03: 削除アクション（実測の removeChatItemAction と旧名の両方）を
/// deleted イベントにし、対象 ID を message に載せる。
#[test]
fn normalize_delete_actions() {
    for key in ["removeChatItemAction", "markChatItemAsDeletedAction"] {
        let a = json!({key: {"targetItemId": "TGT123"}});
        let mut items = Vec::new();
        iter_action_items(&a, None, &mut items);
        assert_eq!(items.len(), 1, "{key}");
        let ev = match &items[0] {
            ActionItem::Deleted { target, offset_ms } => deleted_to_event("v", target, *offset_ms),
            _ => panic!("{key} should be deleted"),
        };
        assert_eq!(ev.kind, ChatKind::Deleted);
        assert_eq!(ev.message, "TGT123");
    }
}

/// CH-04: 未知の renderer / アクションは other イベントになる。
#[test]
fn unknown_renderers_become_other() {
    let a = json!({"addChatItemAction": {"item": {"liveChatPollRenderer": {
        "id": "p1", "timestampUsec": "1700000000000002"
    }}}});
    let mut items = Vec::new();
    iter_action_items(&a, None, &mut items);
    let ev = match &items[0] {
        ActionItem::Item { v, offset_ms } => renderer_to_event("v", v, *offset_ms).unwrap(),
        _ => panic!(),
    };
    assert_eq!(ev.kind, ChatKind::Other);

    // addBannerToLiveChatCommand のような未知アクションも Item として拾う
    let b =
        json!({"addBannerToLiveChatCommand": {"bannerRenderer": {"liveChatBannerRenderer": {}}}});
    let mut items = Vec::new();
    iter_action_items(&b, None, &mut items);
    assert_eq!(items.len(), 1);
    // {"bannerRenderer": {...}} — bannerRenderer も Renderer 名なので other イベントになる
    let ev = match &items[0] {
        ActionItem::Item { v, offset_ms } => renderer_to_event("v", v, *offset_ms),
        _ => panic!(),
    };
    assert_eq!(ev.unwrap().kind, ChatKind::Other);
}

/// CH-05: replayChatItemAction は内側のアクションを展開する。
#[test]
fn replay_actions_are_flattened() {
    let inner = text_action("r1", "@r", "UCr", "1700000000000003", "replay msg");
    let a = json!({"replayChatItemAction": {"actions": [inner]}});
    let mut items = Vec::new();
    iter_action_items(&a, None, &mut items);
    assert_eq!(items.len(), 1);
    match &items[0] {
        ActionItem::Item { v, offset_ms } => {
            let ev = renderer_to_event("v", v, *offset_ms).unwrap();
            assert_eq!(ev.message, "replay msg");
        }
        _ => panic!(),
    }
}

/// FR-24: replayChatItemAction の videoOffsetTimeMsec が
/// 内側のアイテムへ伝播して video_offset_ms に乗る（AQ）。
/// 削除アクションも同じオフセットを持つ。
#[test]
fn replay_offset_propagates_to_items() {
    let inner = text_action("r1", "@r", "UCr", "1700000000000003", "at 10s");
    let a = json!({"replayChatItemAction": {
        "actions": [inner],
        "videoOffsetTimeMsec": "10000"
    }});
    let mut items = Vec::new();
    iter_action_items(&a, None, &mut items);
    assert_eq!(items.len(), 1);
    match &items[0] {
        ActionItem::Item { v, offset_ms } => {
            assert_eq!(*offset_ms, Some(10_000));
            let ev = renderer_to_event("v", v, *offset_ms).unwrap();
            assert_eq!(ev.video_offset_ms, Some(10_000));
        }
        _ => panic!(),
    }

    let del = json!({"replayChatItemAction": {
        "actions": [{"removeChatItemAction": {"targetItemId": "T1"}}],
        "videoOffsetTimeMsec": "2500"
    }});
    let mut items = Vec::new();
    iter_action_items(&del, None, &mut items);
    match &items[0] {
        ActionItem::Deleted {
            target, offset_ms, ..
        } => {
            assert_eq!(*target, "T1");
            assert_eq!(*offset_ms, Some(2_500));
        }
        _ => panic!(),
    }

    // ライブのトップレベルアクションはオフセットを持たない
    let live = text_action("l1", "@a", "UCa", "1700000000000004", "live");
    let mut items = Vec::new();
    iter_action_items(&live, None, &mut items);
    match &items[0] {
        ActionItem::Item { offset_ms, .. } => assert_eq!(*offset_ms, None),
        _ => panic!(),
    }
}

/// FR-24: 再アンカー世代の接尾辞。gen=0 は不変、gen>0 は item_id に
/// 接尾辞を付け、削除イベントは対象 ID にも付ける。
#[test]
fn with_gen_suffixes_for_reanchor() {
    let a = text_action("x1", "@r", "UCr", "1700000000000005", "m");
    let mut items = Vec::new();
    iter_action_items(&a, Some(500), &mut items);
    let ev = match &items[0] {
        ActionItem::Item { v, offset_ms } => renderer_to_event("v", v, *offset_ms).unwrap(),
        _ => panic!(),
    };
    let same = with_gen(&ev, 0);
    assert_eq!(same.item_id, "x1");
    let re = with_gen(&ev, 3);
    assert_eq!(re.item_id, "x1#g3");

    let del = deleted_to_event("v", "x1", Some(500));
    let re = with_gen(&del, 3);
    assert_eq!(re.item_id, "del:x1#g3");
    assert_eq!(re.message, "x1#g3");
}

/// FR-24: プレミアずれ補正量の推定（暫定方式）。
/// 放送窓 − 動画長が前置き分。30 秒超〜6 時間以内だけ適用。
#[test]
fn premiere_correction_estimates() {
    use crate::innertube::BroadcastWindow;
    let w = |start_ms: i64, end_ms: i64, len_secs: i64| BroadcastWindow {
        start_ms: Some(start_ms),
        end_ms: Some(end_ms),
        length_secs: Some(len_secs),
        is_live_now: Some(false),
    };
    // 前置き 5 分のプレミア: 300 秒補正
    assert!(matches!(
        premiere_correction_ms(&w(0, 300_000 + 600_000, 600)),
        PremiereCorrection::Apply(300_000)
    ));
    // 通常アーカイブ（放送≒動画長、誤差 5 秒）: 補正なし
    assert!(matches!(
        premiere_correction_ms(&w(0, 605_000, 600)),
        PremiereCorrection::None
    ));
    // アーカイブの方が長い（トリミング等）: 補正なし
    assert!(matches!(
        premiere_correction_ms(&w(0, 500_000, 600)),
        PremiereCorrection::None
    ));
    // 前置き 6 時間超は前置きと見做せない: 推定不能
    assert!(matches!(
        premiere_correction_ms(&w(0, 7 * 3_600_000 + 600_000, 600)),
        PremiereCorrection::Unestimable
    ));
    // 情報欠落: 推定不能
    assert!(matches!(
        premiere_correction_ms(&BroadcastWindow::default()),
        PremiereCorrection::Unestimable
    ));
}

/// CH-09: プレミアずれ補正の実測推定（FR-71、仕様決定 CV）。
/// 先頭メッセージの投稿時刻と放送開始の差を実測値とし、
/// 従来値と暫定 60 秒以内の乖離なら実測値を採用する。
#[test]
fn premiere_correction_measured_estimate() {
    use crate::innertube::BroadcastWindow;
    let w = |start_ms: i64, end_ms: i64, len_secs: i64| BroadcastWindow {
        start_ms: Some(start_ms),
        end_ms: Some(end_ms),
        length_secs: Some(len_secs),
        is_live_now: Some(false),
    };
    // 前置き 5 分のプレミア（従来値 300 秒）。
    // 先頭メッセージが放送開始 +310 秒 → 実測 310 秒を採用（乖離 10 秒）
    assert!(matches!(
        premiere_correction_decide(&w(0, 900_000, 600), Some(310_000)),
        PremiereCorrection::Measured(310_000)
    ));
    // 乖離がちょうど 60 秒 → 実測値を採用（境界は含む）
    assert!(matches!(
        premiere_correction_decide(&w(0, 900_000, 600), Some(240_000)),
        PremiereCorrection::Measured(240_000)
    ));
    // 実測値が 0 以下 → 前置きは負になりえないため補正なし
    assert!(matches!(
        premiere_correction_decide(&w(0, 645_000, 600), Some(-10_000)),
        PremiereCorrection::None
    ));
}

/// CH-10: 実測値が従来値から暫定 60 秒を超えて乖離する場合や、
/// 先頭メッセージの投稿時刻が取れない場合は従来方式へフォールバックする
/// （FR-71、仕様決定 CV）。従来方式の推定不能・補正不要は実測で覆さない。
#[test]
fn premiere_correction_measured_fallback() {
    use crate::innertube::BroadcastWindow;
    let w = |start_ms: i64, end_ms: i64, len_secs: i64| BroadcastWindow {
        start_ms: Some(start_ms),
        end_ms: Some(end_ms),
        length_secs: Some(len_secs),
        is_live_now: Some(false),
    };
    // 先頭メッセージが放送開始直後（ロビー中の発言が先頭に来る形）:
    // 実測 ≈0 は従来値 300 秒と乖離 → 従来値を採用
    assert!(matches!(
        premiere_correction_decide(&w(0, 900_000, 600), Some(5_000)),
        PremiereCorrection::Apply(300_000)
    ));
    // 先頭メッセージの投稿時刻が取れない → 従来値
    assert!(matches!(
        premiere_correction_decide(&w(0, 900_000, 600), None),
        PremiereCorrection::Apply(300_000)
    ));
    // 従来方式が推定不能 → Unestimable のまま（暫定解釈）
    assert!(matches!(
        premiere_correction_decide(&BroadcastWindow::default(), Some(0)),
        PremiereCorrection::Unestimable
    ));
    // 従来方式が補正不要 → None のまま（実測で覆さない暫定解釈）
    assert!(matches!(
        premiere_correction_decide(&w(0, 605_000, 600), Some(0)),
        PremiereCorrection::None
    ));
}

/// CH-11: 実測推定の先頭メッセージは削除以外の最初のイベントから
/// 投稿時刻（`timestampUsec`）を取る。削除イベントは実投稿時刻を
/// 持たないため除外する（FR-71、仕様決定 CV）。
#[test]
fn first_replay_posted_ms_picks_first_non_deleted() {
    let del = deleted_to_event("v", "t1", Some(100));
    let ev = ChatEvent {
        item_id: "m1".to_string(),
        video_id: "v".to_string(),
        posted_at_usec: 123_456_789_000,
        author_channel_id: None,
        author_name: None,
        kind: ChatKind::Text,
        message: "m".to_string(),
        amount_display: None,
        ng: false,
        hl: false,
        video_offset_ms: Some(1_000),
    };
    // 先頭が削除イベントでも、その次のメッセージの投稿時刻（µs→ms）を取る
    assert_eq!(
        first_replay_posted_ms(&[del.clone(), ev]),
        Some(123_456_789)
    );
    // 削除イベントだけなら取れない
    assert_eq!(first_replay_posted_ms(&[del]), None);
}

/// CH-06: golden fixture — 実際の get_live_chat 応答（匿名化済み）を
/// 正規化できる。テキスト 2 件＋削除 1 件、継続トークンを含む。
#[test]
fn golden_fixture_normalizes() {
    let v: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/youtube_live_chat.json")).unwrap();
    let lcc = v["continuationContents"]["liveChatContinuation"].clone();
    let (next, timeout, _) = crate::innertube::next_continuation(&lcc).unwrap();
    assert!(!next.is_empty());
    assert!(timeout > 0);

    let actions = lcc["actions"].as_array().unwrap();
    let mut items = Vec::new();
    for a in actions {
        iter_action_items(a, None, &mut items);
    }
    let events: Vec<ChatEvent> = items
        .iter()
        .filter_map(|i| match i {
            ActionItem::Item { v, offset_ms } => renderer_to_event("live1", v, *offset_ms),
            ActionItem::Deleted { target, offset_ms } => {
                Some(deleted_to_event("live1", target, *offset_ms))
            }
        })
        .collect();
    assert_eq!(events.len(), 3);
    assert!(events
        .iter()
        .any(|e| e.kind == ChatKind::Text && !e.message.is_empty()));
    let del = events.iter().find(|e| e.kind == ChatKind::Deleted).unwrap();
    // 削除対象は InnerTube の item ID 形（"Chw..." 相当）の文字列を指す
    assert!(!del.message.is_empty());
    assert!(del.item_id.starts_with("del:"));
}

/// CH-08: dedup は確定済み seen と応答内 pending の 2 段。
/// 未確定（pending が捨てられた）バッチの再送は取り直せる。
#[test]
fn dedup_pending_and_seen_two_tier() {
    let matcher = Matcher::empty();
    let act = text_action("m1", "@a", "UCa", "1700000000000004", "hi");
    let actions = vec![act.clone()];

    let mut seen = HashSet::new();
    let mut order = VecDeque::new();

    // 1 回目: pending に入ってイベントは返る
    let mut pending = HashSet::new();
    let evs = normalize_all(&matcher, "v", &actions, &seen, &mut pending);
    assert_eq!(evs.len(), 1);
    assert!(pending.contains("m1"));

    // pending を捨てたまま同じ応答が再送されると、
    // seen に無いので再度取れる
    pending.clear();
    let evs = normalize_all(&matcher, "v", &actions, &seen, &mut pending);
    assert_eq!(evs.len(), 1);

    // commit 後の再送は dedup される
    commit_pending(&mut seen, &mut order, &mut pending);
    let mut pending2 = HashSet::new();
    let evs = normalize_all(&matcher, "v", &actions, &seen, &mut pending2);
    assert!(evs.is_empty());
}

/// CH-07: 絵文字 run は絵文字自体またはラベルに変換する。
#[test]
fn emoji_run_text() {
    let e = json!({"emojiId": "😀"});
    assert_eq!(emoji_text(&e), "😀");
    let custom = json!({
        "emojiId": "UCabc/def",
        "image": {"accessibility": {"accessibilityData": {"label": ":party:"}}}
    });
    assert_eq!(emoji_text(&custom), ":party:");
    let bare = json!({"emojiId": "UCabc/def"});
    assert_eq!(emoji_text(&bare), "[絵文字]");
}

/// CH-12: highlight 種別の chat_text / chat_author フィルタが
/// hl フラグを立て、ng は立てない（FR-69、仕様決定 CT）。
/// chat_author は投稿者名とチャンネル ID の双方にマッチする。
#[test]
fn highlight_filters_set_hl_not_ng() {
    let m = Matcher::rebuild(&[
        crate::model::Filter {
            id: 0,
            target: "chat_text".into(),
            kind: "highlight".into(),
            pattern: "初見".into(),
            enabled: true,
            created_at: String::new(),
        },
        crate::model::Filter {
            id: 0,
            target: "chat_author".into(),
            kind: "highlight".into(),
            pattern: "UChl".into(),
            enabled: true,
            created_at: String::new(),
        },
    ]);
    let seen = HashSet::new();
    let mut pending = HashSet::new();
    // 本文マッチ
    let a = text_action("h1", "@a", "UCa", "1700000000000006", "初見です");
    let evs = normalize_all(&m, "v", &[a], &seen, &mut pending);
    assert_eq!(evs.len(), 1);
    assert!(evs[0].hl);
    assert!(!evs[0].ng);
    // 投稿者（チャンネル ID）マッチ
    let a = text_action("h2", "@a", "UChlUser", "1700000000000006", "こんにちは");
    let evs = normalize_all(&m, "v", &[a], &seen, &mut pending);
    assert_eq!(evs.len(), 1);
    assert!(evs[0].hl);
    assert!(!evs[0].ng);
    // どちらにもマッチしない
    let a = text_action("h3", "@a", "UCa", "1700000000000006", "普通の発言");
    let evs = normalize_all(&m, "v", &[a], &seen, &mut pending);
    assert_eq!(evs.len(), 1);
    assert!(!evs[0].hl);
    assert!(!evs[0].ng);
}

/// CH-13: NG と highlight の双方にマッチする発言は ng と hl の
/// 両方が立つ。表示上の優先（ng の非表示）は UI 側の責務
/// （FR-69、仕様決定 CT）。
#[test]
fn ng_and_highlight_are_independent() {
    let m = Matcher::rebuild(&[
        crate::model::Filter {
            id: 0,
            target: "chat_text".into(),
            kind: "literal".into(),
            pattern: "宣伝".into(),
            enabled: true,
            created_at: String::new(),
        },
        crate::model::Filter {
            id: 0,
            target: "chat_text".into(),
            kind: "highlight".into(),
            pattern: "宣伝".into(),
            enabled: true,
            created_at: String::new(),
        },
    ]);
    let seen = HashSet::new();
    let mut pending = HashSet::new();
    let a = text_action("n1", "@a", "UCa", "1700000000000007", "宣伝です");
    let evs = normalize_all(&m, "v", &[a], &seen, &mut pending);
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ng);
    assert!(evs[0].hl);
}
