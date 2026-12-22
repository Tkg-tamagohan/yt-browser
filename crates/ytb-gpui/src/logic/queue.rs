//! 連続再生キュー・ループ・永続化ガードの純粋ロジックおよびインメモリ状態機械
//! （FR-10・FR-16・FR-20・FR-26・FR-29・FR-30・FR-45〜FR-48・FR-94・FR-95）。
//!
//! 非同期 I/O（`player_set_queue` / `queue_save` / `queue_playlist_*`）は戻り値の意図型
//! （`QueueMutationEffects` 等）として分離し、すべての競合防御・寿命ルール・ガード遷移を
//! 単体テストで決定論的に検証できるようにする。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ytb_core::model::{
    PlayerEnded, PlaylistEntry, PlaylistQueueState, QueueArmItem, QueueItem, QueueSnapshot,
    VideoRef,
};
use ytb_core::ports::MediaTransportAction;
pub use ytb_core::workflow::queue::MAX_QUEUE_ITEMS;

/// キュー項目数が上限（`MAX_QUEUE_ITEMS`）に達して追加できないことを表すエラー。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLimitError;

/// `dispatch_queue_add` で待機・飛行中のキュー追加要求（対象キュー単位の世代管理用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingQueueAdd {
    pub video_id: String,
    pub target_key: QueueKey,
    pub clear_gen: u64,
}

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

/// キューの識別子。`None` は一時キュー、`Some(playlist_id)` はそのプレイリストのキュー。
pub type QueueKey = Option<i64>;

/// キュー項目の識別子付きエントリ（BG-10、仕様決定 BK）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEntry {
    pub uid: i64,
    pub video_id: String,
}

impl QueueEntry {
    pub fn to_arm_item(&self) -> QueueArmItem {
        QueueArmItem {
            uid: self.uid,
            video_id: self.video_id.clone(),
        }
    }
}

/// キュー項目の表示メタ（セッション内メモリで共有）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItemMeta {
    pub title: String,
    pub channel_title: Option<String>,
    pub thumbnail_url: Option<String>,
}

/// ループ状態（仕様決定 AA）。「なし」「全体」「1 項目」の 3 状態。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoopMode {
    #[default]
    None,
    All,
    One,
}

impl LoopMode {
    /// なし → 全体 → 1 項目 → なし の順で巡回する。
    pub fn next(self) -> Self {
        match self {
            Self::None => Self::All,
            Self::All => Self::One,
            Self::One => Self::None,
        }
    }

    /// ボタン表示用の i18n キーを返す。
    pub fn label_key(self) -> &'static str {
        match self {
            Self::None => "player.loop.none",
            Self::All => "player.loop.all",
            Self::One => "player.loop.one",
        }
    }
}

/// バックエンドへ登録する武装計画。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmPlan {
    pub items: Vec<QueueEntry>,
    pub loop_all: bool,
}

impl ArmPlan {
    pub fn empty() -> Self {
        Self {
            items: Vec::new(),
            loop_all: false,
        }
    }

    pub fn to_arm_items(&self) -> Vec<QueueArmItem> {
        self.items.iter().map(QueueEntry::to_arm_item).collect()
    }
}

/// 終端イベント（`continued == false`）に対するキューの処置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueEndOutcome {
    /// プレイリストキュー末尾の `eof` 消費完了: 位置を先頭へ戻して残す。
    Reset,
    /// それ以外の終端: キューを畳む（一時キューは空化、プレイリストキューは削除）。
    Destroy,
}

/// インポート中に保留するプレイリストキュー永続化操作（FR-94、仕様決定 DX）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistPersistOp {
    Save { current_index: i64 },
    Clear,
}

/// 統合キューパネルの固定サイドタブ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuePanelSideTab {
    Waits,
    Bookmarks,
}

/// キュー 1 個の状態。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueState {
    pub playlist_id: Option<i64>,
    pub playlist_name: String,
    pub items: Vec<QueueEntry>,
    pub index: usize,
    pub instance_id: Option<u32>,
    pub playing_current: bool,
}

impl QueueState {
    pub fn new(playlist_id: Option<i64>, playlist_name: impl Into<String>) -> Self {
        Self {
            playlist_id,
            playlist_name: playlist_name.into(),
            items: Vec::new(),
            index: 0,
            instance_id: None,
            playing_current: true,
        }
    }
}

/// 永続化チェーンへ投入する保存操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistJob {
    SaveTemp {
        items: Vec<QueueItem>,
        current_index: i64,
    },
    Playlist {
        playlist_id: i64,
        op: PlaylistPersistOp,
        gen: u64,
    },
}

/// インスタンス武装チェーンへ投入する対象。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArmTarget {
    /// 現在の状態から `latest_plan(instance_id)` を評価して武装する。
    Latest {
        instance_id: u32,
        is_cycle_loop: bool,
        override_video_id: Option<String>,
    },
    /// キューから外したインスタンスの武装を単独ループまたは解除へ切り替える。
    Detached { instance_id: u32 },
}

/// `QueueStore` のミューテーションが発生させた非同期副作用の集合。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueEffects {
    pub persist_jobs: Vec<PersistJob>,
    pub arm_targets: Vec<ArmTarget>,
    /// 現在 `QueuePanel` で選択中だったキューが破棄・空化・別キューへフォールバックされたとき `true`。
    pub selected_queue_invalidated: bool,
    /// キュー破棄・再初期化により保留中の `PendingQueueAdd` を失効させる対象キュー一覧。
    pub invalidated_add_targets: Vec<QueueKey>,
}

/// 共有「プレイリストとして保存」入力欄（`save_playlist_input`）の開閉・送信中・世代管理。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavePlaylistInputState {
    pub open: bool,
    pub busy: bool,
    pub session_gen: u64,
    pub target_key: Option<QueueKey>,
}

impl SavePlaylistInputState {
    /// 指定キュー向けに入力欄を開く。保存進行中（`busy == true`）は抑止して `false` を返す。
    pub fn open(&mut self, target_key: QueueKey) -> bool {
        if self.busy {
            return false;
        }
        self.open = true;
        self.target_key = Some(target_key);
        self.session_gen = self.session_gen.wrapping_add(1);
        true
    }

    /// 入力欄を閉鎖・リセットする（トグル閉鎖・Cancel・対象消滅・パネル閉鎖・タブ切替共通）。
    ///
    /// 世代カウンタを必ず加算し、進行中保存の遅延完了による新セッション破壊を防ぐ。
    pub fn close(&mut self) {
        self.open = false;
        self.busy = false;
        self.target_key = None;
        self.session_gen = self.session_gen.wrapping_add(1);
    }

    /// 非同期保存開始時に `(対象キュー, 捕捉世代)` を返し `busy = true` にする。
    /// 未展開・保存中・対象キュー不一致の場合は `None` を返す。
    pub fn begin_save(&mut self, target_key: QueueKey) -> Option<(QueueKey, u64)> {
        if !self.open || self.busy || self.target_key != Some(target_key) {
            return None;
        }
        self.busy = true;
        Some((target_key, self.session_gen))
    }

