// チャットパネルの共有状態と `chat://` イベント購読（設計書 §6.2 のポーラー連携）。
// パネルは開閉でアンマウントされるため、閉じている間も既表示履歴と受信を保持できるよう、
// players.svelte.ts と同じくコンポーネント外のストアに状態を置く。
// 受信イベントはパネル／ポップアップごとに tombstone Set と 100 ms バッチ compaction
// （ChatBatcher）で集約し、高頻度受信時の配列全コピーと O(N) 削除走査を避ける（Issue #240）。

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { t } from "$lib/i18n";
import { notify } from "$lib/notices.svelte";
import {
  asErrorMessage,
  playerStates,
  registerVideoSwitchHook,
  type ChatEvent,
  type ChatStatus,
} from "$lib/players.svelte";
import { ChatBatcher, type ChatItem } from "$lib/chat-logic";

export type { ChatItem };

/// チャットパネルの開閉と表示済みメッセージ（インスタンス ID ごと）
export const chatPanels = $state<{
  list: Map<number, { open: boolean; items: ChatItem[]; status: string | null }>;
}>({ list: new Map() });

/// チャットポップアップ窓の表示済みメッセージ（動画 ID ごと、FR-27）。
/// 窓ごとに JS コンテキストが分かれるため、ポップアップ窓側でだけ
/// エントリを持ち、メイン窓では常に空のままになる
export const chatPopups = $state<{
  list: Map<string, { items: ChatItem[]; status: string | null }>;
}>({ list: new Map() });

interface PanelBatcherEntry {
  videoId: string;
  batcher: ChatBatcher;
}

/// パネルごとの tombstone・100 ms バッチ compaction 管理（インスタンス ID ごと・動画 ID 紐付け）
const panelBatchers = new Map<number, PanelBatcherEntry>();

/// ポップアップごとの tombstone・100 ms バッチ compaction 管理（動画 ID ごと）
const popupBatchers = new Map<string, ChatBatcher>();

function getOrCreatePanelBatcher(
  instanceId: number,
  videoId: string,
  initialItems: ChatItem[],
): ChatBatcher {
  const existing = panelBatchers.get(instanceId);
  if (existing) {
    if (existing.videoId === videoId) {
      return existing.batcher;
    }
    // 同一インスタンスで別動画へ切り替わっていたら旧動画のタイマーとバッファを破棄する
    existing.batcher.dispose();
    panelBatchers.delete(instanceId);
  }
  const batcher = new ChatBatcher(
    (items) => {
      const entry = panelBatchers.get(instanceId);
      if (!entry || entry.videoId !== videoId) return;
      if (playerStates.list.get(instanceId)?.videoId !== videoId) return;
      const cur = chatPanels.list.get(instanceId);
      if (!cur || !cur.open) return;
      const next = new Map(chatPanels.list);
      next.set(instanceId, { ...cur, items });
      chatPanels.list = next;
    },
    { initialItems },
  );
  panelBatchers.set(instanceId, { videoId, batcher });
  return batcher;
}

function getOrCreatePopupBatcher(
  videoId: string,
  initialItems: ChatItem[],
): ChatBatcher {
  let batcher = popupBatchers.get(videoId);
  if (!batcher) {
    batcher = new ChatBatcher(
      (items) => {
        const cur = chatPopups.list.get(videoId);
        if (!cur) return;
        const next = new Map(chatPopups.list);
        next.set(videoId, { ...cur, items });
        chatPopups.list = next;
      },
      { initialItems },
    );
    popupBatchers.set(videoId, batcher);
  }
  return batcher;
}

// 連続再生遷移（continuedVideoId）および player_switch による同一インスタンスの動画切替時に、
// 旧動画の未フラッシュタイマーとバッファを確実に clearTimeout 破棄して旧ポーラーを解放する
registerVideoSwitchHook((instanceId, prevVideoId, nextVideoId) => {
  if (prevVideoId === nextVideoId) return;
  if (panelBatchers.has(instanceId) || chatPanels.list.has(instanceId)) {
    cleanupChatPanel(instanceId, prevVideoId);
  }
});

/// 同一動画の chat_start/chat_stop を直列化するキュー。
/// invoke は到着順を保証しないため、「閉じる→すぐ開く」で
/// stop が start の後に処理されてポーラーが死ぬ競合を防ぐ。
const chatOpQueues = new Map<string, Promise<void>>();
function enqueueChatOp(videoId: string, op: () => Promise<void>): void {
  const prev = chatOpQueues.get(videoId) ?? Promise.resolve();
  const next = prev.then(() => op().catch(() => {}));
  chatOpQueues.set(videoId, next);
  void next.finally(() => {
    if (chatOpQueues.get(videoId) === next) chatOpQueues.delete(videoId);
  });
}

