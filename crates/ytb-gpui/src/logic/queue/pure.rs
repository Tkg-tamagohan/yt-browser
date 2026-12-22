//! 連続再生キューの純粋関数群（世代管理・SMTC 遷移・武装計画・永続化変換）。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ytb_core::model::{PlayerEnded, QueueItem, VideoRef};
use ytb_core::ports::MediaTransportAction;

use super::types::{
    ArmPlan, LoopMode, PendingQueueAdd, PlaylistPersistOp, QueueEffects, QueueEndOutcome,
    QueueEntry, QueueItemMeta, QueueKey,
};
use super::QueueStore;

/// 対象キューの現在のクリア世代を返す。
pub fn queue_clear_gen_for(clear_gens: &HashMap<QueueKey, u64>, key: QueueKey) -> u64 {
    clear_gens.get(&key).copied().unwrap_or(0)
}

/// 指定された `target_key` と `clear_gen` が現在も有効（未クリア）か判定する。
pub fn is_pending_queue_add_current(
    clear_gens: &HashMap<QueueKey, u64>,
    target_key: QueueKey,
    clear_gen: u64,
) -> bool {
    queue_clear_gen_for(clear_gens, target_key) == clear_gen
}

/// 指定された `key` のクリア世代を進め、その対象キュー向けの保留項目のみを失効除去する。
pub fn invalidate_pending_queue_adds(
    pending: &mut VecDeque<PendingQueueAdd>,
    clear_gens: &mut HashMap<QueueKey, u64>,
    key: QueueKey,
) {
    let entry = clear_gens.entry(key).or_insert(0);
    *entry = entry.wrapping_add(1);
    pending.retain(|item| item.target_key != key);
}

/// `QueueEffects::invalidated_add_targets` に記録された各キューのクリア世代を進め、
/// 該当キュー向けの保留中 `PendingQueueAdd` を失効除去する。
pub fn apply_invalidated_add_targets(
    fx: &QueueEffects,
    pending: &mut VecDeque<PendingQueueAdd>,
    clear_gens: &mut HashMap<QueueKey, u64>,
) {
    for &key in &fx.invalidated_add_targets {
        invalidate_pending_queue_adds(pending, clear_gens, key);
    }
}

/// 保留キュー先頭から、対象キューの最新クリア世代と一致する次の有効項目を取り出す。
pub fn pop_valid_pending_queue_add(
    pending: &mut VecDeque<PendingQueueAdd>,
    clear_gens: &HashMap<QueueKey, u64>,
) -> Option<PendingQueueAdd> {
    while let Some(item) = pending.pop_front() {
        if is_pending_queue_add_current(clear_gens, item.target_key, item.clear_gen) {
            return Some(item);
        }
    }
    None
}

/// キューの長さ・現在位置・ループモード・再生中フラグから、SMTC 次曲・前曲の遷移先位置を返す。
/// 単発再生や空キュー、`LoopMode::All` での 1 件キューでは `None` を返す。
pub fn smtc_step_target_index(
    len: usize,
    index: usize,
    loop_mode: LoopMode,
    playing_current: bool,
    action: MediaTransportAction,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if loop_mode == LoopMode::All {
        if len < 2 {
            return None;
        }
        return match action {
            MediaTransportAction::Next => {
                if !playing_current {
                    Some(index % len)
                } else {
                    Some((index + 1) % len)
                }
            }
            MediaTransportAction::Previous => {
                if index == 0 {
                    Some(len - 1)
                } else {
                    Some((index - 1).min(len - 1))
                }
            }
        };
    }
    match action {
        MediaTransportAction::Next => {
            if !playing_current {
                (index < len).then_some(index)
            } else {
                (index + 1 < len).then_some(index + 1)
            }
        }
        MediaTransportAction::Previous => (index > 0).then(|| (index - 1).min(len - 1)),
    }
}

/// キューの長さ・現在位置・ループモード・再生中フラグから `(can_next, can_previous)` を返す。
pub fn smtc_nav_availability_for(
    len: usize,
    index: usize,
    loop_mode: LoopMode,
    playing_current: bool,
) -> (bool, bool) {
    (
        smtc_step_target_index(
            len,
            index,
            loop_mode,
            playing_current,
            MediaTransportAction::Next,
        )
        .is_some(),
        smtc_step_target_index(
            len,
            index,
            loop_mode,
            playing_current,
            MediaTransportAction::Previous,
        )
        .is_some(),
    )
}

/// 非エラーの `player://ended` で通常終了トーストを送出すべきか判定する（仕様決定 AA）。
///
/// ループ中（`loop_mode != LoopMode::None`）かつ継続遷移（`ev.continued == true`）の
/// ときのみ抑止し、ループなしのキュー進行および末端終了では通知する。
pub fn should_emit_player_ended_toast(ev: &PlayerEnded, loop_mode: LoopMode) -> bool {
    if ev.reason == "error" || ev.reason.is_empty() {
        return false;
    }
    let looping = ev.continued && loop_mode != LoopMode::None;
    !looping
}