    /// 非同期保存完了を反映する。
    ///
    /// 対象キューとセッション世代の双方一致時のみ `busy` を解除し、成功時は入力欄閉鎖と世代加算を行って
    /// `true`（共有 `TextInput` クリア要）を返す。不一致時は状態を変更せず `false` を返す。
    pub fn finish_save(
        &mut self,
        target_key: QueueKey,
        captured_gen: u64,
        succeeded: bool,
    ) -> bool {
        if self.target_key != Some(target_key) || self.session_gen != captured_gen {
            return false;
        }
        self.busy = false;
        if succeeded {
            self.open = false;
            self.target_key = None;
            self.session_gen = self.session_gen.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// `QueueEffects` 適用後に「プレイリストとして保存」入力欄を自動閉鎖すべきか判定する。
    ///
    /// 展開中かつ、選択中キューの無効化・対象キューの切替・対象キュー空化（または消滅）の
    /// いずれかが成立したときに `true` を返す。
    pub fn should_close_after_effects(
        &self,
        selected_key: QueueKey,
        selected_queue_invalidated: bool,
        selected_queue_has_items: bool,
    ) -> bool {
        self.open
            && (selected_queue_invalidated
                || self.target_key != Some(selected_key)
                || !selected_queue_has_items)
    }
}

/// SMTC の次曲・前曲アクションに対するキュー遷移先情報（Issue #514）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueStepTarget {
    pub key: QueueKey,
    pub target_index: usize,
    pub target_uid: i64,
    pub target_video_id: String,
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

impl QueueEffects {
    fn push_persist(&mut self, job: PersistJob) {
        self.persist_jobs.push(job);
    }

    fn push_arm(&mut self, target: ArmTarget) {
        self.arm_targets.push(target);
    }

    fn push_invalidated_add_target(&mut self, key: QueueKey) {
        if !self.invalidated_add_targets.contains(&key) {
            self.invalidated_add_targets.push(key);
        }
    }

    fn merge_discard(&mut self, other: QueueEffects, include_arms: bool) {
        self.persist_jobs.extend(other.persist_jobs);
        if include_arms {
            self.arm_targets.extend(other.arm_targets);
        }
        self.selected_queue_invalidated |= other.selected_queue_invalidated;
        for key in other.invalidated_add_targets {
            self.push_invalidated_add_target(key);
        }
    }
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
fn sanitize_media_title_inner(title: &str) -> &str {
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

// =============================================================================
// QueueStore（全キュー・ループ・世代・インポートガードの統合インメモリ状態）
// =============================================================================

/// キュー・ループ・メタ・武装世代・インポートガードを束ねる状態機械。
#[derive(Debug)]
pub struct QueueStore {
    uid_counter: i64,
    queues: BTreeMap<QueueKey, QueueState>,
    meta: HashMap<String, QueueItemMeta>,
    loop_modes: HashMap<u32, LoopMode>,
    standalone_loop_entries: HashMap<u32, QueueEntry>,
    armed_seqs: HashMap<u32, u64>,
    rearm_pending: HashSet<u32>,
    playlist_persist_gen: u64,
    playlist_import_suspended: bool,
    deferred_playlist_persists: BTreeMap<i64, PlaylistPersistOp>,
    pub panel_open: bool,
    panel_selected: QueueKey,
    pub panel_side_tab: Option<QueuePanelSideTab>,
}

impl Default for QueueStore {
    fn default() -> Self {
        Self::new()
    }
}

impl QueueStore {
    pub fn new() -> Self {
        let mut queues = BTreeMap::new();
        queues.insert(None, QueueState::new(None, ""));
        Self {
            uid_counter: 0,
            queues,
            meta: HashMap::new(),
            loop_modes: HashMap::new(),
            standalone_loop_entries: HashMap::new(),
            armed_seqs: HashMap::new(),
            rearm_pending: HashSet::new(),
            playlist_persist_gen: 0,
            playlist_import_suspended: false,
            deferred_playlist_persists: BTreeMap::new(),
            panel_open: false,
            panel_selected: None,
            panel_side_tab: None,
        }
    }

    pub fn next_uid(&mut self) -> i64 {
        self.uid_counter += 1;
        self.uid_counter
    }

    pub fn new_entry(&mut self, video_id: impl Into<String>) -> QueueEntry {
        let uid = self.next_uid();
        QueueEntry {
            uid,
            video_id: video_id.into(),
        }
    }

    pub fn queues(&self) -> &BTreeMap<QueueKey, QueueState> {
        &self.queues
    }

    pub fn queue_at(&self, key: QueueKey) -> Option<&QueueState> {
        self.queues.get(&key)
    }

    /// 指定プレイリストのキューが現在再生中で、かつ `video_id` を再生位置として保持中か。
    /// 先頭再生中項目の削除直後（`playing_current == false`）は次項目を再生中扱いしない。
    pub fn is_playlist_playing_at(&self, playlist_id: i64, video_id: &str) -> bool {
        self.queues
            .get(&Some(playlist_id))
            .filter(|q| q.instance_id.is_some() && q.playing_current)
            .and_then(|q| q.items.get(q.index))
            .is_some_and(|e| e.video_id == video_id)
    }

    pub fn temp_queue(&self) -> &QueueState {
        self.queues.get(&None).unwrap_or_else(|| {
            tracing::warn!("一時キューエントリが欠落しているため空の一時キューを返します");
            static EMPTY: std::sync::OnceLock<QueueState> = std::sync::OnceLock::new();
            EMPTY.get_or_init(|| QueueState::new(None, ""))
        })
    }

    /// 選択中タブの実効キー（実在キー検証込み。消滅済みなら一時キュー `None` を返す）。
    pub fn selected_panel(&self) -> QueueKey {
        if self.queues.contains_key(&self.panel_selected) {
            self.panel_selected
        } else {
            None
        }
    }

    /// 選択中タブの実効キー（`selected_panel` の別名）。
    pub fn selected_queue_key(&self) -> QueueKey {
        self.selected_panel()
    }

    /// パネルの選択中タブを更新する。存在しないキーが渡された場合は一時キュー `None` へ正規化する。
    pub fn set_selected_panel(&mut self, key: QueueKey) -> QueueKey {
        self.panel_selected = if self.queues.contains_key(&key) {
            key
        } else {
            None
        };
        self.panel_selected
    }

    /// 選択中タブが消滅済みキューを指していれば一時キュー `None` へ戻し、変更が発生したら `true` を返す。
    pub fn reconcile_selected_panel(&mut self) -> bool {
        if self.panel_selected.is_some() && !self.queues.contains_key(&self.panel_selected) {
            self.panel_selected = None;
            true
        } else {
            false
        }
    }

    /// 指定インスタンスを背負っているキューのキーを返す。
    pub fn queue_key_of_instance(&self, instance_id: u32) -> Option<QueueKey> {
        self.queues
            .iter()
            .find_map(|(&key, q)| (q.instance_id == Some(instance_id)).then_some(key))
    }

    pub fn loop_mode(&self, instance_id: u32) -> LoopMode {
        self.loop_modes
            .get(&instance_id)
            .copied()
            .unwrap_or(LoopMode::None)
    }

    /// 指定インスタンスにおける SMTC の `(can_next, can_previous)` を返す（Issue #514）。
    /// 単発再生（キュー非所属）は `(false, false)`、`LoopMode::All` かつ 2 件以上なら `(true, true)`。
    pub fn smtc_nav_availability(&self, instance_id: u32) -> (bool, bool) {
        let Some(key) = self.queue_key_of_instance(instance_id) else {
            return (false, false);
        };
        let Some(q) = self.queues.get(&key) else {
            return (false, false);
        };
        smtc_nav_availability_for(
            q.items.len(),
            q.index,
            self.loop_mode(instance_id),
            q.playing_current,
        )
    }

    /// 指定インスタンスに対する SMTC 次曲・前曲アクションの遷移先項目を返す（Issue #514）。
    pub fn smtc_step_target(
        &self,
        instance_id: u32,
        action: MediaTransportAction,
    ) -> Option<QueueStepTarget> {
        let key = self.queue_key_of_instance(instance_id)?;
        let q = self.queues.get(&key)?;
        let target_index = smtc_step_target_index(
            q.items.len(),
            q.index,
            self.loop_mode(instance_id),
            q.playing_current,
            action,
        )?;
        let entry = q.items.get(target_index)?;
        Some(QueueStepTarget {
            key,
            target_index,
            target_uid: entry.uid,
            target_video_id: entry.video_id.clone(),
        })
    }

    /// SMTC 操作による `player_switch` 成功後にキュー位置を更新し、永続化と再武装を積む。
    pub fn apply_smtc_step_switched(
        &mut self,
        key: QueueKey,
        instance_id: u32,
        target_uid: i64,
        target_video_id: &str,
    ) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let Some(q) = self.queues.get_mut(&key) else {
            return fx;
        };
        if q.instance_id != Some(instance_id) || q.items.is_empty() {
            return fx;
        }
        if let Some(pos) = q.items.iter().position(|item| item.uid == target_uid) {
            q.index = pos;
            q.playing_current = true;
        } else {
            q.index = q.index.min(q.items.len() - 1);
            q.playing_current = false;
        }
        self.persist_for_key(key, &mut fx);
        fx.push_arm(ArmTarget::Latest {
            instance_id,
            is_cycle_loop: false,
            override_video_id: Some(target_video_id.to_string()),
        });
        fx
    }

    pub fn armed_seq(&self, instance_id: u32) -> u64 {
        self.armed_seqs.get(&instance_id).copied().unwrap_or(0)
    }

    pub fn is_rearm_pending(&self, instance_id: u32) -> bool {
        self.rearm_pending.contains(&instance_id)
    }

    pub fn playlist_persist_gen(&self) -> u64 {
        self.playlist_persist_gen
    }

    pub fn is_playlist_import_suspended(&self) -> bool {
        self.playlist_import_suspended
    }

    pub fn should_persist_playlist(&self, captured_gen: u64) -> bool {
        should_persist_playlist_queue(
            captured_gen,
            self.playlist_persist_gen,
            self.playlist_import_suspended,
        )
    }

    /// キュー項目の表示メタへの参照を引く（未登録時は `None`、ゼロクローン）。
    pub fn meta_ref(&self, video_id: &str) -> Option<&QueueItemMeta> {
        self.meta.get(video_id)
    }

    /// キュー項目の表示タイトルへの参照を引く（未登録時は `video_id` を返す、ゼロクローン）。
    pub fn title_of<'a>(&'a self, video_id: &'a str) -> &'a str {
        self.meta
            .get(video_id)
            .map_or(video_id, |m| m.title.as_str())
    }

    /// キュー項目の表示メタを引く。未登録は `video_id` をタイトル代わりにする。
    pub fn meta_of(&self, video_id: &str) -> QueueItemMeta {
        self.meta
            .get(video_id)
            .cloned()
            .unwrap_or_else(|| QueueItemMeta {
                title: video_id.to_string(),
                channel_title: None,
                thumbnail_url: None,
            })
    }

    /// 表示メタを記憶する。実タイトル先勝ち＋フォールバック項目のみ後着実タイトルで上書き。
    /// フォールバックからの更新が一時キュー項目に及ぶときは永続化ジョブを返す。
    pub fn remember_meta(&mut self, v: &VideoRef) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let had_existing = self.meta.contains_key(&v.video_id);
        if let Some(cur) = self.meta.get(&v.video_id) {
            if !is_fallback_title(&cur.title, &v.video_id) || v.title.is_empty() {
                return fx;
            }
        }
        let prev = self.meta.get(&v.video_id).cloned();
        let resolved_title = if v.title.is_empty() {
            v.video_id.clone()
        } else {
            v.title.clone()
        };
        let channel_title = v
            .channel_title
            .clone()
            .or_else(|| prev.as_ref().and_then(|p| p.channel_title.clone()));
        let thumbnail_url = v
            .thumbnail_url
            .clone()
            .or_else(|| prev.as_ref().and_then(|p| p.thumbnail_url.clone()));
        self.meta.insert(
            v.video_id.clone(),
            QueueItemMeta {
                title: resolved_title,
                channel_title,
                thumbnail_url,
            },
        );
        if had_existing
            && self
                .temp_queue()
                .items
                .iter()
                .any(|i| i.video_id == v.video_id)
        {
            fx.push_persist(self.build_temp_persist_job());
        }
        fx
    }

    /// いずれかのキューに当該 `video_id` が現存する場合のみメタを記憶する。
    /// `video_meta_resolve` 待機中に項目削除・全消去が起きた場合の孤立メタ再挿入を防ぐ。
    pub fn remember_meta_if_present(&mut self, v: &VideoRef) -> QueueEffects {
        let present = self
            .queues
            .values()
            .any(|q| q.items.iter().any(|item| item.video_id == v.video_id));
        if !present {
            return QueueEffects::default();
        }
        self.remember_meta(v)
    }

    /// `player://state` で届いた `media_title` により、フォールバック項目を実タイトルで補完する。
    pub fn on_player_media_title(&mut self, video_id: &str, media_title: &str) -> QueueEffects {
        self.on_player_media_title_checked(video_id, media_title).0
    }

    /// `player://state` で届いた `media_title` により、フォールバック項目を実タイトルで補完し、
    /// 表示タイトルが実際に変化したかも返す（ゼロクローン判定）。
    pub fn on_player_media_title_checked(
        &mut self,
        video_id: &str,
        media_title: &str,
    ) -> (QueueEffects, bool) {
        let title = sanitize_media_title_inner(media_title);
        if title.is_empty() {
            return (QueueEffects::default(), false);
        }
        let Some(cur) = self.meta.get(video_id) else {
            return (QueueEffects::default(), false);
        };
        if !is_fallback_title(&cur.title, video_id) {
            return (QueueEffects::default(), false);
        }
        let title_changed = cur.title != title;
        let fx = self.remember_meta(&VideoRef {
            video_id: video_id.to_string(),
            title: title.to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
        (fx, title_changed)
    }

    fn prune_meta(&mut self) {
        let mut used: HashSet<&str> = HashSet::new();
        for q in self.queues.values() {
            for e in &q.items {
                used.insert(e.video_id.as_str());
            }
        }
        let unused: Vec<String> = self
            .meta
            .keys()
            .filter(|id| !used.contains(id.as_str()))
            .cloned()
            .collect();
        for id in unused {
            self.meta.remove(&id);
        }
    }

    fn build_temp_persist_job(&self) -> PersistJob {
        let q = self.temp_queue();
        let items = persist_items_of(&q.items, |vid| self.meta_of(vid));
        PersistJob::SaveTemp {
            items,
            current_index: q.index as i64,
        }
    }

    fn build_playlist_persist_job(
        &mut self,
        playlist_id: i64,
        op: PlaylistPersistOp,
    ) -> Option<PersistJob> {
        if self.playlist_import_suspended {
            record_deferred_playlist_persist(&mut self.deferred_playlist_persists, playlist_id, op);
            return None;
        }
        Some(PersistJob::Playlist {
            playlist_id,
            op,
            gen: self.playlist_persist_gen,
        })
    }

    fn persist_for_key(&mut self, key: QueueKey, fx: &mut QueueEffects) {
        match key {
            None => fx.push_persist(self.build_temp_persist_job()),
            Some(pid) => {
                if let Some(q) = self.queues.get(&Some(pid)) {
                    let op = PlaylistPersistOp::Save {
                        current_index: q.index as i64,
                    };
                    if let Some(job) = self.build_playlist_persist_job(pid, op) {
                        fx.push_persist(job);
                    }
                }
            }
        }
    }

    /// キュー外単独ループ用の `QueueEntry` を取得（同一動画なら同じ `uid` を維持、FR-95）。
    pub fn standalone_loop_entry(&mut self, instance_id: u32, video_id: &str) -> QueueEntry {
        if let Some(existing) = self.standalone_loop_entries.get(&instance_id) {
            if existing.video_id == video_id {
                return existing.clone();
            }
        }
        let entry = self.new_entry(video_id);
        self.standalone_loop_entries
            .insert(instance_id, entry.clone());
        entry
    }

    fn set_loop_mode(&mut self, instance_id: u32, mode: LoopMode) {
        if mode == LoopMode::None {
            self.loop_modes.remove(&instance_id);
            self.standalone_loop_entries.remove(&instance_id);
        } else {
            self.loop_modes.insert(instance_id, mode);
        }
    }

    /// インスタンス終了・クローズ時にループ状態を外す。
    pub fn clear_loop(&mut self, instance_id: u32) {
        self.standalone_loop_entries.remove(&instance_id);
        self.loop_modes.remove(&instance_id);
    }

    /// 実行時点の最新意図から武装計画を作る。
    /// `playing_video_id` には現在そのインスタンスで再生中の動画 ID（`cards.get(id)` 等）を渡す。
    pub fn latest_plan(&mut self, instance_id: u32, playing_video_id: Option<&str>) -> ArmPlan {
        if let Some(key) = self.queue_key_of_instance(instance_id) {
            if let Some(q) = self.queues.get(&key) {
                return arm_plan_for(
                    self.loop_mode(instance_id),
                    &q.items,
                    q.index,
                    q.playing_current,
                );
            }
        }
        if self.loop_mode(instance_id) == LoopMode::None {
            return ArmPlan::empty();
        }
        match playing_video_id {
            Some(vid) if !vid.is_empty() => ArmPlan {
                items: vec![self.standalone_loop_entry(instance_id, vid)],
                loop_all: true,
            },
            _ => ArmPlan {
                items: Vec::new(),
                loop_all: true,
            },
        }
    }

    /// `player_set_queue` の戻り値（`applied`）を処理する。
    /// 世代ずれ拒否かつ観測世代が既に進んでいる場合は即時再武装が必要（戻り値 `true`）。
    pub fn on_arm_applied(&mut self, instance_id: u32, sent_seq: u64, applied: bool) -> bool {
        if applied {
            self.rearm_pending.remove(&instance_id);
            return false;
        }
        self.rearm_pending.insert(instance_id);
        self.armed_seq(instance_id) > sent_seq
    }

    /// `player_set_queue` がエラーで失敗した場合のクリーンアップ。
    pub fn on_arm_error(&mut self, instance_id: u32, is_cycle_loop: bool) -> QueueEffects {
        let mut fx = QueueEffects::default();
        if let Some(key) = self.queue_key_of_instance(instance_id) {
            if self
                .queues
                .get(&key)
                .is_some_and(|q| q.instance_id == Some(instance_id))
            {
                let discard_fx = self.discard_queue(key);
                // 既に存在しないインスタンスへの detach 武装は不要
                fx.merge_discard(discard_fx, false);
            }
        }
        if is_cycle_loop {
            self.clear_loop(instance_id);
        }
        fx
    }

    /// ループ状態を なし → 全体 → 1 項目 へ切り替える（仕様決定 AA）。
    pub fn cycle_loop(&mut self, instance_id: u32) -> QueueEffects {
        let next = self.loop_mode(instance_id).next();
        self.set_loop_mode(instance_id, next);
        let mut fx = QueueEffects::default();
        fx.push_arm(ArmTarget::Latest {
            instance_id,
            is_cycle_loop: true,
            override_video_id: None,
        });
        fx
    }

    /// 起動時の一時キュー復元を反映し、メタ再補完が必要なフォールバック動画 ID 一覧を返す。
    pub fn apply_restored_temp_queue(&mut self, snap: QueueSnapshot) -> Vec<String> {
        for item in &snap.items {
            self.meta
                .entry(item.video_id.clone())
                .or_insert_with(|| QueueItemMeta {
                    title: if item.title.is_empty() {
                        item.video_id.clone()
                    } else {
                        item.title.clone()
                    },
                    channel_title: item.channel_title.clone(),
                    thumbnail_url: item.thumbnail_url.clone(),
                });
        }
        let max_uid = snap.items.iter().map(|i| i.uid).max().unwrap_or(0);
        self.uid_counter = self.uid_counter.max(max_uid);

        let mut entries = Vec::with_capacity(snap.items.len());
        for item in &snap.items {
            let uid = if item.uid > 0 {
                item.uid
            } else {
                self.next_uid()
            };
            entries.push(QueueEntry {
                uid,
                video_id: item.video_id.clone(),
            });
        }
        let idx = restored_index(entries.len(), snap.current_index);
        if let Some(q) = self.queues.get_mut(&None) {
            q.items = entries;
            q.index = idx;
            q.playing_current = true;
        }

        let mut seen = HashSet::new();
        let mut fallback_ids = Vec::new();
        for e in &self.temp_queue().items {
            if seen.insert(e.video_id.clone())
                && is_fallback_title(self.title_of(&e.video_id), &e.video_id)
            {
                fallback_ids.push(e.video_id.clone());
            }
        }
        fallback_ids
    }

    /// 起動時/再同期時のプレイリストキュー 1 件を復元する。
    /// 対象プレイリストが空なら復元せず、DB 保存行のクリアジョブを返す。
    pub fn apply_restored_playlist_queue(
        &mut self,
        state: &PlaylistQueueState,
        entries: &[PlaylistEntry],
    ) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let key = Some(state.playlist_id);
        if self.queues.contains_key(&key) {
            return fx;
        }
        let Some(index) = restored_playlist_index(state.current_index, entries.len()) else {
            if let Some(job) =
                self.build_playlist_persist_job(state.playlist_id, PlaylistPersistOp::Clear)
            {
                fx.push_persist(job);
            }
            return fx;
        };

        let mut q = QueueState::new(Some(state.playlist_id), &state.playlist_name);
        q.items = entries
            .iter()
            .map(|e| self.new_entry(&e.video_id))
            .collect();
        q.index = index;
        self.queues.insert(key, q);

        for e in entries {
            self.meta
                .entry(e.video_id.clone())
                .or_insert_with(|| QueueItemMeta {
                    title: if e.title.is_empty() {
                        e.video_id.clone()
                    } else {
                        e.title.clone()
                    },
                    channel_title: e.channel_title.clone(),
                    thumbnail_url: e.thumbnail_url.clone(),
                });
        }
        fx
    }

    /// キューを開始（または既存キューを新しいスナップショット/インスタンスへ紐付け）。
    pub fn start_queue(
        &mut self,
        playlist_id: Option<i64>,
        playlist_name: String,
        items: Vec<QueueEntry>,
        index: usize,
        instance_id: u32,
    ) -> QueueEffects {
        let mut fx = self.start_queue_with_playing(
            playlist_id,
            playlist_name,
            items,
            index,
            instance_id,
            true,
        );
        if playlist_id.is_some() {
            fx.push_invalidated_add_target(playlist_id);
        }
        fx
    }

    /// 起動対象 `uid` と現在キューの整合を取ってキューを開始する。
    /// 起動待ち中に先頭項目が移動していればその位置へ追従し、削除されていれば
    /// `playing_current = false` として未再生の次項目を武装対象に含める。
    pub fn start_queue_from_launched(
        &mut self,
        key: QueueKey,
        launched_uid: i64,
        instance_id: u32,
    ) -> QueueEffects {
        let Some(cur) = self.queues.get(&key).cloned() else {
            return QueueEffects::default();
        };
        if cur.instance_id.is_some() || cur.items.is_empty() {
            return QueueEffects::default();
        }
        let (resolved_index, playing_current) =
            match cur.items.iter().position(|e| e.uid == launched_uid) {
                Some(pos) => (pos, true),
                None => (cur.index.min(cur.items.len() - 1), false),
            };
        self.start_queue_with_playing(
            cur.playlist_id,
            cur.playlist_name,
            cur.items,
            resolved_index,
            instance_id,
            playing_current,
        )
    }

    fn start_queue_with_playing(
        &mut self,
        playlist_id: Option<i64>,
        playlist_name: String,
        items: Vec<QueueEntry>,
        index: usize,
        instance_id: u32,
        playing_current: bool,
    ) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let old_detach = self
            .queues
            .get(&playlist_id)
            .and_then(|q| q.instance_id)
            .filter(|&prev_id| prev_id != instance_id);

        if let Some(q) = self.queues.get_mut(&playlist_id) {
            q.playlist_name = playlist_name;
            q.items = items;
            q.index = index;
            q.instance_id = Some(instance_id);
            q.playing_current = playing_current;
        } else {
            let mut q = QueueState::new(playlist_id, playlist_name);
            q.items = items;
            q.index = index;
            q.instance_id = Some(instance_id);
            q.playing_current = playing_current;
            self.queues.insert(playlist_id, q);
        }

        if let Some(old_id) = old_detach {
            fx.push_arm(ArmTarget::Detached {
                instance_id: old_id,
            });
        }
        self.prune_meta();
        self.persist_for_key(playlist_id, &mut fx);
        fx.push_arm(ArmTarget::Latest {
            instance_id,
            is_cycle_loop: false,
            override_video_id: None,
        });
        fx
    }

    /// キューを畳む（消費完了・インスタンス消失・全消去の共通経路）。
    pub fn discard_queue(&mut self, key: QueueKey) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let detached_id = match self.queues.get(&key) {
            Some(q) => q.instance_id,
            None => return fx,
        };
        fx.push_invalidated_add_target(key);
        if key.is_none() {
            if let Some(q) = self.queues.get_mut(&None) {
                q.instance_id = None;
                q.items.clear();
                q.index = 0;
                q.playing_current = true;
            }
            if self.selected_panel().is_none() {
                fx.selected_queue_invalidated = true;
            }
        } else {
            self.queues.remove(&key);
            if self.reconcile_selected_panel() {
                fx.selected_queue_invalidated = true;
            }
        }
        if let Some(id) = detached_id {
            fx.push_arm(ArmTarget::Detached { instance_id: id });
        }
        self.prune_meta();
        match key {
            None => fx.push_persist(self.build_temp_persist_job()),
            Some(pid) => {
                if let Some(job) = self.build_playlist_persist_job(pid, PlaylistPersistOp::Clear) {
                    fx.push_persist(job);
                }
            }
        }
        fx
    }

    /// 「連続再生を止める」（FR-20・FR-26）。一覧は残し、一時キューは先頭・プレイリストキューは位置維持。
    pub fn queue_stop(&mut self, key: QueueKey) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let Some(q) = self.queues.get_mut(&key) else {
            return fx;
        };
        let Some(id) = q.instance_id.take() else {
            return fx;
        };
        q.index = index_after_stop(q.playlist_id, q.index);
        q.playing_current = true;
        fx.push_arm(ArmTarget::Detached { instance_id: id });
        self.persist_for_key(key, &mut fx);
        fx
    }

