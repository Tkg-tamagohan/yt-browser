//! `get_live_chat` 応答の actions[] を `ChatEvent` へ正規化し、
//! 重複除去と NG・ハイライト判定を行う（設計書 §6.3、FR-9・FR-69）。

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use serde_json::Value;

use crate::filter::Matcher;
use crate::model::{ChatEvent, ChatKind};

/// 1 セッションで保持する既処理 item ID の上限（重複除去用）。
/// 超限の古い ID は捨てる（ごく古いアイテムの再送は稀で、
/// 重複 1 件が残るだけの影響で上限を超えてメモリを増やし続ける方が悪い）。
const SEEN_CAP: usize = 10_000;

/// 応答の actions[] 全件を正規化し、重複を除き、NG 判定を付けて返す。
/// `seen` は確定済みの既処理 ID、`pending` はこの応答で処理した ID
/// （呼び出し側が `commit_pending` で seen へ移す）。
pub(crate) fn normalize_all(
    matcher: &Matcher,
    video_id: &str,
    actions: &[Value],
    seen: &HashSet<Arc<str>>,
    pending: &mut HashSet<Arc<str>>,
) -> Vec<ChatEvent> {
    let mut items = Vec::with_capacity(actions.len());
    for a in actions {
        iter_action_items(a, None, &mut items);
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(mut e) = (match item {
            ActionItem::Item { v, offset_ms } => renderer_to_event(video_id, v, offset_ms),
            ActionItem::Deleted { target, offset_ms } => {
                Some(deleted_to_event(video_id, target, offset_ms))
            }
        }) else {
            continue;
        };
        // item_id の無いイベント（一部 renderer）は dedup 対象外にする。
        // 既処理判定は &str 借用で先に確認し、重複時の不要な複製を避ける。
        if !e.item_id.is_empty() {
            let id = e.item_id.as_str();
            if seen.contains(id) || pending.contains(id) {
                continue;
            }
            pending.insert(Arc::from(id));
        }
        e.ng = is_ng(matcher, &e);
        e.hl = is_hl(matcher, &e);
        out.push(e);
    }
    out
}

/// 処理したバッチの item ID を既処理集合へ確定し、上限を超えたら古い順に捨てる。
/// `Arc<str>` を `seen` と `order` で共有することで、ID 文字列の二重クローンを避ける。
pub(crate) fn commit_pending(
    seen: &mut HashSet<Arc<str>>,
    order: &mut VecDeque<Arc<str>>,
    pending: &mut HashSet<Arc<str>>,
) {
    for id in pending.drain() {
        if seen.insert(Arc::clone(&id)) {
            order.push_back(id);
        }
    }
    while order.len() > SEEN_CAP {
        if let Some(old) = order.pop_front() {
            seen.remove(&old);
        }
    }
}

/// 既に正規化済みの [`ChatEvent`] 列（Twitch IRC 等）に重複除去・NG・ハイライト判定を適用する。
/// 削除イベント（`ChatKind::Deleted`）は `message` が対象 ID のため NG/HL 判定の対象外とする。
pub(crate) fn filter_and_dedup_events(
    matcher: &Matcher,
    events: Vec<ChatEvent>,
    seen: &HashSet<Arc<str>>,
    pending: &mut HashSet<Arc<str>>,
) -> Vec<ChatEvent> {
    let mut out = Vec::with_capacity(events.len());
    for mut e in events {
        if !e.item_id.is_empty() {
            let id = e.item_id.as_str();
            if seen.contains(id) || pending.contains(id) {
                continue;
            }
            pending.insert(Arc::from(id));
        }
        if e.kind != ChatKind::Deleted {
            e.ng = is_ng(matcher, &e);
            e.hl = is_hl(matcher, &e);
        }
        out.push(e);
    }
    out
}

