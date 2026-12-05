// チャット表示行の併合・tombstone 論理削除・100 ms バッチ compaction ロジック
// （設計書 §6.2〜6.3、Issue #240）。
// Tauri API へ触れない純粋ロジックとタイマー制御だけを置き、
// vitest から決定論的に検証できるようにする。
// 呼び出し側の共有状態は chat.svelte.ts が持つ。

import type { ChatEvent } from "$lib/players.svelte";

/// 表示済みメッセージの 1 行。deleted フラグは削除アクションが届いた
/// 表示行を消さず打消し表示にするためのもの
export type ChatItem = ChatEvent & { deleted?: boolean };

/// 表示件数の上限（直近 500 件、決定記録『Phase 6 で確定した事項』）
export const CHAT_CAP = 500;

/// 受信イベントを集約するバッチウィンドウ（ミリ秒、Issue #240）
export const CHAT_BATCH_WINDOW_MS = 100;

/// パネル／ポップアップごとのチャット結合バッファ。
/// knownIds と deletedIds（tombstone）を保持し、削除イベントの O(1) 記録と
/// 100 ms ごとの一括 compaction を行う。
export interface ChatBufferState {
  items: ChatItem[];
  knownIds: Set<string>;
  deletedIds: Set<string>;
  pendingEvents: ChatEvent[];
  hasPendingDeletes: boolean;
}

export function createChatBuffer(initialItems: ChatItem[] = []): ChatBufferState {
  const knownIds = new Set<string>();
  const deletedIds = new Set<string>();
  for (const item of initialItems) {
    if (item.itemId) {
      knownIds.add(item.itemId);
      if (item.deleted) deletedIds.add(item.itemId);
    }
  }
  return {
    items: initialItems,
    knownIds,
    deletedIds,
    pendingEvents: [],
    hasPendingDeletes: false,
  };
}

/// 受信イベントをバッファへ積む。
/// - 削除イベントは deletedIds.add(targetId) の O(1) のみを行う。
/// - ng / other は除外し、既知 itemId は O(1) で重複排除する。
/// - 画面反映が必要な変化があれば true を返す。
export function enqueueChatEvents(
  buf: ChatBufferState,
  evs: ChatEvent[],
): boolean {
  let dirty = false;
  for (const e of evs) {
    if (e.kind === "deleted") {
      if (e.message) {
        buf.deletedIds.add(e.message);
        buf.hasPendingDeletes = true;
        dirty = true;
      }
      continue;
    }
    if (e.ng || e.kind === "other") continue;
    // 保存失敗後の再送などで同一 item_id が二度届きうるため表示側でも dedup
    if (e.itemId && buf.knownIds.has(e.itemId)) continue;
    if (e.itemId) buf.knownIds.add(e.itemId);
    buf.pendingEvents.push(e);
    dirty = true;
  }
  return dirty;
}

/// 保留中イベントと tombstone を既表示配列へ一括反映する。
/// 同一ウィンドウ内の追加と削除は双方の到着順を問わず deleted: true を反映する。
/// 配列長が cap（既定 CHAT_CAP=500）を超過したときだけ先頭を切り落とし、
/// knownIds と deletedIds を同時に整理する。
export function compactChatBuffer(
  buf: ChatBufferState,
  cap: number = CHAT_CAP,
): ChatItem[] {
  if (buf.pendingEvents.length === 0 && !buf.hasPendingDeletes) {
    return buf.items;
  }

  let next: ChatItem[];
  if (buf.hasPendingDeletes && buf.items.length > 0) {
    let anyMarked = false;
    const updated = new Array<ChatItem>(buf.items.length);
    for (let i = 0; i < buf.items.length; i++) {
      const item = buf.items[i];
      if (!item.deleted && item.itemId && buf.deletedIds.has(item.itemId)) {
        updated[i] = { ...item, deleted: true };
        anyMarked = true;
      } else {
        updated[i] = item;
      }
    }
    next = anyMarked ? updated : buf.items.slice();
  } else {
    next = buf.items.slice();
  }

  for (const e of buf.pendingEvents) {
    if (e.itemId && buf.deletedIds.has(e.itemId)) {
      next.push({ ...e, deleted: true });
    } else {
      next.push(e);
    }
  }

  buf.pendingEvents.length = 0;
  buf.hasPendingDeletes = false;

  if (next.length > cap) {
    const overflow = next.length - cap;
    const evicted = next.slice(0, overflow);
    next = next.slice(overflow);
    for (const ev of evicted) {
      if (ev.itemId) {
        buf.knownIds.delete(ev.itemId);
        buf.deletedIds.delete(ev.itemId);
      }
    }
  }

  // 既表示外の古い ID 宛て削除イベントが 500 件以下の配信や NG 除外下でも
  // 蓄積し続けないよう、next.length に関わらず上限を超えたら整理する
  if (buf.deletedIds.size > cap * 2) {
    for (const id of buf.deletedIds) {
      if (!buf.knownIds.has(id)) {
        buf.deletedIds.delete(id);
      }
    }
  }

  buf.items = next;
  return next;
}