    /// 「キューに追加」（FR-20・FR-45）。パネル選択中のキュー（消滅済みなら一時キュー）末尾へ積む。
    /// 対象キューが `MAX_QUEUE_ITEMS` に達している場合はメモリを変更せず `Err(QueueLimitError)` を返す。
    pub fn queue_add(&mut self, v: &VideoRef) -> Result<QueueEffects, QueueLimitError> {
        let key = self.selected_panel();
        self.queue_add_for_key(key, v)
    }

    /// 解決済みの対象キュー `target_key` へ追加する。
    /// プレイリストキュー `Some(pid)` がすでに消滅している場合は一時キューへ逆流させず `Ok(None)` を返す。
    pub fn queue_add_to_target(
        &mut self,
        target_key: QueueKey,
        v: &VideoRef,
    ) -> Result<Option<QueueEffects>, QueueLimitError> {
        if target_key.is_some() && !self.queues.contains_key(&target_key) {
            return Ok(None);
        }
        self.queue_add_for_key(target_key, v).map(Some)
    }

    fn queue_add_for_key(
        &mut self,
        key: QueueKey,
        v: &VideoRef,
    ) -> Result<QueueEffects, QueueLimitError> {
        let cur_len = self
            .queues
            .get(&key)
            .unwrap_or_else(|| self.temp_queue())
            .items
            .len();
        if cur_len >= MAX_QUEUE_ITEMS {
            return Err(QueueLimitError);
        }
        let mut fx = self.remember_meta(v);
        let entry = self.new_entry(&v.video_id);
        let target_key = if self.queues.contains_key(&key) {
            key
        } else {
            None
        };
        let running_instance = {
            let q = self.queues.entry(target_key).or_insert_with(|| {
                tracing::warn!(
                    ?target_key,
                    "一時キューエントリが欠落していたため再生成します"
                );
                QueueState::new(target_key, "")
            });
            q.items.push(entry);
            q.instance_id
        };
        // 一時キュー追加時のみ remember_meta の SaveTemp を最終状態の 1 件へまとめる。
        // プレイリストキュー追加時は一時キュー側フォールバック補完の SaveTemp を落とさない。
        if key.is_none() {
            fx.persist_jobs.clear();
        }
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        Ok(fx)
    }