/// アクションから取り出した処理対象。`Item` は renderer を含む
/// `{<name>Renderer: {...}}` 形の値オブジェクト、`Deleted` は削除対象 ID。
/// `offset_ms` はリプレイの動画内時刻（`videoOffsetTimeMsec`）、ライブでは None。
enum ActionItem<'a> {
    Item {
        v: &'a Value,
        offset_ms: Option<i64>,
    },
    Deleted {
        target: &'a str,
        offset_ms: Option<i64>,
    },
}

/// 1 アクションオブジェクトから処理対象を全て列挙する。
/// `replayChatItemAction`（リプレイ由来）は内側の actions を再帰的に展開し、
/// アクションレベルの `videoOffsetTimeMsec` を内側アイテムへ伝播する。
/// 未知のアクションキーは `other` イベントにするため Item に流す。
fn iter_action_items<'a>(action: &'a Value, offset_ms: Option<i64>, out: &mut Vec<ActionItem<'a>>) {
    let Some(m) = action.as_object() else {
        return;
    };
    for (k, v) in m {
        match k.as_str() {
            "addChatItemAction" => {
                if let Some(item) = v.get("item") {
                    out.push(ActionItem::Item { v: item, offset_ms });
                }
            }
            "replayChatItemAction" => {
                // オフセットは replayChatItemAction レベルに付く。ネストした
                // 内側の値を優先し、無ければ外側を引き継ぐ
                let inner = v
                    .get("videoOffsetTimeMsec")
                    .and_then(|t| t.as_str())
                    .and_then(|s| s.parse::<i64>().ok())
                    .or(offset_ms);
                if let Some(acts) = v.get("actions").and_then(|a| a.as_array()) {
                    for a in acts {
                        iter_action_items(a, inner, out);
                    }
                }
            }
            "removeChatItemAction" | "markChatItemAsDeletedAction" => {
                if let Some(id) = v.get("targetItemId").and_then(|t| t.as_str()) {
                    out.push(ActionItem::Deleted {
                        target: id,
                        offset_ms,
                    });
                }
            }
            "clickTrackingParams" => {}
            _ => out.push(ActionItem::Item { v, offset_ms }),
        }
    }
}

