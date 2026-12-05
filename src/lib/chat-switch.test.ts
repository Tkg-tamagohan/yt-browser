// チャットストアの動画切替・パネル一時閉鎖／復帰の結合回帰テスト（PR #249 指摘対応、Issue #240）。
// CS-01: 連続再生遷移（continuedVideoId）および player_switch（player://state 動画変化）で
//        旧動画の未フラッシュタイマーとバッファを破棄し新動画へ混入させない（単一動画ループは維持）
// CS-02: ポップアップ切替・一時パネル閉鎖中に届いた新着・削除イベントをタイマー非起動で保持し、
//        chat://open_panel での復帰時に欠落なく反映する
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from "vitest";

type ListenHandler = (ev: { payload: unknown }) => void;

const { invokeMock, listeners, listenMock } = vi.hoisted(() => {
  const map = new Map<string, ListenHandler[]>();
  return {
    invokeMock: vi.fn(),
    listeners: map,
    listenMock: vi.fn(async (event: string, cb: ListenHandler) => {
      const arr = map.get(event) ?? [];
      arr.push(cb);
      map.set(event, arr);
      return () => {
        const cur = map.get(event);
        if (!cur) return;
        const idx = cur.indexOf(cb);
        if (idx >= 0) cur.splice(idx, 1);
      };
    }),
  };
});

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: listenMock,
}));

import {
  chatPanels,
  cleanupChatPanel,
  initChatEvents,
  openChatPopup,
  toggleChat,
} from "./chat.svelte";
import { CHAT_BATCH_WINDOW_MS } from "./chat-logic";
import { loadLocale } from "./i18n";
import {
  initPlayerEvents,
  playerStates,
  type ChatEvent,
  type PlayerEnded,
  type PlayerState,
} from "./players.svelte";

function emit(event: string, payload: unknown): void {
  for (const cb of listeners.get(event) ?? []) {
    cb({ payload });
  }
}

function makePlayer(instanceId: number, videoId: string): PlayerState {
  return {
    instanceId,
    videoId,
    pause: false,
    position: 0,
    duration: 100,
    fps: 60,
    state: "playing",
    volume: 100,
    speed: 1,
    mediaTitle: `Title ${videoId}`,
    pip: false,
    format: "best",
    audioDevice: "auto",
    subTracks: [],
    sid: "no",
  };
}

function makeChat(
  videoId: string,
  itemId: string,
  partial: Partial<ChatEvent> = {},
): ChatEvent {
  return {
    videoId,
    itemId,
    postedAtUsec: 1000,
    authorChannelId: null,
    authorName: "tester",
    kind: "text",
    message: `msg-${itemId}`,
    amountDisplay: null,
    ng: false,
    hl: false,
    ...partial,
  };
}

beforeAll(async () => {
  await loadLocale("ja");
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "settings_get") return "on";
    if (cmd === "player_list") return [];
    return null;
  });
  await initPlayerEvents();
  await initChatEvents();
});

beforeEach(() => {
  vi.useFakeTimers();
  invokeMock.mockClear();
  invokeMock.mockResolvedValue(null);
  playerStates.list = new Map();
  chatPanels.list = new Map();
});

afterEach(() => {
  for (const [id] of chatPanels.list) {
    cleanupChatPanel(id, "cleanup");
  }
  vi.useRealTimers();
});