    /// 「次に再生」（FR-20）。一時キュー実行中は現在項目の直後、未実行は先頭へ挿入する。
    /// 一時キューが `MAX_QUEUE_ITEMS` に達している場合はメモリを変更せず `Err(QueueLimitError)` を返す。
    pub fn queue_play_next(&mut self, v: &VideoRef) -> Result<QueueEffects, QueueLimitError> {
        if self.temp_queue().items.len() >= MAX_QUEUE_ITEMS {
            return Err(QueueLimitError);
        }
        let mut fx = self.remember_meta(v);
        let entry = self.new_entry(&v.video_id);
        let running_instance = {
            let q = self.queues.entry(None).or_insert_with(|| {
                tracing::warn!("一時キューエントリが欠落していたため再生成します");
                QueueState::new(None, "")
            });
            let at = if q.instance_id.is_none() {
                0
            } else {
                (q.index + 1).min(q.items.len())
            };
            q.items.insert(at, entry);
            q.instance_id
        };
        fx.persist_jobs.clear();
        self.persist_for_key(None, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        Ok(fx)
    }

    /// 項目の個別削除（FR-20）。
    pub fn queue_remove_at(&mut self, key: QueueKey, i: usize) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let running_instance = {
            let Some(q) = self.queues.get_mut(&key) else {
                return fx;
            };
            if i >= q.items.len() {
                return fx;
            }
            q.items.remove(i);
            let new_len = q.items.len();
            q.playing_current = head_playing_after_remove(q.playing_current, q.index, i, new_len);
            q.index = index_after_remove(q.index, i, new_len);
            q.instance_id
        };
        self.prune_meta();
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        fx
    }