/// `{<rendererName>: {...}}` 形のアイテムを `ChatEvent` に正規化する。
/// `offset_ms` はリプレイの動画内時刻（ライブでは None）。
/// 未知 renderer は `other` イベントにする。
fn renderer_to_event(video_id: &str, item: &Value, offset_ms: Option<i64>) -> Option<ChatEvent> {
    let m = item.as_object()?;
    for (name, r) in m {
        if !name.ends_with("Renderer") {
            continue;
        }
        let (kind, message, amount) = match name.as_str() {
            "liveChatTextMessageRenderer" => (ChatKind::Text, message_text(r.get("message")), None),
            "liveChatPaidMessageRenderer" => (
                ChatKind::Superchat,
                message_text(r.get("message")),
                simple_text(r.get("purchaseAmountText")),
            ),
            "liveChatPaidStickerRenderer" => {
                let amt = simple_text(r.get("purchaseAmountText"));
                (
                    ChatKind::Superchat,
                    match &amt {
                        Some(a) => format!("[スタンプ {a}]"),
                        None => "[スタンプ]".to_string(),
                    },
                    amt,
                )
            }
            "liveChatMembershipItemRenderer"
            | "liveChatSponsorshipsGiftPurchaseAnnouncementRenderer" => {
                let msg = {
                    let t = message_text(r.get("message"));
                    if t.is_empty() {
                        message_text(r.get("headerSubtext"))
                    } else {
                        t
                    }
                };
                (ChatKind::Membership, msg, None)
            }
            _ => (ChatKind::Other, String::new(), None),
        };
        return Some(ChatEvent {
            item_id: r
                .get("id")
                .and_then(|i| i.as_str())
                .unwrap_or_default()
                .to_string(),
            video_id: video_id.to_string(),
            posted_at_usec: r
                .get("timestampUsec")
                .and_then(|t| t.as_str())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or_else(now_usec),
            author_channel_id: r
                .get("authorExternalChannelId")
                .and_then(|c| c.as_str())
                .map(|s| s.to_string()),
            author_name: r
                .get("authorName")
                .and_then(|n| n.get("simpleText"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string())
                .or_else(|| r.get("authorName").map(message_text_opt)),
            kind,
            message,
            amount_display: amount,
            ng: false,
            hl: false,
            video_offset_ms: offset_ms,
        });
    }
    None
}

/// 削除アクションを `deleted` イベントとして正規化する。
/// `message` に削除対象の item ID を入れ、UI 側で該当行の打消しに使う。
fn deleted_to_event(video_id: &str, target_id: &str, offset_ms: Option<i64>) -> ChatEvent {
    ChatEvent {
        item_id: format!("del:{target_id}"),
        video_id: video_id.to_string(),
        posted_at_usec: now_usec(),
        author_channel_id: None,
        author_name: None,
        kind: ChatKind::Deleted,
        message: target_id.to_string(),
        amount_display: None,
        ng: false,
        hl: false,
        video_offset_ms: offset_ms,
    }
}

/// `{ "simpleText": "..." }` / `{ "runs": [{"text": ...} | {"emoji": ...}] }`
/// のどちらからも表示文字列を取る。
fn message_text(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(t) = v.get("simpleText").and_then(|s| s.as_str()) {
        return t.to_string();
    }
    let Some(runs) = v.get("runs").and_then(|r| r.as_array()) else {
        return String::new();
    };
    let mut out = String::new();
    for r in runs {
        if let Some(t) = r.get("text").and_then(|t| t.as_str()) {
            out.push_str(t);
        } else if let Some(e) = r.get("emoji") {
            out.push_str(emoji_text_str(e));
        }
    }
    out
}

/// `message_text` の Option 版。
fn message_text_opt(v: &Value) -> String {
    message_text(Some(v))
}

fn simple_text(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| v.get("simpleText"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
}

/// 絵文字 run の表示文字列（ゼロ確保借用版）。標準絵文字の `emojiId` は絵文字自体なのでそのまま使い、
/// カスタム絵文字（内部 ID）はアクセシビリティラベルかプレースホルダに落とす。
fn emoji_text_str(e: &Value) -> &str {
    if let Some(id) = e.get("emojiId").and_then(|i| i.as_str()) {
        let looks_like_emoji = id.chars().all(|c| !c.is_ascii_alphanumeric() && c != '/');
        if looks_like_emoji {
            return id;
        }
    }
    e.get("image")
        .and_then(|i| i.get("accessibility"))
        .and_then(|a| a.get("accessibilityData"))
        .and_then(|d| d.get("label"))
        .and_then(|l| l.as_str())
        .unwrap_or("[絵文字]")
}

#[cfg(test)]
fn emoji_text(e: &Value) -> String {
    emoji_text_str(e).to_string()
}

fn now_usec() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// ChatEvent への NG 判定。本文と投稿者（名前・チャンネル ID 双方）を対象にする。
fn is_ng(matcher: &Matcher, e: &ChatEvent) -> bool {
    if matcher.is_blocked("chat_text", &e.message) {
        return true;
    }
    for text in [e.author_name.as_deref(), e.author_channel_id.as_deref()]
        .into_iter()
        .flatten()
    {
        if matcher.is_blocked("chat_author", text) {
            return true;
        }
    }
    false
}

/// ChatEvent へのハイライト判定（FR-69、仕様決定 CT）。
/// 適用対象は NG 判定と同じ（`chat_text` は本文、`chat_author` は
/// 投稿者名とチャンネル ID 双方）で、照合は highlight 種別の
/// 専用集合で行う。`ng` と独立に立ち、両方にマッチした発言は
/// `ng` 側の非表示が優先される。
fn is_hl(matcher: &Matcher, e: &ChatEvent) -> bool {
    if matcher.is_highlighted("chat_text", &e.message) {
        return true;
    }
    for text in [e.author_name.as_deref(), e.author_channel_id.as_deref()]
        .into_iter()
        .flatten()
    {
        if matcher.is_highlighted("chat_author", text) {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "normalize_tests.rs"]
mod tests;
