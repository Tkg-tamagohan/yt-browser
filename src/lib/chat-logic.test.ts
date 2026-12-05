// チャット表示行併合・tombstone 論理削除・100 ms バッチ compaction の回帰テスト
// （設計書 §6.2〜6.3、FR-27 で共通化、Issue #240）。
// CM-01: 表示フィルタと dedup（ng / other の除外、item_id の重複除外）
// CM-02: 削除イベントによる既表示行の打消し
// CM-03: 表示件数の上限（直近 500 件）
// CM-04: ハイライト行の保持と ng 優先（FR-69、仕様決定 CT）
// CM-05: tombstone Set の O(1) 記録と CHAT_CAP 超過時の knownIds / deletedIds 同時整理
// CM-06: 同一 100 ms ウィンドウ内の追加・削除集約（到着順を問わず deleted: true 反映）
// CM-07: パネル閉鎖・動画切替・リセット時の未フラッシュタイマー破棄（clearTimeout）
// CM-08: 閉鎖中バッファ蓄積（pushBuffered）と再開時即時反映（flushNow）
import { afterEach, describe, expect, test, vi } from "vitest";
import {
  CHAT_BATCH_WINDOW_MS,
  CHAT_CAP,
  ChatBatcher,
  compactChatBuffer,
  createChatBuffer,
  enqueueChatEvents,
  mergeChatItems,
  type ChatItem,
} from "./chat-logic";
import type { ChatEvent } from "$lib/players.svelte";

function ev(partial: Partial<ChatEvent> & Pick<ChatEvent, "itemId">): ChatEvent {
  return {
    videoId: "v",
    postedAtUsec: 0,
    authorChannelId: null,
    authorName: null,
    kind: "text",
    message: "msg",
    amountDisplay: null,
    ng: false,
    hl: false,
    ...partial,
  };
}

describe("CM-01 mergeChatItems の表示フィルタと dedup", () => {
  test("ng と other を除外し、同一 item_id の再送は捨てる", () => {
    const merged = mergeChatItems(
      [],
      [
        ev({ itemId: "a", message: "one" }),
        ev({ itemId: "b", ng: true, message: "ng" }),
        ev({ itemId: "c", kind: "other", message: "other" }),
        ev({ itemId: "a", message: "one" }),
        ev({ itemId: "d", message: "two" }),
      ],
    );
    expect(merged.map((i) => i.itemId)).toEqual(["a", "d"]);
  });

  test("既表示分と同一の item_id も追加しない", () => {
    const base = [ev({ itemId: "a" })];
    const merged = mergeChatItems(base, [ev({ itemId: "a" }), ev({ itemId: "b" })]);
    expect(merged.map((i) => i.itemId)).toEqual(["a", "b"]);
  });
});

describe("CM-02 mergeChatItems の削除打消し", () => {
  test("deleted イベントは対象行を消さず deleted フラグを立てる", () => {
    const base: ChatItem[] = [ev({ itemId: "a", message: "hi" })];
    const merged = mergeChatItems(base, [
      ev({ itemId: "x", kind: "deleted", message: "a" }),
    ]);
    expect(merged).toHaveLength(1);
    expect(merged[0].deleted).toBe(true);
  });

  test("対象が見つからない deleted は行を増やさない", () => {
    const merged = mergeChatItems(
      [ev({ itemId: "a" })],
      [ev({ itemId: "x", kind: "deleted", message: "missing" })],
    );
    expect(merged).toHaveLength(1);
    expect(merged[0].deleted).toBeUndefined();
  });
});

describe("CM-03 mergeChatItems の表示上限", () => {
  test("直近 500 件だけを残す", () => {
    const base = Array.from({ length: 500 }, (_, i) =>
      ev({ itemId: `old${i}` }),
    );
    const merged = mergeChatItems(base, [ev({ itemId: "new" })]);
    expect(merged).toHaveLength(500);
    expect(merged[0].itemId).toBe("old1");
    expect(merged[merged.length - 1].itemId).toBe("new");
  });
});