/// 未フラッシュの保留イベントを破棄し、knownIds / deletedIds を確定済み items へ戻す。
/// パネル閉鎖時に保留分だけ安全に捨てるために使う。
export function discardPendingChatEvents(buf: ChatBufferState): void {
  buf.pendingEvents.length = 0;
  buf.hasPendingDeletes = false;
  buf.knownIds.clear();
  buf.deletedIds.clear();
  for (const item of buf.items) {
    if (item.itemId) {
      buf.knownIds.add(item.itemId);
      if (item.deleted) buf.deletedIds.add(item.itemId);
    }
  }
}

/// バッファの全状態（既表示・knownIds・deletedIds・保留）を初期化する。
export function resetChatBuffer(buf: ChatBufferState): void {
  buf.items = [];
  buf.knownIds.clear();
  buf.deletedIds.clear();
  buf.pendingEvents.length = 0;
  buf.hasPendingDeletes = false;
}

/// 100 ms ウィンドウで受信イベントを集約して compaction するバッチャ。
/// パネル閉鎖・動画切替・リセット時に未フラッシュタイマーを確実に clearTimeout する。
export class ChatBatcher {
  readonly state: ChatBufferState;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private readonly windowMs: number;
  private readonly cap: number;
  private readonly onFlush: (items: ChatItem[]) => void;

  constructor(
    onFlush: (items: ChatItem[]) => void,
    options?: {
      initialItems?: ChatItem[];
      windowMs?: number;
      cap?: number;
    },
  ) {
    this.onFlush = onFlush;
    this.state = createChatBuffer(options?.initialItems ?? []);
    this.windowMs = options?.windowMs ?? CHAT_BATCH_WINDOW_MS;
    this.cap = options?.cap ?? CHAT_CAP;
  }

  push(evs: ChatEvent[]): void {
    const dirty = enqueueChatEvents(this.state, evs);
    if (!dirty || this.timer !== null) return;
    this.timer = setTimeout(() => {
      this.timer = null;
      const items = compactChatBuffer(this.state, this.cap);
      this.onFlush(items);
    }, this.windowMs);
  }

  /// タイマーを起動せずに受信イベント・削除をメモリ内へ蓄積する（パネル一時閉鎖・
  /// ポップアップ切替中の履歴欠落と削除未反映を防ぐ）。
  /// 保留数が上限を超えた場合のみメモリ上で compaction し、onFlush は呼ばない。
  pushBuffered(evs: ChatEvent[]): void {
    const dirty = enqueueChatEvents(this.state, evs);
    if (!dirty) return;
    if (
      this.state.pendingEvents.length >= this.cap ||
      this.state.deletedIds.size > this.cap * 2
    ) {
      compactChatBuffer(this.state, this.cap);
    }
  }

  /// 未フラッシュタイマーを停止し、保留分を即時 compaction して返す（パネル再開時用）。
  flushNow(): ChatItem[] {
    this.cancelTimer();
    return compactChatBuffer(this.state, this.cap);
  }

  hasPendingTimer(): boolean {
    return this.timer !== null;
  }

  cancelTimer(): void {
    if (this.timer !== null) {
      clearTimeout(this.timer);
      this.timer = null;
    }
  }

  /// 未フラッシュタイマーを clearTimeout して保留イベントを破棄する（既表示行は維持）。
  discardPending(): void {
    this.cancelTimer();
    discardPendingChatEvents(this.state);
  }

  /// 未フラッシュタイマーを clearTimeout して全状態を初期化する（リセット・動画切替用）。
  reset(): void {
    this.cancelTimer();
    resetChatBuffer(this.state);
  }

  /// リソース破棄（パネル・ポップアップ終了時）。
  dispose(): void {
    this.reset();
  }
}

/// 既表示行へ新着イベントを即時併合する純粋関数（互換 API）。
/// 削除イベントは既表示行の打消しに使い、ng / other は表示しない。
/// hl フラグ付きは表示したまま ChatList が強調色を付ける（FR-69、仕様決定 CT）。
/// ng と hl が両方立つ行は ng 側の非表示を優先する。
/// 表示件数は直近 500 件に絞る。
export function mergeChatItems(
  items: ChatItem[],
  evs: ChatEvent[],
): ChatItem[] {
  const buf = createChatBuffer(items);
  enqueueChatEvents(buf, evs);
  return compactChatBuffer(buf, CHAT_CAP);
}