// =============================================================================
// 純粋関数群（src/lib/queue-logic.ts 相当）
// =============================================================================

/// バックエンドへ登録する武装キューを決定する（FR-16、仕様決定 AA・AD）。
/// `index_is_playing` が `false`（再生中項目を削除した直後）のときは
/// `items[index]`（未再生の次項目）から武装に含める（FR-20、仕様決定 AM）。
pub fn arm_plan_for(
    mode: LoopMode,
    items: &[QueueEntry],
    index: usize,
    index_is_playing: bool,
) -> ArmPlan {
    let next_from = if index_is_playing {
        index.saturating_add(1).min(items.len())
    } else {
        index.min(items.len())
    };
    match mode {
        LoopMode::One => match items.get(index) {
            Some(cur) => ArmPlan {
                items: vec![cur.clone()],
                loop_all: true,
            },
            None => ArmPlan {
                items: Vec::new(),
                loop_all: true,
            },
        },
        LoopMode::All => {
            let mut out = Vec::with_capacity(items.len());
            out.extend_from_slice(&items[next_from..]);
            out.extend_from_slice(&items[..next_from]);
            ArmPlan {
                items: out,
                loop_all: true,
            }
        }
        LoopMode::None => ArmPlan {
            items: items[next_from..].to_vec(),
            loop_all: false,
        },
    }
}

/// `player://ended` の `continued_uid` からキュー位置を照合する（BG-10、仕様決定 BK）。
/// 見つからなければ位置を変えない。
pub fn reconcile_index(items: &[QueueEntry], index: usize, continued_uid: Option<i64>) -> usize {
    let Some(uid) = continued_uid else {
        return index;
    };
    items.iter().position(|i| i.uid == uid).unwrap_or(index)
}

/// 項目削除に伴うキュー位置の調整（FR-20、仕様決定 AM）。
pub fn index_after_remove(index: usize, removed: usize, new_len: usize) -> usize {
    let i = if removed < index {
        index.saturating_sub(1)
    } else {
        index
    };
    if new_len == 0 {
        0
    } else {
        i.min(new_len - 1)
    }
}

/// 項目削除後に `items[index]` が実際に再生中かどうか（`playing_current` の遷移）。
pub fn head_playing_after_remove(
    was_playing: bool,
    index: usize,
    removed: usize,
    new_len: usize,
) -> bool {
    if removed != index {
        return was_playing;
    }
    removed >= new_len
}

/// 項目移動（`from` の項目を `to` の位置へ挿入）に伴うキュー位置の調整。
pub fn index_after_move(index: usize, from: usize, to: usize) -> usize {
    if from == index {
        return to;
    }
    if from < index && to >= index {
        return index.saturating_sub(1);
    }
    if from > index && to <= index {
        return index.saturating_add(1);
    }
    index
}

/// 終端イベント（`continued == false`）に対するキューの処置（FR-26、仕様決定 AS）。
/// 一時キューは理由問わず `Destroy`、プレイリストキューは末尾項目の `eof` 終了のみ `Reset`。
pub fn queue_end_outcome(
    playlist_id: Option<i64>,
    reason: &str,
    items: &[QueueEntry],
    index: usize,
    ended_video_id: &str,
) -> QueueEndOutcome {
    if playlist_id.is_none() {
        return QueueEndOutcome::Destroy;
    }
    let last = items.last();
    let consumed = reason == "eof"
        && !items.is_empty()
        && index >= items.len() - 1
        && last.is_some_and(|item| item.video_id == ended_video_id);
    if consumed {
        QueueEndOutcome::Reset
    } else {
        QueueEndOutcome::Destroy
    }
}

/// 「連続再生を止める」後のキュー位置（FR-26、仕様決定 AS）。
/// 一時キューは `0`、プレイリストキューは現在位置を維持する。
pub fn index_after_stop(playlist_id: Option<i64>, index: usize) -> usize {
    if playlist_id.is_none() {
        0
    } else {
        index
    }
}

/// キュー表示メタがフォールバック（タイトルが空、または動画 ID と同一）か判定する。
pub fn is_fallback_title(title: &str, video_id: &str) -> bool {
    title.is_empty() || title == video_id
}

/// `queue_load` の保存位置を項目数へ収める（FR-30）。
pub fn restored_index(item_count: usize, index: i64) -> usize {
    if item_count == 0 || index <= 0 {
        return 0;
    }
    (index as usize).min(item_count - 1)
}

/// プレイリストキュー復元時の保存位置（FR-48、仕様決定 BY）。
/// 対象プレイリストが空（0 件）なら復元しない（`None`）。
pub fn restored_playlist_index(saved_index: i64, item_count: usize) -> Option<usize> {
    if item_count == 0 {
        None
    } else {
        Some(restored_index(item_count, saved_index))
    }
}

/// 「キューに追加」の追加先キューの解決（FR-45、仕様決定 BV）。
pub fn resolve_add_target(selected: QueueKey, selected_exists: bool) -> QueueKey {
    if selected.is_some() && selected_exists {
        selected
    } else {
        None
    }
}