describe("CM-04 mergeChatItems のハイライト行", () => {
  test("hl フラグ付きの発言は除去せず行として残す", () => {
    const merged = mergeChatItems(
      [],
      [
        ev({ itemId: "a", message: "one" }),
        ev({ itemId: "b", hl: true, message: "highlight" }),
        ev({ itemId: "c", message: "two" }),
      ],
    );
    expect(merged.map((i) => i.itemId)).toEqual(["a", "b", "c"]);
    expect(merged[1].hl).toBe(true);
  });

  test("ng と hl が両方立つ発言は ng 側の非表示を優先する", () => {
    const merged = mergeChatItems(
      [],
      [
        ev({ itemId: "a", message: "one" }),
        ev({ itemId: "b", ng: true, hl: true, message: "ng+hl" }),
      ],
    );
    expect(merged.map((i) => i.itemId)).toEqual(["a"]);
  });
});

describe("CM-05 tombstone Set と CHAT_CAP 超過時の同時整理（Issue #240）", () => {
  test("削除イベントは deletedIds に記録され compaction で既表示行へ反映される", () => {
    const buf = createChatBuffer([ev({ itemId: "a" }), ev({ itemId: "b" })]);
    const dirty = enqueueChatEvents(buf, [
      ev({ itemId: "del-1", kind: "deleted", message: "a" }),
    ]);
    expect(dirty).toBe(true);
    expect(buf.deletedIds.has("a")).toBe(true);
    // compaction 前は既表示配列を書き換えない
    expect(buf.items[0].deleted).toBeUndefined();

    const next = compactChatBuffer(buf);
    expect(next[0].deleted).toBe(true);
    expect(next[1].deleted).toBeUndefined();
  });

  test("CHAT_CAP（500）超過時のみ先頭を切り落とし knownIds / deletedIds を同時整理する", () => {
    const initial = Array.from({ length: CHAT_CAP }, (_, i) =>
      ev({ itemId: `m${i}` }),
    );
    const buf = createChatBuffer(initial);
    // 先頭 2 件を論理削除してから新着 2 件を追加して 502 → 500 へ切り落とす
    enqueueChatEvents(buf, [
      ev({ itemId: "d0", kind: "deleted", message: "m0" }),
      ev({ itemId: "d1", kind: "deleted", message: "m1" }),
      ev({ itemId: "new0" }),
      ev({ itemId: "new1" }),
    ]);
    const next = compactChatBuffer(buf);

    expect(next).toHaveLength(CHAT_CAP);
    expect(next[0].itemId).toBe("m2");
    expect(next[next.length - 1].itemId).toBe("new1");
    expect(buf.knownIds.has("m0")).toBe(false);
    expect(buf.knownIds.has("m1")).toBe(false);
    expect(buf.deletedIds.has("m0")).toBe(false);
    expect(buf.deletedIds.has("m1")).toBe(false);
    expect(buf.knownIds.has("m2")).toBe(true);
    expect(buf.knownIds.has("new1")).toBe(true);
  });

  test("next.length <= cap の配信でも既表示外 ID の deletedIds が上限超過時に整理される", () => {
    const cap = 5;
    const buf = createChatBuffer([ev({ itemId: "live-1" })]);
    const deletes = Array.from({ length: cap * 2 + 3 }, (_, i) =>
      ev({ itemId: `d-${i}`, kind: "deleted", message: `orphan-${i}` }),
    );
    // 既表示行に対する削除も 1 件混ぜ、既表示 ID は整理後も残ることを確認する
    deletes.push(ev({ itemId: "d-live", kind: "deleted", message: "live-1" }));
    enqueueChatEvents(buf, deletes);
    const next = compactChatBuffer(buf, cap);

    expect(next).toHaveLength(1);
    expect(next[0].deleted).toBe(true);
    expect(buf.deletedIds.has("live-1")).toBe(true);
    expect(buf.deletedIds.size).toBe(1);
  });
});

describe("CM-06 同一 100 ms ウィンドウ内の追加・削除集約（Issue #240）", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  test("同一ウィンドウ内で追加→削除・削除→追加の双方に deleted: true が 1 回で反映される", () => {
    vi.useFakeTimers();
    const flushes: ChatItem[][] = [];
    const batcher = new ChatBatcher((items) => flushes.push(items));

    batcher.push([ev({ itemId: "a", message: "hello" })]);
    batcher.push([ev({ itemId: "del-a", kind: "deleted", message: "a" })]);
    batcher.push([ev({ itemId: "del-b", kind: "deleted", message: "b" })]);
    batcher.push([ev({ itemId: "b", message: "world" })]);
    batcher.push([ev({ itemId: "c", message: "keep" })]);

    // 100 ms 経過前はフラッシュされない
    vi.advanceTimersByTime(CHAT_BATCH_WINDOW_MS - 1);
    expect(flushes).toHaveLength(0);

    vi.advanceTimersByTime(1);
    expect(flushes).toHaveLength(1);
    expect(flushes[0].map((i) => [i.itemId, Boolean(i.deleted)])).toEqual([
      ["a", true],
      ["b", true],
      ["c", false],
    ]);
    expect(batcher.hasPendingTimer()).toBe(false);
  });
});