/// チャットパネルの開閉。開くと chat_start、閉じると chat_stop を呼ぶ。
export async function toggleChat(id: number, videoId: string): Promise<void> {
  const cur = chatPanels.list.get(id);
  const next = new Map(chatPanels.list);
  if (cur?.open) {
    // パネル閉鎖時は未フラッシュタイマーを確実に clearTimeout する。
    // 保留分はバッファに残し、再開時に一括反映する
    panelBatchers.get(id)?.batcher.cancelTimer();
    next.set(id, { ...cur, open: false, status: null });
    chatPanels.list = next;
    releaseChatPanel(videoId, id);
    return;
  }
  const batcher = getOrCreatePanelBatcher(id, videoId, cur?.items ?? []);
  const items = batcher.flushNow();
  next.set(id, { open: true, items, status: null });
  chatPanels.list = next;
  enqueueChatOp(videoId, async () => {
    try {
      // リプレイの同期先をこのインスタンスに固定するため起票を渡す
      // （同一動画の複数窓がある場合でもずれない。FR-24）
      await invoke("chat_start", { videoId, instanceId: id });
    } catch (e) {
      notify(t("player.error", { message: asErrorMessage(e) }));
    }
  });
}

/// 埋め込みパネルからチャットポップアップ窓へ切り替える（FR-27、
/// 仕様決定 AT）。バックエンドがポップアップの利用者を先に登録するため、
/// その後にパネル利用者を解除しても共有ポーラーは止まらない
export async function openChatPopup(id: number, videoId: string): Promise<void> {
  try {
    await invoke("chat_popup_open", { videoId, instanceId: id });
  } catch (e) {
    notify(t("player.error", { message: asErrorMessage(e) }));
    return;
  }
  const cur = chatPanels.list.get(id);
  if (cur?.open) {
    panelBatchers.get(id)?.batcher.cancelTimer();
    const next = new Map(chatPanels.list);
    next.set(id, { ...cur, open: false, status: null });
    chatPanels.list = next;
  }
  releaseChatPanel(videoId, id);
}

/// `chat://message` の受信処理。videoId で対応パネル／ポップアップへ振り分け、
/// 開いているパネル・ポップアップは 100 ms ウィンドウで一括 compaction し、
/// 一時閉鎖中（ポップアップ表示中など）のパネルはタイマーを起動せずメモリ内へ蓄積する。
function onChatMessages(events: ChatEvent[]): void {
  const byVideo = new Map<string, ChatEvent[]>();
  for (const e of events) {
    const arr = byVideo.get(e.videoId) ?? [];
    arr.push(e);
    byVideo.set(e.videoId, arr);
  }
  // 同一動画を複数ウィンドウで再生している場合、対応する全パネルへ配送する
  // （ポーラーは動画 ID ごとに 1 本。設計書 §6.2）
  const vidToInstances = new Map<string, number[]>();
  for (const p of playerStates.list.values()) {
    const arr = vidToInstances.get(p.videoId) ?? [];
    arr.push(p.instanceId);
    vidToInstances.set(p.videoId, arr);
  }
  for (const [vid, evs] of byVideo) {
    for (const inst of vidToInstances.get(vid) ?? []) {
      const cur = chatPanels.list.get(inst);
      if (!cur) continue;
      const batcher = getOrCreatePanelBatcher(inst, vid, cur.items);
      if (cur.open) {
        batcher.push(evs);
      } else {
        // 閉鎖中も共有ポーラーが稼働していれば受信・削除を取りこぼさず蓄積し、
        // タイマー起動や Svelte 再描画はパネル再開時まで遅延する
        batcher.pushBuffered(evs);
      }
    }
    const popup = chatPopups.list.get(vid);
    if (popup) {
      getOrCreatePopupBatcher(vid, popup.items).push(evs);
    }
  }
}

/// パネルの利用者解除をバックエンドへ送る。同じ動画の利用者
/// （他パネル・ポップアップ）が残っていれば共有ポーラーは維持される
/// （FR-27、仕様決定 AT）
function releaseChatPanel(videoId: string, instanceId: number): void {
  enqueueChatOp(videoId, async () => {
    await invoke("chat_stop", { videoId, instanceId }).catch(() => {});
  });
}

/// インスタンスのチャットパネルを閉じ、未フラッシュタイマーとバッファを破棄して
/// 最後の利用者なら取得も止める（動画切替・プレイヤー終了時）。
export function cleanupChatPanel(instanceId: number, videoId: string): void {
  panelBatchers.get(instanceId)?.batcher.dispose();
  panelBatchers.delete(instanceId);
  if (chatPanels.list.delete(instanceId)) {
    chatPanels.list = new Map(chatPanels.list);
  }
  releaseChatPanel(videoId, instanceId);
}

/// ポップアップ窓終了時に未フラッシュタイマーとバッファを破棄する（FR-27、Issue #240）。
export function cleanupChatPopupView(videoId: string): void {
  popupBatchers.get(videoId)?.dispose();
  popupBatchers.delete(videoId);
  if (chatPopups.list.delete(videoId)) {
    chatPopups.list = new Map(chatPopups.list);
  }
}