    /// 項目の移動（`from` を `to` へ移動）。
    pub fn queue_move(&mut self, key: QueueKey, from: usize, to: usize) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let running_instance = {
            let Some(q) = self.queues.get_mut(&key) else {
                return fx;
            };
            if from == to || from >= q.items.len() {
                return fx;
            }
            let to2 = to.min(q.items.len() - 1);
            if from == to2 {
                return fx;
            }
            let item = q.items.remove(from);
            q.items.insert(to2, item);
            q.index = index_after_move(q.index, from, to2);
            q.instance_id
        };
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        fx
    }

    /// 「残りをシャッフル」（FR-46）。
    pub fn queue_shuffle_rest<F>(&mut self, key: QueueKey, rand: F) -> QueueEffects
    where
        F: FnMut() -> f64,
    {
        let mut fx = QueueEffects::default();
        let running_instance = {
            let Some(q) = self.queues.get_mut(&key) else {
                return fx;
            };
            q.items = shuffle_tail(&q.items, q.index, rand);
            q.instance_id
        };
        self.persist_for_key(key, &mut fx);
        if let Some(id) = running_instance {
            fx.push_arm(ArmTarget::Latest {
                instance_id: id,
                is_cycle_loop: false,
                override_video_id: None,
            });
        }
        fx
    }

    /// 「プレイリストとして保存」へ渡す `VideoRef` 列を生成する。
    pub fn save_items_for(&self, key: QueueKey) -> Option<Vec<VideoRef>> {
        let q = self.queues.get(&key)?;
        if q.items.is_empty() {
            return None;
        }
        Some(save_items_of(&q.items, |vid| self.meta_of(vid)))
    }

    /// `player://ended` イベントのハンドリング。
    pub fn on_player_ended(&mut self, ev: &PlayerEnded) -> QueueEffects {
        let mut fx = QueueEffects::default();
        self.armed_seqs.insert(ev.instance_id, ev.armed_seq);
        let key = self.queue_key_of_instance(ev.instance_id);

        if !ev.continued {
            if let Some(k) = key {
                let outcome = self.queues.get(&k).map(|q| {
                    queue_end_outcome(q.playlist_id, &ev.reason, &q.items, q.index, &ev.video_id)
                });
                if outcome == Some(QueueEndOutcome::Reset) {
                    if let Some(q) = self.queues.get_mut(&k) {
                        q.instance_id = None;
                        q.index = 0;
                        q.playing_current = true;
                    }
                    self.persist_for_key(k, &mut fx);
                } else {
                    let discard_fx = self.discard_queue(k);
                    // インスタンスがすでに閉じている場合は detach 武装をスキップ
                    fx.merge_discard(discard_fx, !ev.closed);
                }
            }
            if ev.closed {
                self.clear_loop(ev.instance_id);
                self.armed_seqs.remove(&ev.instance_id);
                self.rearm_pending.remove(&ev.instance_id);
            }
            return fx;
        }

        if let Some(k) = key {
            if let Some(q) = self.queues.get_mut(&k) {
                q.index = reconcile_index(&q.items, q.index, ev.continued_uid);
                if let Some(cuid) = ev.continued_uid {
                    if q.items.get(q.index).is_some_and(|item| item.uid == cuid) {
                        q.playing_current = true;
                    }
                }
            }
            self.persist_for_key(k, &mut fx);
            if self.rearm_pending.contains(&ev.instance_id) {
                fx.push_arm(ArmTarget::Latest {
                    instance_id: ev.instance_id,
                    is_cycle_loop: false,
                    override_video_id: None,
                });
            }
            return fx;
        }

        // キュー外インスタンスで未反映意図があるときだけ再適用（実際に読まれた continued_video_id を優先）
        if self.rearm_pending.contains(&ev.instance_id) {
            let vid = ev
                .continued_video_id
                .clone()
                .unwrap_or_else(|| ev.video_id.clone());
            fx.push_arm(ArmTarget::Latest {
                instance_id: ev.instance_id,
                is_cycle_loop: false,
                override_video_id: Some(vid),
            });
        }
        fx
    }

    /// `player://closed` 時の後始末。
    pub fn on_player_closed(&mut self, instance_id: u32) -> QueueEffects {
        let mut fx = QueueEffects::default();
        if let Some(key) = self.queue_key_of_instance(instance_id) {
            let discard_fx = self.discard_queue(key);
            fx.merge_discard(discard_fx, false);
        }
        self.clear_loop(instance_id);
        self.armed_seqs.remove(&instance_id);
        self.rearm_pending.remove(&instance_id);
        fx
    }

    /// `Lagged` 復帰時に生存していないインスタンス紐付けを掃除する。
    pub fn retain_live_instances(&mut self, live_ids: &HashSet<u32>) -> QueueEffects {
        let mut fx = QueueEffects::default();
        let dead_keys: Vec<QueueKey> = self
            .queues
            .iter()
            .filter_map(|(&k, q)| q.instance_id.filter(|id| !live_ids.contains(id)).map(|_| k))
            .collect();
        for key in dead_keys {
            let discard_fx = self.discard_queue(key);
            fx.merge_discard(discard_fx, false);
        }
        self.loop_modes.retain(|id, _| live_ids.contains(id));
        self.standalone_loop_entries
            .retain(|id, _| live_ids.contains(id));
        self.armed_seqs.retain(|id, _| live_ids.contains(id));
        self.rearm_pending.retain(|id| live_ids.contains(id));
        fx
    }

    // =========================================================================
    // 将来の data_import 連携用ガード（FR-94、仕様決定 DX）
    // =========================================================================

    /// データインポート開始前のガードを有効化する（呼び出し側で進行中永続化チェーンを drain する）。
    pub fn begin_import_queue_guard(&mut self) {
        self.playlist_import_suspended = true;
        self.playlist_persist_gen += 1;
        self.deferred_playlist_persists.clear();
    }

    /// データインポート終了時のガード解除。
    /// `committed == false` のときは保留分を再送出ジョブとして返す。
    pub fn end_import_queue_guard(&mut self, committed: bool) -> QueueEffects {
        let mut fx = QueueEffects::default();
        if !self.playlist_import_suspended {
            return fx;
        }
        self.playlist_import_suspended = false;
        let to_replay =
            flush_deferred_playlist_persists(&mut self.deferred_playlist_persists, committed);
        if !committed {
            let gen = self.playlist_persist_gen;
            for (playlist_id, op) in to_replay {
                fx.push_persist(PersistJob::Playlist {
                    playlist_id,
                    op,
                    gen,
                });
            }
        }
        fx
    }

    /// データインポート後のプレイリストキュー破棄・デタッチを行う（一時キューは保持）。
    /// 呼び出し側で永続化チェーンの drain 完了後に `restore_playlist_queues` を呼ぶ。
    pub fn prepare_refresh_queues(&mut self) -> QueueEffects {
        let mut fx = QueueEffects::default();
        self.playlist_persist_gen += 1;
        flush_deferred_playlist_persists(&mut self.deferred_playlist_persists, true);
        let playlist_keys: Vec<QueueKey> = self
            .queues
            .keys()
            .copied()
            .filter(Option::is_some)
            .collect();
        for key in playlist_keys {
            if let Some(q) = self.queues.remove(&key) {
                fx.push_invalidated_add_target(key);
                if let Some(id) = q.instance_id {
                    fx.push_arm(ArmTarget::Detached { instance_id: id });
                }
            }
        }
        if self.reconcile_selected_panel() {
            fx.selected_queue_invalidated = true;
        }
        self.prune_meta();
        self.playlist_import_suspended = false;
        fx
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

#[cfg(test)]
mod tests {
    use super::*;

    fn e(uid: i64, video_id: &str) -> QueueEntry {
        QueueEntry {
            uid,
            video_id: video_id.to_string(),
        }
    }

    fn es(ids: &[&str]) -> Vec<QueueEntry> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| e((i + 1) as i64, id))
            .collect()
    }

    fn vids(items: &[QueueEntry]) -> Vec<&str> {
        items.iter().map(|i| i.video_id.as_str()).collect()
    }

    fn vref(video_id: &str, title: &str) -> VideoRef {
        VideoRef {
            video_id: video_id.into(),
            title: title.into(),
            channel_id: None,
            channel_title: Some("CH".into()),
            thumbnail_url: None,
        }
    }

    fn ended_ev(
        instance_id: u32,
        video_id: &str,
        reason: &str,
        continued: bool,
        continued_uid: Option<i64>,
        armed_seq: u64,
        closed: bool,
    ) -> PlayerEnded {
        PlayerEnded {
            instance_id,
            video_id: video_id.into(),
            reason: reason.into(),
            continued,
            continued_video_id: None,
            continued_uid,
            armed_seq,
            closed,
            error_kind: None,
            error_detail: None,
        }
    }

    /// QL-01: `arm_plan_for` の 3 モードおよび `index_is_playing == false` 対応。
    #[test]
    fn ql_01_arm_plan_for_modes_and_unplayed_head() {
        let items = es(&["A", "B", "C"]);
        assert_eq!(
            arm_plan_for(LoopMode::None, &items, 0, true),
            ArmPlan {
                items: items[1..].to_vec(),
                loop_all: false
            }
        );
        assert_eq!(
            arm_plan_for(LoopMode::None, &items, 2, true),
            ArmPlan {
                items: vec![],
                loop_all: false
            }
        );
        assert_eq!(
            arm_plan_for(LoopMode::All, &items, 0, true),
            ArmPlan {
                items: vec![items[1].clone(), items[2].clone(), items[0].clone()],
                loop_all: true
            }
        );
        assert_eq!(
            arm_plan_for(LoopMode::All, &items, 2, true),
            ArmPlan {
                items: items.clone(),
                loop_all: true
            }
        );
        assert_eq!(
            arm_plan_for(LoopMode::One, &items, 1, true),
            ArmPlan {
                items: vec![items[1].clone()],
                loop_all: true
            }
        );

        // index_is_playing == false: 再生中項目削除後の未再生次項目を含める
        let ac = es(&["A", "C"]);
        assert_eq!(
            vids(&arm_plan_for(LoopMode::None, &ac, 1, false).items),
            vec!["C"]
        );
        assert_eq!(
            vids(&arm_plan_for(LoopMode::All, &ac, 1, false).items),
            vec!["C", "A"]
        );
        assert_eq!(
            vids(&arm_plan_for(LoopMode::One, &ac, 1, false).items),
            vec!["C"]
        );
    }

    /// QL-02: `reconcile_index` の `uid` 照合（同一動画連続・離散重複・削除済み uid）。
    #[test]
    fn ql_02_reconcile_index_uid_matching() {
        let dup = vec![e(11, "A"), e(12, "A"), e(13, "B")];
        assert_eq!(reconcile_index(&dup, 0, Some(12)), 1);
        assert_eq!(reconcile_index(&dup, 0, Some(11)), 0);

        let split = vec![e(11, "A"), e(12, "B"), e(13, "A")];
        assert_eq!(reconcile_index(&split, 1, Some(13)), 2);
        assert_eq!(reconcile_index(&split, 2, Some(11)), 0);

        // 削除済み uid は誤照合せず据え置き
        let remain = vec![e(12, "A")];
        assert_eq!(reconcile_index(&remain, 0, Some(11)), 0);
        assert_eq!(reconcile_index(&remain, 0, None), 0);
    }

    /// QL-03: 削除・移動・停止・シャッフル・追加先・復元位置の純粋ロジック。
    #[test]
    fn ql_03_remove_move_stop_shuffle_target_restore() {
        assert_eq!(index_after_remove(2, 0, 3), 1);
        assert_eq!(index_after_remove(1, 1, 3), 1);
        assert_eq!(index_after_remove(2, 2, 2), 1);
        assert_eq!(index_after_remove(0, 0, 0), 0);

        assert!(head_playing_after_remove(true, 1, 0, 2));
        assert!(!head_playing_after_remove(true, 1, 1, 2));
        assert!(head_playing_after_remove(true, 2, 2, 2));

        assert_eq!(index_after_move(1, 1, 3), 3);
        assert_eq!(index_after_move(2, 0, 2), 1);
        assert_eq!(index_after_move(2, 3, 0), 3);
        assert_eq!(index_after_move(2, 0, 1), 2);

        assert_eq!(index_after_stop(None, 2), 0);
        assert_eq!(index_after_stop(Some(7), 2), 2);

        assert_eq!(resolve_add_target(Some(7), true), Some(7));
        assert_eq!(resolve_add_target(Some(7), false), None);
        assert_eq!(resolve_add_target(None, true), None);

        assert_eq!(restored_index(0, 5), 0);
        assert_eq!(restored_index(3, 10), 2);
        assert_eq!(restored_index(3, -1), 0);
        assert_eq!(restored_playlist_index(1, 0), None);
        assert_eq!(restored_playlist_index(5, 3), Some(2));

        assert!(is_fallback_title("", "vidA0000001"));
        assert!(is_fallback_title("vidA0000001", "vidA0000001"));
        assert!(!is_fallback_title("Real Title", "vidA0000001"));

        // shuffle_tail は index まで順序維持
        let items = es(&["A", "B", "C", "D"]);
        let shuffled = shuffle_tail(&items, 1, || 0.0);
        assert_eq!(vids(&shuffled[..2]), vec!["A", "B"]);
        assert_eq!(vids(&shuffled[2..]), vec!["D", "C"]);
    }

    /// QL-04: `queue_end_outcome`（一時キュー常時破棄・プレイリストキューは末尾 eof のみリセット、`close_on_eof=off` 独立）。
    #[test]
    fn ql_04_queue_end_outcome_and_close_on_eof_independence() {
        let items = es(&["vidA0000001", "vidB0000002"]);
        assert_eq!(
            queue_end_outcome(None, "eof", &items, 1, "vidB0000002"),
            QueueEndOutcome::Destroy
        );
        assert_eq!(
            queue_end_outcome(Some(7), "eof", &items, 1, "vidB0000002"),
            QueueEndOutcome::Reset
        );
        // 途中項目の eof や動画不一致、stop/error は破棄
        assert_eq!(
            queue_end_outcome(Some(7), "eof", &items, 0, "vidA0000001"),
            QueueEndOutcome::Destroy
        );
        assert_eq!(
            queue_end_outcome(Some(7), "eof", &items, 1, "vidA0000001"),
            QueueEndOutcome::Destroy
        );
        assert_eq!(
            queue_end_outcome(Some(7), "stop", &items, 1, "vidB0000002"),
            QueueEndOutcome::Destroy
        );

        // close_on_eof=off (closed=false) でもプレイリストキューは Reset、観測世代は維持
        let mut store = QueueStore::new();
        store.start_queue(Some(7), "PL".into(), items, 1, 50);
        store.cycle_loop(50);
        let fx = store.on_player_ended(&ended_ev(50, "vidB0000002", "eof", false, None, 4, false));
        let q = store.queue_at(Some(7)).expect("playlist queue preserved");
        assert_eq!(q.index, 0);
        assert_eq!(q.instance_id, None);
        assert_eq!(store.armed_seq(50), 4);
        assert_eq!(store.loop_mode(50), LoopMode::All);
        assert!(fx.persist_jobs.iter().any(|j| matches!(
            j,
            PersistJob::Playlist {
                playlist_id: 7,
                op: PlaylistPersistOp::Save { current_index: 0 },
                ..
            }
        )));
    }

    /// QL-05: 単独ループの `standalone_loop_entries` 同一 uid 保持、世代ずれ再適用、`player://state` 補完。
    #[test]
    fn ql_05_standalone_loop_uid_rearm_pending_and_fallback_title() {
        let mut store = QueueStore::new();
        // キュー外で All → One に切り替えても同じ動画なら同じ uid を維持
        store.cycle_loop(10); // None -> All
        let p_all = store.latest_plan(10, Some("vidSolo0001"));
        assert_eq!(p_all.items.len(), 1);
        let uid_first = p_all.items[0].uid;

        store.cycle_loop(10); // All -> One
        let p_one = store.latest_plan(10, Some("vidSolo0001"));
        assert_eq!(p_one.items.len(), 1);
        assert_eq!(p_one.items[0].uid, uid_first);

        store.cycle_loop(10); // One -> None（破棄）
        assert_eq!(store.latest_plan(10, Some("vidSolo0001")), ArmPlan::empty());

        // 世代ずれ拒否後の即時再適用判定と次 ended での再武装
        assert!(!store.on_arm_applied(10, 0, false));
        assert!(store.is_rearm_pending(10));
        let fx = store.on_player_ended(&ended_ev(10, "vidSolo0001", "eof", true, None, 2, false));
        assert_eq!(store.armed_seq(10), 2);
        assert!(!fx.arm_targets.is_empty());
        // 観測世代が sent_seq より進んでいれば即時再送フラグ true
        assert!(store.on_arm_applied(10, 1, false));
        assert!(!store.on_arm_applied(10, 2, true));
        assert!(!store.is_rearm_pending(10));

        // 実タイトル先勝ち & フォールバック項目のみ player://state で上書き＋永続化
        store.queue_add(&vref("vidFall0001", "")).unwrap();
        assert_eq!(store.meta_of("vidFall0001").title, "vidFall0001");
        // URL 形式の仮タイトルは弾く
        let fx_url = store.on_player_media_title("vidFall0001", "https://youtube.com/watch?v=x");
        assert!(fx_url.persist_jobs.is_empty());
        assert_eq!(store.meta_of("vidFall0001").title, "vidFall0001");
        // 実タイトルで上書きされ永続化ジョブが発行される
        let fx_real = store.on_player_media_title("vidFall0001", "Real Video Title");
        assert_eq!(fx_real.persist_jobs.len(), 1);
        assert_eq!(store.meta_of("vidFall0001").title, "Real Video Title");
        // 既に実タイトルが入っている項目は上書きしない
        let fx_second = store.on_player_media_title("vidFall0001", "Another Title");
        assert!(fx_second.persist_jobs.is_empty());
        assert_eq!(store.meta_of("vidFall0001").title, "Real Video Title");
    }

    /// QL-06: `begin_import_queue_guard` / `end_import_queue_guard` / `prepare_refresh_queues`（FR-94）。
    #[test]
    fn ql_06_import_queue_guard_replay_and_discard() {
        let mut store = QueueStore::new();
        let items = es(&["vidA0000001", "vidB0000002"]);
        let uid_b = items[1].uid;
        store.start_queue(Some(7), "PL7".into(), items, 0, 101);
        let gen_before = store.playlist_persist_gen();

        store.begin_import_queue_guard();
        assert!(store.is_playlist_import_suspended());
        assert!(!store.should_persist_playlist(gen_before));

        // ガード中の継続遷移は保留され、即座の永続化ジョブは出ない
        let fx_ended = store.on_player_ended(&ended_ev(
            101,
            "vidA0000001",
            "eof",
            true,
            Some(uid_b),
            1,
            false,
        ));
        assert!(fx_ended.persist_jobs.is_empty());
        assert_eq!(store.queue_at(Some(7)).unwrap().index, 1);

        // 失敗時 (committed=false) は保留分がリプレイジョブとして返る
        let fx_replay = store.end_import_queue_guard(false);
        assert_eq!(fx_replay.persist_jobs.len(), 1);
        assert!(matches!(
            fx_replay.persist_jobs[0],
            PersistJob::Playlist {
                playlist_id: 7,
                op: PlaylistPersistOp::Save { current_index: 1 },
                ..
            }
        ));

        // 成功時の refresh_queues はプレイリストキューを破棄・デタッチし一時キューは保持する
        store.queue_add(&vref("vidTemp0001", "Temp")).unwrap();
        store.begin_import_queue_guard();
        let fx_refresh = store.prepare_refresh_queues();
        assert!(store.queue_at(Some(7)).is_none());
        assert_eq!(store.temp_queue().items.len(), 1);
        assert!(fx_refresh
            .arm_targets
            .contains(&ArmTarget::Detached { instance_id: 101 }));
    }

    /// QL-07: 起動待機中の先頭削除/移動追従・キュー外 `continued_video_id` 優先・プレイリスト追加時の `SaveTemp` 保持。
    #[test]
    fn ql_07_launch_race_continued_video_id_and_cross_queue_meta_persist() {
        // 1. 起動待機中に先頭項目が削除された場合 playing_current=false で次項目を武装する
        let mut store = QueueStore::new();
        store.queue_add(&vref("vidA0000001", "A")).unwrap();
        store.queue_add(&vref("vidB0000002", "B")).unwrap();
        let uid_a = store.temp_queue().items[0].uid;
        store.queue_remove_at(None, 0);
        store.start_queue_from_launched(None, uid_a, 77);
        let q = store.temp_queue();
        assert!(!q.playing_current);
        let plan = store.latest_plan(77, Some("vidA0000001"));
        assert_eq!(vids(&plan.items), vec!["vidB0000002"]);

        // 2. キュー外 rearm_pending は continued_video_id を override_video_id として運ぶ
        store.discard_queue(None);
        store.cycle_loop(88);
        assert!(!store.on_arm_applied(88, 0, false));
        let mut ev = ended_ev(88, "vidOld00001", "eof", true, None, 1, false);
        ev.continued_video_id = Some("vidNew00002".into());
        let fx_standalone = store.on_player_ended(&ev);
        assert_eq!(
            fx_standalone.arm_targets,
            vec![ArmTarget::Latest {
                instance_id: 88,
                is_cycle_loop: false,
                override_video_id: Some("vidNew00002".into()),
            }]
        );

        // 3. 一時キューにフォールバック項目がある状態でプレイリストキューへ実タイトル付き同動画を追加しても SaveTemp が落ちない
        store.queue_add(&vref("vidMeta0001", "")).unwrap();
        store.start_queue(Some(9), "PL9".into(), es(&["vidOther001"]), 0, 99);
        store.panel_selected = Some(9);
        let fx_pl_add = store
            .queue_add(&vref("vidMeta0001", "Resolved Title"))
            .unwrap();
        assert!(fx_pl_add
            .persist_jobs
            .iter()
            .any(|j| matches!(j, PersistJob::SaveTemp { .. })));
        assert!(fx_pl_add
            .persist_jobs
            .iter()
            .any(|j| matches!(j, PersistJob::Playlist { playlist_id: 9, .. })));
    }

    /// QL-08: `MAX_QUEUE_ITEMS`（1,000 件）境界で `queue_add` / `queue_play_next` が拒否されメモリ状態が変化しない。
    #[test]
    fn ql_08_max_queue_items_limit_prevents_memory_db_divergence() {
        let mut store = QueueStore::new();
        for i in 0..MAX_QUEUE_ITEMS {
            let vid = format!("vid{i:08}");
            assert!(store.queue_add(&vref(&vid, "T")).is_ok());
        }
        assert_eq!(store.temp_queue().items.len(), MAX_QUEUE_ITEMS);
        assert_eq!(
            store.queue_add(&vref("vidOverflow", "Over")),
            Err(QueueLimitError)
        );
        assert_eq!(
            store.queue_play_next(&vref("vidOverflow", "Over")),
            Err(QueueLimitError)
        );
        assert_eq!(store.temp_queue().items.len(), MAX_QUEUE_ITEMS);
        // 上限超過で拒否された動画のメタはメモリへ残らない
        assert_eq!(store.meta_of("vidOverflow").title, "vidOverflow");
    }

    /// QL-09: `remember_meta_if_present` はキューから削除・全消去済みの動画へ孤立メタを再挿入しない。
    #[test]
    fn ql_09_remember_meta_if_present_skips_removed_and_updates_present() {
        let mut store = QueueStore::new();
        store.queue_add(&vref("vidKeep0001", "")).unwrap();
        store.queue_add(&vref("vidDrop0002", "")).unwrap();
        store.queue_remove_at(None, 1);

        // 削除済み動画への遅延解決は孤立メタを入れず永続化ジョブも出さない
        let fx_drop = store.remember_meta_if_present(&vref("vidDrop0002", "Late Title"));
        assert!(fx_drop.persist_jobs.is_empty());
        assert_eq!(store.meta_of("vidDrop0002").title, "vidDrop0002");

        // 残存フォールバック動画への遅延解決はタイトルを更新し SaveTemp を発行する
        let fx_keep = store.remember_meta_if_present(&vref("vidKeep0001", "Resolved Keep"));
        assert_eq!(fx_keep.persist_jobs.len(), 1);
        assert_eq!(store.meta_of("vidKeep0001").title, "Resolved Keep");
    }

    /// QL-10: `is_playlist_playing_at` は先頭再生中項目削除後の `playing_current == false` で次項目を再生中と誤判定しない。
    #[test]
    fn ql_10_is_playlist_playing_at_respects_playing_current() {
        let mut store = QueueStore::new();
        let e1 = store.new_entry("vidPl000001");
        let e2 = store.new_entry("vidPl000002");
        store.start_queue(Some(42), "Mix".to_string(), vec![e1, e2], 0, 7);

        assert!(store.is_playlist_playing_at(42, "vidPl000001"));
        assert!(!store.is_playlist_playing_at(42, "vidPl000002"));

        // 再生中の先頭項目を削除すると `playing_current` が false になり、
        // 新たに先頭となった次項目（未再生）は再生中扱いにならない
        store.queue_remove_at(Some(42), 0);
        assert!(!store.is_playlist_playing_at(42, "vidPl000001"));
        assert!(!store.is_playlist_playing_at(42, "vidPl000002"));
    }

    /// QL-11: 一時キュー非空の状態で選択中プレイリストキューが消滅しても `selected_queue_invalidated` が立つ。
    #[test]
    fn ql_11_discard_and_refresh_mark_selected_queue_invalidated_even_when_temp_non_empty() {
        let mut store = QueueStore::new();
        store.queue_add(&vref("vidTemp0001", "Temp")).unwrap();

        // プレイリストキュー 10 と 20 を登録し、10 を選択中とする
        let e10 = store.new_entry("vidPl100001");
        store.start_queue(Some(10), "PL10".to_string(), vec![e10], 0, 1);
        let e20 = store.new_entry("vidPl200001");
        store.start_queue(Some(20), "PL20".to_string(), vec![e20], 0, 2);
        store.panel_selected = Some(10);

        // 別キュー 20 の破棄では選択中 10 は影響しない
        let fx_other = store.discard_queue(Some(20));
        assert!(!fx_other.selected_queue_invalidated);
        assert_eq!(store.panel_selected, Some(10));

        // 選択中 10 の破棄では一時キュー非空のまま None へフォールバックし、invalidated=true となる
        let fx_sel = store.discard_queue(Some(10));
        assert!(fx_sel.selected_queue_invalidated);
        assert_eq!(store.panel_selected, None);
        assert!(!store.temp_queue().items.is_empty());

        // prepare_refresh_queues でも選択中プレイリストキュー消滅時に invalidated=true となる
        let e30 = store.new_entry("vidPl300001");
        store.start_queue(Some(30), "PL30".to_string(), vec![e30], 0, 3);
        store.panel_selected = Some(30);
        let fx_refresh = store.prepare_refresh_queues();
        assert!(fx_refresh.selected_queue_invalidated);
        assert_eq!(store.panel_selected, None);

        // on_player_ended（Destroy 分岐: error/途中終了）でも一時キュー非空のまま選択中プレイリスト消滅時に伝播する
        let e40 = store.new_entry("vidPl400001");
        store.start_queue(Some(40), "PL40".to_string(), vec![e40], 0, 40);
        store.panel_selected = Some(40);
        let fx_ended =
            store.on_player_ended(&ended_ev(40, "vidPl400001", "error", false, None, 0, true));
        assert!(fx_ended.selected_queue_invalidated);
        assert_eq!(store.panel_selected, None);

        // on_player_closed でも選択中プレイリスト消滅時に伝播する
        let e50 = store.new_entry("vidPl500001");
        store.start_queue(Some(50), "PL50".to_string(), vec![e50], 0, 50);
        store.panel_selected = Some(50);
        let fx_closed = store.on_player_closed(50);
        assert!(fx_closed.selected_queue_invalidated);
        assert_eq!(store.panel_selected, None);

        // on_arm_error（プレイヤー喪失）でも選択中プレイリスト消滅時に伝播する
        let e60 = store.new_entry("vidPl600001");
        store.start_queue(Some(60), "PL60".to_string(), vec![e60], 0, 60);
        store.panel_selected = Some(60);
        let fx_arm_err = store.on_arm_error(60, false);
        assert!(fx_arm_err.selected_queue_invalidated);
        assert_eq!(store.panel_selected, None);

        // retain_live_instances でも選択中プレイリスト消滅時に伝播する
        let e70 = store.new_entry("vidPl700001");
        store.start_queue(Some(70), "PL70".to_string(), vec![e70], 0, 70);
        store.panel_selected = Some(70);
        let fx_retain = store.retain_live_instances(&std::collections::HashSet::new());
        assert!(fx_retain.selected_queue_invalidated);
        assert_eq!(store.panel_selected, None);
    }

    /// QL-12: `SavePlaylistInputState` は旧保存完了が後続セッションの open/busy/入力を破壊しない。
    #[test]
    fn ql_12_save_playlist_input_state_guards_stale_completion() {
        let mut st = SavePlaylistInputState::default();
        assert!(st.open(Some(10)));
        // 開いた対象キューと異なるキーでの保存開始は拒否される
        assert_eq!(st.begin_save(None), None);
        assert!(!st.busy);
        let (k1, g1) = st.begin_save(Some(10)).unwrap();
        assert!(st.busy);
        // 保存中は二重保存および再オープンを抑止
        assert_eq!(st.begin_save(Some(10)), None);
        assert!(!st.open(None));

        // パネル閉鎖・対象消滅等でリセットすると世代が進み busy も解除される
        st.close();
        assert!(!st.open);
        assert!(!st.busy);
        assert_ne!(st.session_gen, g1);

        // 別キュー（None）で再オープンし新規保存を開始
        assert!(st.open(None));
        let (k2, g2) = st.begin_save(None).unwrap();
        assert_ne!(g2, g1);

        // 旧セッション（k1, g1）の完了が遅れて届いても新セッションを壊さない
        assert!(!st.finish_save(k1, g1, true));
        assert!(st.open);
        assert!(st.busy);
        assert_eq!(st.target_key, Some(k2));

        // 現行セッションの失敗完了では busy のみ解除し入力欄は維持（false）
        assert!(!st.finish_save(k2, g2, false));
        assert!(st.open);
        assert!(!st.busy);

        // 再送信後の成功完了で open=false・busy=false・世代加算・クリア要（true）
        let (k3, g3) = st.begin_save(None).unwrap();
        assert!(st.finish_save(k3, g3, true));
        assert!(!st.open);
        assert!(!st.busy);
        assert_ne!(st.session_gen, g3);
    }

    /// QL-13: `should_emit_player_ended_toast` は仕様決定 AA（ループ継続時のみ抑止）と一致する。
    #[test]
    fn ql_13_should_emit_player_ended_toast_matches_spec_aa() {
        let mut cont_ev = ended_ev(1, "vidA0000001", "eof", true, Some(2), 1, false);
        cont_ev.continued_video_id = Some("vidB0000002".into());
        let term_ev = ended_ev(1, "vidA0000001", "eof", false, None, 1, true);
        let err_ev = ended_ev(1, "vidA0000001", "error", false, None, 1, true);
        let empty_ev = ended_ev(1, "vidA0000001", "", false, None, 1, true);

        // ループなし連続再生の次動画進行では通知する
        assert!(should_emit_player_ended_toast(&cont_ev, LoopMode::None));
        // ループあり（全体 / 1 項目）の継続遷移のみ抑止する
        assert!(!should_emit_player_ended_toast(&cont_ev, LoopMode::All));
        assert!(!should_emit_player_ended_toast(&cont_ev, LoopMode::One));
        // 末端終了（continued=false）はループ設定にかかわらず通知する
        assert!(should_emit_player_ended_toast(&term_ev, LoopMode::None));
        assert!(should_emit_player_ended_toast(&term_ev, LoopMode::All));
        // error および空理由は通常終了トーストの対象外
        assert!(!should_emit_player_ended_toast(&err_ev, LoopMode::None));
        assert!(!should_emit_player_ended_toast(&empty_ev, LoopMode::None));
    }

    /// QL-14: キュー単位のクリア世代管理により無関係キューの保留を維持し、プレイリストクリア後の逆流を防ぐ。
    #[test]
    fn ql_14_per_queue_clear_gen_prevents_cross_invalidation_and_backflow() {
        let mut store = QueueStore::new();
        let e10 = store.new_entry("vidPl100001");
        store.start_queue(Some(10), "PL10".to_string(), vec![e10], 0, 1);
        store.panel_selected = Some(10);

        let mut pending: VecDeque<PendingQueueAdd> = VecDeque::new();
        let mut clear_gens: HashMap<QueueKey, u64> = HashMap::new();

        // 一時キューとプレイリスト 10 向け追加がそれぞれ積まれた状態
        pending.push_back(PendingQueueAdd {
            video_id: "vidTemp0001".into(),
            target_key: None,
            clear_gen: queue_clear_gen_for(&clear_gens, None),
        });
        pending.push_back(PendingQueueAdd {
            video_id: "vidPl100002".into(),
            target_key: Some(10),
            clear_gen: queue_clear_gen_for(&clear_gens, Some(10)),
        });

        // プレイリスト 10 のクリアで Some(10) のみ失効し、一時キュー (None) 向け保留は残る
        invalidate_pending_queue_adds(&mut pending, &mut clear_gens, Some(10));
        assert_eq!(pending.len(), 1);
        let popped = pop_valid_pending_queue_add(&mut pending, &clear_gens).unwrap();
        assert_eq!(popped.video_id, "vidTemp0001");
        assert_eq!(popped.target_key, None);
        assert!(is_pending_queue_add_current(
            &clear_gens,
            popped.target_key,
            popped.clear_gen
        ));

        // 飛行中だった Some(10) 向け項目は旧世代のままなので失効判定される
        assert!(!is_pending_queue_add_current(&clear_gens, Some(10), 0));

        // プレイリスト 10 を閉じて一時キューへフォールバックした後でも、
        // 消滅済み Some(10) 宛の queue_add_to_target は一時キューへ逆流しない
        let fx = store.discard_queue(Some(10));
        assert!(fx.selected_queue_invalidated);
        assert_eq!(store.selected_queue_key(), None);
        let res = store
            .queue_add_to_target(Some(10), &vref("vidStalePl1", "Stale"))
            .unwrap();
        assert!(res.is_none());
        assert!(store.temp_queue().items.is_empty());

        // 一方、一時キュー宛 (None) の遅延完了は、現在選択タブにかかわらず一時キューへ追加される
        let fx_temp = store
            .queue_add_to_target(None, &vref("vidTemp0001", "Temp"))
            .unwrap();
        assert!(fx_temp.is_some());
        assert_eq!(store.temp_queue().items.len(), 1);
        assert_eq!(store.temp_queue().items[0].video_id, "vidTemp0001");
    }

    /// QL-15: `qp-clear` 以外の破棄・プレイリスト再開始・インポート再構築でも対象キューのクリア世代が進み旧保留追加が混入しない。
    #[test]
    fn ql_15_discard_restart_and_refresh_invalidate_pending_adds() {
        let mut store = QueueStore::new();
        let mut pending: VecDeque<PendingQueueAdd> = VecDeque::new();
        let mut clear_gens: HashMap<QueueKey, u64> = HashMap::new();

        // 1. 一時キュー (None) が on_player_closed で畳まれた場合、進行中保留追加は失効する
        let _ = store.queue_add(&vref("vidTempOld0", "Temp0")).unwrap();
        let _ = store.start_queue_from_launched(None, store.temp_queue().items[0].uid, 1);
        let gen_temp_before = queue_clear_gen_for(&clear_gens, None);
        pending.push_back(PendingQueueAdd {
            video_id: "vidStaleTemp".into(),
            target_key: None,
            clear_gen: gen_temp_before,
        });
        let fx_closed = store.on_player_closed(1);
        assert_eq!(fx_closed.invalidated_add_targets, vec![None]);
        apply_invalidated_add_targets(&fx_closed, &mut pending, &mut clear_gens);
        assert!(pending.is_empty());
        assert!(!is_pending_queue_add_current(
            &clear_gens,
            None,
            gen_temp_before
        ));

        // 2. プレイリストキュー Some(10) を閉じ、同一 Some(10) を再開しても旧保留追加は通過しない
        let e10 = store.new_entry("vidPl100001");
        let _ = store.start_queue(Some(10), "PL10".into(), vec![e10], 0, 2);
        let gen_pl_before = queue_clear_gen_for(&clear_gens, Some(10));
        let fx_disc_pl = store.discard_queue(Some(10));
        assert_eq!(fx_disc_pl.invalidated_add_targets, vec![Some(10)]);
        apply_invalidated_add_targets(&fx_disc_pl, &mut pending, &mut clear_gens);
        let e10_new = store.new_entry("vidPl100002");
        let fx_restart = store.start_queue(Some(10), "PL10".into(), vec![e10_new], 0, 3);
        assert_eq!(fx_restart.invalidated_add_targets, vec![Some(10)]);
        apply_invalidated_add_targets(&fx_restart, &mut pending, &mut clear_gens);
        assert!(!is_pending_queue_add_current(
            &clear_gens,
            Some(10),
            gen_pl_before
        ));

        // 3. start_queue_from_launched は既存キュー維持のため保留追加を失効させない
        let _ = store.queue_stop(Some(10));
        let uid10 = store.queues.get(&Some(10)).unwrap().items[0].uid;
        let gen_launched = queue_clear_gen_for(&clear_gens, Some(10));
        let fx_launched = store.start_queue_from_launched(Some(10), uid10, 4);
        assert!(fx_launched.invalidated_add_targets.is_empty());
        apply_invalidated_add_targets(&fx_launched, &mut pending, &mut clear_gens);
        assert!(is_pending_queue_add_current(
            &clear_gens,
            Some(10),
            gen_launched
        ));

        // 4. data_import 後の prepare_refresh_queues でも全プレイリストキューのクリア世代が進む
        let fx_refresh = store.prepare_refresh_queues();
        assert_eq!(fx_refresh.invalidated_add_targets, vec![Some(10)]);
        apply_invalidated_add_targets(&fx_refresh, &mut pending, &mut clear_gens);
        assert!(!is_pending_queue_add_current(
            &clear_gens,
            Some(10),
            gen_launched
        ));
    }

    #[test]
    fn panel_selected_encapsulation_validates_and_reconciles() {
        let mut store = QueueStore::new();
        assert_eq!(store.selected_panel(), None);
        assert!(!store.reconcile_selected_panel());

        // 存在しないキューキーを指定しても一時キュー None へ正規化される
        assert_eq!(store.set_selected_panel(Some(99)), None);
        assert_eq!(store.selected_panel(), None);

        // 実在するプレイリストキューを作成すれば選択でき、selected_queue_key とも一致する
        let entry = store.new_entry("vidEncap001");
        let _ = store.start_queue(Some(42), "PL42".into(), vec![entry], 0, 1);
        assert_eq!(store.set_selected_panel(Some(42)), Some(42));
        assert_eq!(store.selected_panel(), Some(42));
        assert_eq!(store.selected_queue_key(), Some(42));
        assert!(!store.reconcile_selected_panel());

        // 内部的にキューが消滅した場合は selected_panel() が None を返し、
        // reconcile_selected_panel() が true を返して内部状態も修復する
        store.queues.remove(&Some(42));
        assert_eq!(store.selected_panel(), None);
        assert!(store.reconcile_selected_panel());
        assert!(!store.reconcile_selected_panel());
    }

    /// GPUI-OPT-04 回帰: 非 `NavTab::Play` タブで統合 `QueuePanel` 開口中に
    /// `on_player_media_title` がフォールバックタイトルを実タイトルへ補完したときは
    /// 再描画通知フラグ `true` を返し、パネル閉鎖・他サイドタブ・既補完時は `false` を返す。
    #[test]
    fn gpui_opt_04_queue_panel_title_enrichment_notifies_off_play_tab() {
        let mut store = QueueStore::new();
        let _ = store.remember_meta(&VideoRef {
            video_id: "dQw4w9WgXcQ".to_string(),
            title: "dQw4w9WgXcQ".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });

        // 1) パネル閉鎖中は補完が起きてもシェル再描画不要
        store.panel_open = false;
        let (_fx, notify) =
            apply_player_media_title_to_queue(&mut store, "dQw4w9WgXcQ", "Real Title 1");
        assert!(!notify);
        assert_eq!(store.meta_of("dQw4w9WgXcQ").title, "Real Title 1");

        // 2) パネル開口かつキュー一覧表示中にフォールバック項目が実タイトル補完されたら通知必須
        let _ = store.remember_meta(&VideoRef {
            video_id: "aqz-KE-bpKQ".to_string(),
            title: "aqz-KE-bpKQ".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
        store.panel_open = true;
        store.panel_side_tab = None;
        let (_fx, notify) =
            apply_player_media_title_to_queue(&mut store, "aqz-KE-bpKQ", "Big Buck Bunny");
        assert!(notify);
        assert_eq!(store.meta_of("aqz-KE-bpKQ").title, "Big Buck Bunny");

        // 3) 既に実タイトル補完済みの 2 回目以降は再描画不要
        let (_fx, notify_again) =
            apply_player_media_title_to_queue(&mut store, "aqz-KE-bpKQ", "Big Buck Bunny");
        assert!(!notify_again);

        // 4) 他サイドタブ表示中（キュー一覧非表示）は再描画不要
        let _ = store.remember_meta(&VideoRef {
            video_id: "LXb3EKWsInQ".to_string(),
            title: "LXb3EKWsInQ".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
        store.panel_side_tab = Some(QueuePanelSideTab::Waits);
        let (_fx, notify_other_tab) =
            apply_player_media_title_to_queue(&mut store, "LXb3EKWsInQ", "Costa Rica 4K");
        assert!(!notify_other_tab);
    }

    /// QL-16: `SavePlaylistInputState::should_close_after_effects` の全 5 分岐（未展開・維持・無効化・対象不一致・空化）。
    #[test]
    fn ql_16_save_playlist_should_close_after_effects_branches() {
        let mut st = SavePlaylistInputState::default();

        // 1) 未展開ならどの条件が立っても閉鎖判定しない
        assert!(!st.should_close_after_effects(None, false, true));
        assert!(!st.should_close_after_effects(None, true, false));
        assert!(!st.should_close_after_effects(Some(7), true, false));

        // 2) 展開中・対象一致・無効化なし・項目ありは維持（false）
        assert!(st.open(Some(7)));
        assert!(!st.should_close_after_effects(Some(7), false, true));

        // 3) 選択キュー無効化なら閉鎖（true）
        assert!(st.should_close_after_effects(Some(7), true, true));

        // 4) 対象キュー不一致（別キュー切替／target_key 未設定）なら閉鎖（true）
        assert!(st.should_close_after_effects(None, false, true));
        assert!(st.should_close_after_effects(Some(9), false, true));

        // 5) 対象キュー空化（または消滅）なら閉鎖（true）
        assert!(st.should_close_after_effects(Some(7), false, false));

        // open == true でも target_key == None のときは不一致として閉鎖（true）
        st.target_key = None;
        assert!(st.should_close_after_effects(None, false, true));
    }

    /// QL-SMTC: SMTC の `(can_next, can_previous)` と `Next`/`Previous` 純粋ステップ（Issue #514）。
    #[test]
    fn ql_smtc_nav_availability_and_step_targets() {
        let mut store = QueueStore::new();
        // 単発再生（キュー非所属）
        assert_eq!(store.smtc_nav_availability(99), (false, false));
        assert!(store
            .smtc_step_target(99, MediaTransportAction::Next)
            .is_none());
        assert!(store
            .smtc_step_target(99, MediaTransportAction::Previous)
            .is_none());

        // 1 件キュー（LoopMode::All でもラップ遷移しない）
        let single = vec![store.new_entry("v1")];
        let _ = store.start_queue(None, String::new(), single, 0, 1);
        assert_eq!(store.smtc_nav_availability(1), (false, false));
        let _ = store.cycle_loop(1); // All
        assert_eq!(store.loop_mode(1), LoopMode::All);
        assert_eq!(store.smtc_nav_availability(1), (false, false));
        assert!(store
            .smtc_step_target(1, MediaTransportAction::Next)
            .is_none());

        // 3 件キュー（LoopMode::None）: 先頭・中央・末尾
        let e1 = store.new_entry("a");
        let e2 = store.new_entry("b");
        let e3 = store.new_entry("c");
        let (u1, u2, u3) = (e1.uid, e2.uid, e3.uid);
        let _ = store.start_queue(Some(7), "PL".into(), vec![e1, e2, e3], 0, 2);
        assert_eq!(store.smtc_nav_availability(2), (true, false));
        assert!(store
            .smtc_step_target(2, MediaTransportAction::Previous)
            .is_none());
        let step_next = store
            .smtc_step_target(2, MediaTransportAction::Next)
            .unwrap();
        assert_eq!(
            (
                step_next.target_index,
                step_next.target_uid,
                step_next.target_video_id.as_str()
            ),
            (1, u2, "b")
        );

        let fx = store.apply_smtc_step_switched(Some(7), 2, u2, "b");
        assert!(!fx.persist_jobs.is_empty());
        assert_eq!(
            fx.arm_targets,
            vec![ArmTarget::Latest {
                instance_id: 2,
                is_cycle_loop: false,
                override_video_id: Some("b".to_string()),
            }]
        );
        assert_eq!(store.smtc_nav_availability(2), (true, true));
        let step_prev = store
            .smtc_step_target(2, MediaTransportAction::Previous)
            .unwrap();
        assert_eq!(
            (
                step_prev.target_index,
                step_prev.target_uid,
                step_prev.target_video_id.as_str()
            ),
            (0, u1, "a")
        );

        let _ = store.apply_smtc_step_switched(Some(7), 2, u3, "c");
        assert_eq!(store.smtc_nav_availability(2), (false, true));
        assert!(store
            .smtc_step_target(2, MediaTransportAction::Next)
            .is_none());

        // LoopMode::All で 2 件以上なら両方向ラップ可
        let _ = store.cycle_loop(2); // All
        assert_eq!(store.loop_mode(2), LoopMode::All);
        assert_eq!(store.smtc_nav_availability(2), (true, true));
        let wrap_next = store
            .smtc_step_target(2, MediaTransportAction::Next)
            .unwrap();
        assert_eq!((wrap_next.target_index, wrap_next.target_uid), (0, u1));
        let _ = store.apply_smtc_step_switched(Some(7), 2, u1, "a");
        let wrap_prev = store
            .smtc_step_target(2, MediaTransportAction::Previous)
            .unwrap();
        assert_eq!((wrap_prev.target_index, wrap_prev.target_uid), (2, u3));

        // LoopMode::One でも手動の SMTC Next/Previous は隣接項目へ遷移可（端では無効、1 件キューも不可）
        let _ = store.cycle_loop(1); // One
        assert_eq!(store.loop_mode(1), LoopMode::One);
        assert_eq!(store.smtc_nav_availability(1), (false, false));
        assert!(store
            .smtc_step_target(1, MediaTransportAction::Next)
            .is_none());
        assert!(store
            .smtc_step_target(1, MediaTransportAction::Previous)
            .is_none());

        let _ = store.cycle_loop(2); // One（現在位置は u1 / index 0）
        assert_eq!(store.loop_mode(2), LoopMode::One);
        assert_eq!(store.smtc_nav_availability(2), (true, false));
        assert!(store
            .smtc_step_target(2, MediaTransportAction::Previous)
            .is_none());
        let one_next = store
            .smtc_step_target(2, MediaTransportAction::Next)
            .unwrap();
        assert_eq!((one_next.target_index, one_next.target_uid), (1, u2));
        let _ = store.apply_smtc_step_switched(Some(7), 2, u2, "b");
        assert_eq!(store.loop_mode(2), LoopMode::One);
        assert_eq!(store.smtc_nav_availability(2), (true, true));
        let one_prev = store
            .smtc_step_target(2, MediaTransportAction::Previous)
            .unwrap();
        assert_eq!((one_prev.target_index, one_prev.target_uid), (0, u1));
        let one_mid_next = store
            .smtc_step_target(2, MediaTransportAction::Next)
            .unwrap();
        assert_eq!(
            (one_mid_next.target_index, one_mid_next.target_uid),
            (2, u3)
        );
        let _ = store.apply_smtc_step_switched(Some(7), 2, u3, "c");
        assert_eq!(store.loop_mode(2), LoopMode::One);
        assert_eq!(store.smtc_nav_availability(2), (false, true));
        assert!(store
            .smtc_step_target(2, MediaTransportAction::Next)
            .is_none());

        // 再生中項目削除直後（playing_current == false）は index 自身を Next 対象とする
        assert_eq!(
            smtc_nav_availability_for(2, 1, LoopMode::None, false),
            (true, true)
        );
        assert_eq!(
            smtc_step_target_index(2, 1, LoopMode::None, false, MediaTransportAction::Next),
            Some(1)
        );
    }

    /// Q-TITLE-01: `meta_ref` と `title_of` がゼロクローン参照を返し、未登録時は `None` / `video_id` を返す。
    #[test]
    fn q_title_01_meta_ref_and_title_of_zero_clone_fallback() {
        let mut store = QueueStore::new();
        // 未登録 ID
        assert!(store.meta_ref("unknownVid1").is_none());
        let missing_id = "unknownVid1";
        let fallback_title = store.title_of(missing_id);
        assert_eq!(fallback_title, missing_id);
        assert_eq!(fallback_title.as_ptr(), missing_id.as_ptr());

        // 登録済み ID は内部 HashMap の値への直接参照を返す
        let _ = store.remember_meta(&VideoRef {
            video_id: "dQw4w9WgXcQ".to_string(),
            title: "Never Gonna Give You Up".to_string(),
            channel_id: Some("UC1".to_string()),
            channel_title: Some("Rick".to_string()),
            thumbnail_url: Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg".to_string()),
        });
        let meta_ptr = store.meta.get("dQw4w9WgXcQ").unwrap() as *const QueueItemMeta;
        let ref_meta = store.meta_ref("dQw4w9WgXcQ").expect("registered meta");
        assert_eq!(ref_meta as *const QueueItemMeta, meta_ptr);
        assert_eq!(
            store.title_of("dQw4w9WgXcQ").as_ptr(),
            ref_meta.title.as_ptr()
        );
        assert_eq!(ref_meta.channel_title.as_deref(), Some("Rick"));
    }

    /// Q-TITLE-02: `on_player_media_title_checked` が無効タイトル・未登録・フォールバック補完・
    /// 同一タイトル・既補完済みで正しい `(QueueEffects, changed)` を返す。
    #[test]
    fn q_title_02_on_player_media_title_checked_transitions() {
        let mut store = QueueStore::new();
        // 未登録 ID は副作用・変化なし
        let (fx_missing, changed_missing) =
            store.on_player_media_title_checked("missingVid1", "Some Title");
        assert!(fx_missing.persist_jobs.is_empty());
        assert!(!changed_missing);

        // 一時キューにフォールバック項目を投入
        let vid = "vidCheck001";
        let _ = store.queue_add(&VideoRef {
            video_id: vid.to_string(),
            title: vid.to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });

        // URL や空白のみの media_title は無視される
        let (fx_url, changed_url) =
            store.on_player_media_title_checked(vid, "https://example.com/watch?v=1");
        assert!(fx_url.persist_jobs.is_empty());
        assert!(!changed_url);
        assert_eq!(store.title_of(vid), vid);

        // サニタイズ後タイトルが現行フォールバック値（video_id）と同一なら変化なし（false）
        let (_fx_same_fb, changed_same_fb) = store.on_player_media_title_checked(vid, vid);
        assert!(!changed_same_fb);
        assert_eq!(store.title_of(vid), vid);

        // フォールバックから実タイトルへの初回更新のみ changed == true かつ永続化ジョブ発行
        let (fx_real, changed_real) = store.on_player_media_title_checked(vid, "Resolved Title");
        assert!(!fx_real.persist_jobs.is_empty());
        assert!(changed_real);
        assert_eq!(store.title_of(vid), "Resolved Title");

        // 既に実タイトルが確定しているため 2 回目は上書きも通知もしない
        let (fx_second, changed_second) = store.on_player_media_title_checked(vid, "Another Title");
        assert!(fx_second.persist_jobs.is_empty());
        assert!(!changed_second);
        assert_eq!(store.title_of(vid), "Resolved Title");
    }
}