describe("CM-07 パネル閉鎖・動画切替時の未フラッシュタイマー破棄（Issue #240）", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  test("discardPending は clearTimeout で未フラッシュタイマーと保留分を破棄し既表示行を維持する", () => {
    vi.useFakeTimers();
    const flushes: ChatItem[][] = [];
    const batcher = new ChatBatcher((items) => flushes.push(items), {
      initialItems: [ev({ itemId: "committed" })],
    });

    batcher.push([ev({ itemId: "pending-1" })]);
    expect(batcher.hasPendingTimer()).toBe(true);

    batcher.discardPending();
    expect(batcher.hasPendingTimer()).toBe(false);

    vi.advanceTimersByTime(1000);
    expect(flushes).toHaveLength(0);
    expect(batcher.state.items.map((i) => i.itemId)).toEqual(["committed"]);
    // 破棄した保留 ID は knownIds に残らないため、再開後に再受信できる
    expect(batcher.state.knownIds.has("pending-1")).toBe(false);
    expect(batcher.state.knownIds.has("committed")).toBe(true);
  });

  test("dispose / reset は未フラッシュタイマーを clearTimeout して全状態を空にする", () => {
    vi.useFakeTimers();
    const flushes: ChatItem[][] = [];
    const batcher = new ChatBatcher((items) => flushes.push(items), {
      initialItems: [ev({ itemId: "old" })],
    });

    batcher.push([
      ev({ itemId: "pending-2" }),
      ev({ itemId: "del-old", kind: "deleted", message: "old" }),
    ]);
    expect(batcher.hasPendingTimer()).toBe(true);

    batcher.dispose();
    expect(batcher.hasPendingTimer()).toBe(false);

    vi.advanceTimersByTime(1000);
    expect(flushes).toHaveLength(0);
    expect(batcher.state.items).toEqual([]);
    expect(batcher.state.knownIds.size).toBe(0);
    expect(batcher.state.deletedIds.size).toBe(0);
  });
});

describe("CM-08 閉鎖中バッファ蓄積（pushBuffered）と再開時即時反映（flushNow）", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  test("pushBuffered はタイマーを起動せず新着・削除を蓄積し flushNow で一括反映する", () => {
    vi.useFakeTimers();
    const flushes: ChatItem[][] = [];
    const batcher = new ChatBatcher((items) => flushes.push(items), {
      initialItems: [ev({ itemId: "before" })],
    });

    batcher.pushBuffered([
      ev({ itemId: "while-closed", message: "missed" }),
      ev({ itemId: "del-before", kind: "deleted", message: "before" }),
    ]);
    expect(batcher.hasPendingTimer()).toBe(false);

    vi.advanceTimersByTime(1000);
    expect(flushes).toHaveLength(0);

    const resumed = batcher.flushNow();
    expect(resumed.map((i) => [i.itemId, Boolean(i.deleted)])).toEqual([
      ["before", true],
      ["while-closed", false],
    ]);
  });

  test("pushBuffered 中に保留数が cap を超えたらタイマー無しでメモリ上 compaction して有界に保つ", () => {
    const flushes: ChatItem[][] = [];
    const batcher = new ChatBatcher((items) => flushes.push(items), {
      cap: 4,
    });

    batcher.pushBuffered(
      Array.from({ length: 6 }, (_, i) => ev({ itemId: `b${i}` })),
    );
    expect(batcher.hasPendingTimer()).toBe(false);
    expect(flushes).toHaveLength(0);
    expect(batcher.state.items.map((i) => i.itemId)).toEqual([
      "b2",
      "b3",
      "b4",
      "b5",
    ]);
    expect(batcher.state.knownIds.size).toBe(4);
  });
});