describe("CS-01 動画切替時の未フラッシュタイマー破棄と旧発言非混入", () => {
  test("連続再生遷移（continuedVideoId !== videoId）で旧タイマーを破棄し新動画へ混入させない", async () => {
    playerStates.list = new Map([[1, makePlayer(1, "vid-old")]]);
    await toggleChat(1, "vid-old");

    // 旧動画のメッセージ受信（100 ms タイマー稼働中・未フラッシュ）
    emit("chat://message", [makeChat("vid-old", "old-1")]);
    expect(chatPanels.list.get(1)?.items).toEqual([]);

    // 100 ms 経過前に連続再生で次動画へ遷移（closed: false, continued: true）
    const ended: PlayerEnded = {
      instanceId: 1,
      videoId: "vid-old",
      reason: "eof",
      errorKind: null,
      continued: true,
      continuedVideoId: "vid-new",
      continuedUid: null,
      armedSeq: 1,
      closed: false,
    };
    emit("player://ended", ended);

    // 旧パネルが片付けられ、旧動画向け chat_stop が送られる
    expect(chatPanels.list.has(1)).toBe(false);
    await vi.advanceTimersByTimeAsync(CHAT_BATCH_WINDOW_MS * 2);
    expect(chatPanels.list.has(1)).toBe(false);
    expect(invokeMock).toHaveBeenCalledWith("chat_stop", {
      videoId: "vid-old",
      instanceId: 1,
    });

    // 新動画でパネルを開いても旧動画の未フラッシュ発言は混入しない
    await toggleChat(1, "vid-new");
    expect(chatPanels.list.get(1)?.items).toEqual([]);
  });

  test("player_switch 相当の player://state 動画 ID 変化でも旧タイマーとバッファを破棄する", async () => {
    playerStates.list = new Map([[2, makePlayer(2, "vid-a")]]);
    await toggleChat(2, "vid-a");
    emit("chat://message", [makeChat("vid-a", "a-1")]);

    // player://ended なしで player://state の videoId が vid-b へ変化
    emit("player://state", makePlayer(2, "vid-b"));
    expect(chatPanels.list.has(2)).toBe(false);

    await vi.advanceTimersByTimeAsync(CHAT_BATCH_WINDOW_MS * 2);
    expect(chatPanels.list.has(2)).toBe(false);
    expect(invokeMock).toHaveBeenCalledWith("chat_stop", {
      videoId: "vid-a",
      instanceId: 2,
    });
  });

  test("単一動画ループ（continuedVideoId === videoId）ではチャットパネルを破棄しない", async () => {
    playerStates.list = new Map([[3, makePlayer(3, "vid-loop")]]);
    await toggleChat(3, "vid-loop");
    emit("chat://message", [makeChat("vid-loop", "loop-1")]);

    const ended: PlayerEnded = {
      instanceId: 3,
      videoId: "vid-loop",
      reason: "eof",
      errorKind: null,
      continued: true,
      continuedVideoId: "vid-loop",
      continuedUid: null,
      armedSeq: 1,
      closed: false,
    };
    emit("player://ended", ended);

    await vi.advanceTimersByTimeAsync(CHAT_BATCH_WINDOW_MS);
    expect(chatPanels.list.get(3)?.open).toBe(true);
    expect(chatPanels.list.get(3)?.items.map((i) => i.itemId)).toEqual([
      "loop-1",
    ]);
  });
});

describe("CS-02 ポップアップ切替・一時閉鎖中の受信と削除の保持・復帰時反映", () => {
  test("ポップアップ表示中に届いた新着・削除が chat://open_panel 復帰時に反映される", async () => {
    playerStates.list = new Map([[10, makePlayer(10, "vid-pop")]]);
    await toggleChat(10, "vid-pop");

    emit("chat://message", [makeChat("vid-pop", "m1")]);
    await vi.advanceTimersByTimeAsync(CHAT_BATCH_WINDOW_MS);
    expect(chatPanels.list.get(10)?.items.map((i) => i.itemId)).toEqual(["m1"]);

    // 未フラッシュの m2 がある状態でポップアップへ切替（タイマーは即停止）
    emit("chat://message", [makeChat("vid-pop", "m2")]);
    await openChatPopup(10, "vid-pop");
    expect(chatPanels.list.get(10)?.open).toBe(false);

    // ポップアップ表示中に新着 m3 と既存 m1 への削除が届く
    emit("chat://message", [
      makeChat("vid-pop", "m3"),
      makeChat("vid-pop", "del-m1", { kind: "deleted", message: "m1" }),
    ]);

    // 閉鎖中はタイマーによる再描画を行わない
    await vi.advanceTimersByTimeAsync(CHAT_BATCH_WINDOW_MS * 3);
    expect(chatPanels.list.get(10)?.items.map((i) => i.itemId)).toEqual(["m1"]);

    // 「パネルに戻す」（chat://open_panel）で m1 削除・m2・m3 が一括反映される
    emit("chat://open_panel", { instanceId: 10, videoId: "vid-pop" });
    const restored = chatPanels.list.get(10);
    expect(restored?.open).toBe(true);
    expect(
      restored?.items.map((i) => [i.itemId, Boolean(i.deleted)]),
    ).toEqual([
      ["m1", true],
      ["m2", false],
      ["m3", false],
    ]);
  });
});