/// `chat://reset` の受信処理（FR-24）。リプレイの後方シーク再アンカー時に
/// 届き、対象動画を再生中の全パネルの既表示行・保留タイマー・tombstone を消す。
/// この直後に再送分が届くため、シーク先より未来の発言が残らない。
/// 閉じたパネルも受信分を保持しているため、開き直しで古い発言が
/// 出ないよう open に関わらず消す
function onChatReset(p: { videoId: string }): void {
  const next = new Map(chatPanels.list);
  let changed = false;
  for (const [inst, cp] of next) {
    if (playerStates.list.get(inst)?.videoId === p.videoId) {
      panelBatchers.get(inst)?.batcher.reset();
      next.set(inst, { ...cp, items: [] });
      changed = true;
    }
  }
  if (changed) chatPanels.list = next;
  const popup = chatPopups.list.get(p.videoId);
  if (popup) {
    popupBatchers.get(p.videoId)?.reset();
    const nextPopups = new Map(chatPopups.list);
    nextPopups.set(p.videoId, { ...popup, items: [] });
    chatPopups.list = nextPopups;
  }
}

/// `chat://status` の受信処理。対象動画を開いている全パネルに状態行を出し、
/// warn 以上は通知にも出す。
function onChatStatus(s: ChatStatus): void {
  if (s.videoId) {
    const next = new Map(chatPanels.list);
    let changed = false;
    for (const [inst, cp] of next) {
      if (cp.open && playerStates.list.get(inst)?.videoId === s.videoId) {
        next.set(inst, { ...cp, status: s.message });
        changed = true;
      }
    }
    if (changed) chatPanels.list = next;
    const popup = chatPopups.list.get(s.videoId);
    if (popup) {
      const nextPopups = new Map(chatPopups.list);
      nextPopups.set(s.videoId, { ...popup, status: s.message });
      chatPopups.list = nextPopups;
    }
  }
  if (s.level !== "info") {
    notify(t("chat.status", { message: s.message }));
  }
}

/// ポップアップ窓側の表示エントリを用意する（FR-27）。ポップアップ窓の
/// コンテキストでのみ呼ばれ、以後届く `chat://` イベントがこのエントリへ
/// 蓄積される（窓を開く前に流れた分は受信できない。埋め込みパネルとは
/// 違い、過去分の引き継ぎはない）
export function openChatPopupView(videoId: string): void {
  if (!chatPopups.list.has(videoId)) {
    const next = new Map(chatPopups.list);
    next.set(videoId, { items: [], status: null });
    chatPopups.list = next;
  }
  getOrCreatePopupBatcher(videoId, chatPopups.list.get(videoId)?.items ?? []);
}

let initPromise: Promise<void> | null = null;

/// `chat://message` / `chat://status` を購読する。
/// PlayerCards はレイアウトで常時マウントのため、最初の onMount で一度だけ登録する
/// （players.svelte.ts の initPlayerEvents と同じ型）。
/// ポップアップ窓では /chat ページが同じく一度だけ呼ぶ。
export function initChatEvents(): Promise<void> {
  if (!initPromise) {
    const unlistens: UnlistenFn[] = [];
    let pending: Promise<void> | undefined;
    pending = (async () => {
      try {
        unlistens.push(
          await listen<ChatEvent[]>("chat://message", (ev) =>
            onChatMessages(ev.payload),
          ),
        );
        unlistens.push(
          await listen<ChatStatus>("chat://status", (ev) =>
            onChatStatus(ev.payload),
          ),
        );
        unlistens.push(
          await listen<{ videoId: string }>("chat://reset", (ev) =>
            onChatReset(ev.payload),
          ),
        );
        // ポップアップ側の「パネルに戻す」でバックエンドが発行する
        // パネル復帰要求。対象インスタンスが同じ動画を再生中のときだけ
        // 埋め込みパネルを開き直し、閉鎖中に蓄積した発言・削除を即時反映する（FR-27、仕様決定 AT）
        unlistens.push(
          await listen<{ instanceId: number; videoId: string }>(
            "chat://open_panel",
            (ev) => {
              const { instanceId, videoId } = ev.payload;
              if (playerStates.list.get(instanceId)?.videoId !== videoId) {
                return;
              }
              const cur = chatPanels.list.get(instanceId);
              const batcher = getOrCreatePanelBatcher(
                instanceId,
                videoId,
                cur?.items ?? [],
              );
              const items = batcher.flushNow();
              const next = new Map(chatPanels.list);
              next.set(instanceId, {
                open: true,
                items,
                status: null,
              });
              chatPanels.list = next;
            },
          ),
        );
      } catch (err) {
        for (const u of unlistens) u();
        if (initPromise === pending) initPromise = null;
        throw err;
      }
    })();
    initPromise = pending;
  }
  return initPromise;
}