/// 「残りをシャッフル」（FR-46、仕様決定 BW）。
/// 現在位置（`index`）までの順序は保ち、それより後の項目だけを Fisher-Yates で並べ替える。
pub fn shuffle_tail<F>(items: &[QueueEntry], index: usize, mut rand: F) -> Vec<QueueEntry>
where
    F: FnMut() -> f64,
{
    let split = index.saturating_add(1).min(items.len());
    let mut head = items[..split].to_vec();
    let mut tail = items[split..].to_vec();
    if tail.len() > 1 {
        for i in (1..tail.len()).rev() {
            let r = rand().clamp(0.0, 0.999_999_999_999);
            let j = ((r * ((i + 1) as f64)).floor() as usize).min(i);
            tail.swap(i, j);
        }
    }
    head.extend(tail);
    head
}

/// 外部クレートなしの簡易擬似乱数生成器（`shuffle_tail` の本番用）。
pub fn next_rand_unit() -> f64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut s = STATE.load(Ordering::Relaxed);
    if s == 0 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        s = nanos ^ 0x517c_c1b7_2722_0a95;
        if s == 0 {
            s = 0x9e37_79b9_7f4a_7c15;
        }
    }
    // splitmix64 1 ステップ
    s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
    STATE.store(s, Ordering::Relaxed);
    let mut z = s;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    // 上位 53 bit を [0, 1) へ射影
    ((z >> 11) as f64) / ((1u64 << 53) as f64)
}

/// `queue_save` へ渡す項目列への変換（FR-30、仕様決定 AY）。
pub fn persist_items_of<F>(items: &[QueueEntry], mut meta_of: F) -> Vec<QueueItem>
where
    F: FnMut(&str) -> QueueItemMeta,
{
    items
        .iter()
        .map(|entry| {
            let m = meta_of(&entry.video_id);
            QueueItem {
                uid: entry.uid,
                video_id: entry.video_id.clone(),
                title: if m.title.is_empty() {
                    entry.video_id.clone()
                } else {
                    m.title
                },
                channel_title: m.channel_title,
                thumbnail_url: m.thumbnail_url,
            }
        })
        .collect()
}

/// 「プレイリストとして保存」（`queue_save_as_playlist`）へ渡す `VideoRef` 列への変換（FR-47）。
pub fn save_items_of<F>(items: &[QueueEntry], mut meta_of: F) -> Vec<VideoRef>
where
    F: FnMut(&str) -> QueueItemMeta,
{
    items
        .iter()
        .map(|entry| {
            let m = meta_of(&entry.video_id);
            VideoRef {
                video_id: entry.video_id.clone(),
                title: if m.title.is_empty() {
                    entry.video_id.clone()
                } else {
                    m.title
                },
                channel_id: None,
                channel_title: m.channel_title,
                thumbnail_url: m.thumbnail_url,
            }
        })
        .collect()
}

/// データインポート中にプレイリストキュー永続化を許可してよいか判定する（FR-94、仕様決定 DX）。
pub fn should_persist_playlist_queue(captured_gen: u64, current_gen: u64, suspended: bool) -> bool {
    !suspended && captured_gen == current_gen
}

/// ガード中に発生したプレイリスト ID ごとの最後の永続化/削除操作を保留する。
pub fn record_deferred_playlist_persist(
    pending: &mut BTreeMap<i64, PlaylistPersistOp>,
    playlist_id: i64,
    op: PlaylistPersistOp,
) {
    pending.insert(playlist_id, op);
}

/// ガード終了時に保留操作を取り出し、内部マップを空にする。
/// `committed == true` は旧プレイリスト向け保留分を破棄して空を返し、
/// `committed == false` は最後の操作一覧を返して再送出させる。
pub fn flush_deferred_playlist_persists(
    pending: &mut BTreeMap<i64, PlaylistPersistOp>,
    committed: bool,
) -> Vec<(i64, PlaylistPersistOp)> {
    let entries = if committed {
        Vec::new()
    } else {
        pending.iter().map(|(&id, &op)| (id, op)).collect()
    };
    pending.clear();
    entries
}

/// URL 形式の仮 `media_title` を空文字へ潰す（`format::sanitize_media_title` と同一規則）。
pub(super) fn sanitize_media_title_inner(title: &str) -> &str {
    let trimmed = title.trim();
    if trimmed.starts_with("watch?")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        ""
    } else {
        trimmed
    }
}

/// 再生で届いた `media_title` をキューのフォールバック項目へ補完し、
/// 統合 `QueuePanel` のキュー一覧が開口中でタイトルが実際に更新された場合は `true` を返す。
pub fn apply_player_media_title_to_queue(
    queue_store: &mut QueueStore,
    video_id: &str,
    media_title: &str,
) -> (QueueEffects, bool) {
    let queue_list_visible = queue_store.panel_open && queue_store.panel_side_tab.is_none();
    let (fx, title_updated) = queue_store.on_player_media_title_checked(video_id, media_title);
    (fx, queue_list_visible && title_updated)
}
