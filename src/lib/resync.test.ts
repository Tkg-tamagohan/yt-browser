// WebView2 復帰時の app://resync 再同期ロジックおよび購読配線のテスト（Phase 3C / Issue #243）。
// RS-01: normalizeResyncDomains は未知ドメイン除去と重複排除を行う
// RS-02: dispatchResyncDomains は dirty ドメインのみ再取得ハンドラを呼び出す
// RS-03: reconcilePlayerSnapshot は終了インスタンス除去・動画切替検出・inFlight 優先を行う
// RS-04: initAppResync は app://resync で該当ドメインのみ再同期し破棄後は呼び出さない
// RS-05: resyncPlayers はスナップショット反映後に playbackHooks を通知する
import { beforeAll, beforeEach, describe, expect, test, vi } from "vitest";

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: listenMock,
}));

vi.mock("$app/navigation", () => ({
  goto: vi.fn(),
}));

import { loadLocale } from "./i18n";
import { liveWaits } from "./livewait.svelte";
import { playbackHooks, playerStates, resyncPlayers } from "./players.svelte";
import {
  dispatchResyncDomains,
  normalizeResyncDomains,
  reconcilePlayerSnapshot,
} from "./resync-logic";
import { initAppResync, registerFeedResyncHandler } from "./resync.svelte";

async function flushMicrotasks(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i++) {
    await Promise.resolve();
  }
}

beforeAll(async () => {
  await loadLocale("ja");
});

beforeEach(() => {
  invokeMock.mockReset();
  listenMock.mockReset();
  liveWaits.list = [];
  playerStates.list = new Map();
});

describe("app://resync ロジック (Phase 3C / Issue #243)", () => {
  test("RS-01: normalizeResyncDomains は未知ドメイン除去と重複排除を行う", () => {
    expect(
      normalizeResyncDomains({
        domains: ["player", "unknown", "feed", "player", "live", ""],
      }),
    ).toEqual(["player", "feed", "live"]);
    expect(normalizeResyncDomains({ domains: [] })).toEqual([]);
    expect(normalizeResyncDomains(null)).toEqual([]);
    expect(normalizeResyncDomains(undefined)).toEqual([]);
  });

  test("RS-02: dispatchResyncDomains は dirty ドメインのみ再取得ハンドラを呼び出す", async () => {
    const feed = vi.fn();
    const live = vi.fn();
    const player = vi.fn();

    const dispatched = await dispatchResyncDomains(
      { domains: ["feed", "player", "feed", "bogus"] },
      { feed, live, player },
    );

    expect(dispatched).toEqual(["feed", "player"]);
    expect(feed).toHaveBeenCalledTimes(1);
    expect(live).not.toHaveBeenCalled();
    expect(player).toHaveBeenCalledTimes(1);
  });

  test("RS-03: reconcilePlayerSnapshot は終了インスタンス除去・動画切替検出・inFlight 優先を行う", () => {
    const current = new Map([
      [1, { instanceId: 1, videoId: "vid-old", paused: false }],
      [2, { instanceId: 2, videoId: "vid-ended", paused: false }],
      [3, { instanceId: 3, videoId: "vid-inflight-new", paused: true }],
    ]);
    const snapshot = [
      // id=1 はサスペンド中に次動画へ切替済み
      { instanceId: 1, videoId: "vid-next", paused: false },
      // id=3 は取得中にリアルタイムイベントが来たのでスナップショットの古い値で上書きしない
      { instanceId: 3, videoId: "vid-inflight-old", paused: false },
      // id=4 はサスペンド中に新規出現
      { instanceId: 4, videoId: "vid-added", paused: false },
    ];
    const inFlight = new Set<number>([3]);

    const res = reconcilePlayerSnapshot(current, snapshot, inFlight);

    expect(res.removedIds).toEqual([2]);
    expect(res.switchedVideos).toEqual([
      { instanceId: 1, prevVideoId: "vid-old", nextVideoId: "vid-next" },
    ]);
    expect(res.next.get(1)?.videoId).toBe("vid-next");
    expect(res.next.has(2)).toBe(false);
    expect(res.next.get(3)?.videoId).toBe("vid-inflight-new");
    expect(res.next.get(4)?.videoId).toBe("vid-added");
  });

  test("RS-04: initAppResync は app://resync で該当ドメインのみ再同期し破棄後は呼び出さない", async () => {
    let handler: ((ev: { payload: { domains: string[] } }) => void) | null = null;
    const unlistenSpy = vi.fn();
    listenMock.mockImplementation(async (eventName, cb) => {
      if (eventName === "app://resync") {
        handler = cb;
      }
      return unlistenSpy;
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "live_wait_list") {
        return [{ videoId: "live1", title: "Live 1", channelTitle: "Ch", scheduledStart: null }];
      }
      if (cmd === "player_list") {
        return [];
      }
      return null;
    });

    const feedSpy = vi.fn();
    const unregFeed = registerFeedResyncHandler(feedSpy);
    const dispose = initAppResync();
    await flushMicrotasks();

    expect(handler).not.toBeNull();
    // feed と live のみ dirty → feedSpy と live_wait_list が呼ばれ、player_list は呼ばれない
    handler!({ payload: { domains: ["feed", "live"] } });
    await flushMicrotasks();

    expect(feedSpy).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("live_wait_list");
    expect(invokeMock).not.toHaveBeenCalledWith("player_list");
    expect(liveWaits.list).toHaveLength(1);

    // 破棄後は unlisten が呼ばれ、遅延イベントも無視される
    dispose();
    unregFeed();
    expect(unlistenSpy).toHaveBeenCalledTimes(1);
    handler!({ payload: { domains: ["feed", "player"] } });
    await flushMicrotasks();
    expect(feedSpy).toHaveBeenCalledTimes(1);
    expect(invokeMock).not.toHaveBeenCalledWith("player_list");
  });

  test("RS-05: resyncPlayers はスナップショット反映後に playbackHooks を通知する", async () => {
    invokeMock.mockResolvedValueOnce([]);
    const hook = vi.fn();
    playbackHooks.add(hook);
    try {
      await resyncPlayers();
      expect(invokeMock).toHaveBeenCalledWith("player_list");
      expect(hook).toHaveBeenCalledTimes(1);
    } finally {
      playbackHooks.delete(hook);
    }
  });
});
