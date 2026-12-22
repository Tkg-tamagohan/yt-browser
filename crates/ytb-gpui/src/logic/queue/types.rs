//! 連続再生キューの状態型・副作用型・入力欄状態型。

use ytb_core::model::{QueueArmItem, QueueItem};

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

impl QueueEffects {
    pub(super) fn push_persist(&mut self, job: PersistJob) {
        self.persist_jobs.push(job);
    }

    pub(super) fn push_arm(&mut self, target: ArmTarget) {
        self.arm_targets.push(target);
    }

    pub(super) fn push_invalidated_add_target(&mut self, key: QueueKey) {
        if !self.invalidated_add_targets.contains(&key) {
            self.invalidated_add_targets.push(key);
        }
    }

    pub(super) fn merge_discard(&mut self, other: QueueEffects, include_arms: bool) {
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
