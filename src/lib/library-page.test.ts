// プレイリスト同期（FR-101、仕様決定 EG）を中心とした library-page 状態管理のテスト。
// PS-01: syncPlaylist 成功（追加あり・!plHasMore）で va.playlists 更新・項目再取得・追加件数トーストを出す
// PS-02: syncPlaylist は addedCount===0 で再取得せず最新トーストを出し、plHasMore===true 時は再取得をスキップする
// PS-03: syncPlaylist は多重実行ガード・選択切替時の上書き防止・エラー時の syncingId 解除・削除および一括操作との競合抑止を行う
// PS-04: syncPlaylist は大量追加（>100 件）でページングを維持し、空一覧からの同期でも全件または先頭ページを反映する
// PS-05: 100 件ちょうどのプレイリストで末尾削除後に syncPlaylist した場合も既読範囲を再取得して同期行を表示し、再取得中・取得中の Undo も整合する
// PS-06: loadMoreItems と syncPlaylist の競合抑止、syncPlaylist と Undo の完了順逆転時の件数維持、selectPlaylist 後の Undo 件数維持、createPlaylist 時のページング状態初期化を検証する
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock, notifyMock, loadLibraryMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  notifyMock: vi.fn(),
  loadLibraryMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("$lib/notices.svelte", () => ({
  notify: notifyMock,
}));

vi.mock("$lib/library", () => ({
  loadLibrary: loadLibraryMock,
}));

vi.mock("$lib/ui-prefs", () => ({
  navigateOnPlay: vi.fn(),
}));

vi.mock("$lib/queue.svelte", () => ({
  discardQueue: vi.fn(),
  newQueueEntry: vi.fn((videoId: string) => ({ uid: 1, videoId })),
  queueAt: vi.fn(() => undefined),
  rememberMeta: vi.fn(),
  startQueue: vi.fn(),
}));

import {
  createLibraryPageState,
  mergeUniquePlaylistItems,
  moveArrayItem,
} from "./library-page.svelte";
import type {
  Playlist,
  PlaylistEntry,
  PlaylistSyncOutcome,
} from "./players.svelte";
import { loadLocale, setLocale, t } from "./i18n";

function makePlaylist(overrides: Partial<Playlist> = {}): Playlist {
  return {
    id: 1,
    name: "Imported PL",
    sortOrder: 0,
    itemCount: 1,
    sourceListId: "PLsource001",
    syncedAt: "2026-11-27T00:00:00+00:00",
    ...overrides,
  };
}

function makeEntry(position: number, videoId: string): PlaylistEntry {
  return {
    position,
    videoId,
    title: `Video ${videoId}`,
    channelId: "UC0000000000000000000001",
    channelTitle: "Channel",
    thumbnailUrl: null,
    publishedAt: "2026-11-27T00:00:00+00:00",
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeEntries(
  count: number,
  prefix: string,
  startPosition = 0,
): PlaylistEntry[] {
  return Array.from({ length: count }, (_, i) =>
    makeEntry(
      startPosition + i,
      `${prefix}${String(startPosition + i).padStart(8, "0")}`,
    ),
  );
}

describe("library-page playlist sync", () => {
  const activeLibs: Array<ReturnType<typeof createLibraryPageState>> = [];

  function createSession(playlists: Playlist[] = []) {
    const lib = createLibraryPageState({ goToPlaylistsTab: vi.fn() });
    lib.va.playlists = playlists;
    activeLibs.push(lib);
    return lib;
  }

  async function removeAndTakeUndo(
    lib: ReturnType<typeof createLibraryPageState>,
    entry: PlaylistEntry,
  ): Promise<() => void> {
    await lib.removeItem(entry);
    const action = notifyMock.mock.calls.at(-1)?.[1] as
      | { label?: string; run?: () => void }
      | undefined;
    expect(action?.run).toBeTypeOf("function");
    return action!.run!;
  }

  beforeAll(async () => {
    await loadLocale("ja");
  });

  beforeEach(async () => {
    invokeMock.mockReset();
    notifyMock.mockReset();
    loadLibraryMock.mockReset();
    await setLocale("ja");
    loadLibraryMock.mockResolvedValue({
      favIds: new Set<string>(),
      playlists: [],
      watchLaterIds: new Set<string>(),
    });
  });

  afterEach(() => {
    while (activeLibs.length > 0) {
      activeLibs.pop()!.dispose();
    }
    vi.useRealTimers();
  });

  it("PS-01 syncPlaylist 成功（追加あり・!plHasMore）で一覧・項目・トーストを更新する", async () => {
    const initialPl = makePlaylist({ id: 10, itemCount: 1 });
    const updatedPl = makePlaylist({
      id: 10,
      itemCount: 3,
      syncedAt: "2026-11-27T12:00:00+00:00",
    });
    const initialItems = [makeEntry(0, "vid00000001")];
    const syncedItems = [
      makeEntry(0, "vid00000001"),
      makeEntry(1, "vid00000002"),
      makeEntry(2, "vid00000003"),
    ];

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "playlist_items") {
        const calls = invokeMock.mock.calls.filter(
          ([c]) => c === "playlist_items",
        ).length;
        return Promise.resolve(calls === 1 ? initialItems : syncedItems);
      }
      if (cmd === "playlist_sync") {
        const outcome: PlaylistSyncOutcome = {
          playlist: updatedPl,
          addedCount: 2,
        };
        return Promise.resolve(outcome);
      }
      return Promise.resolve(null);
    });

    const lib = createSession([initialPl]);
    await lib.selectPlaylist(initialPl);
    expect(lib.playlistItems).toHaveLength(1);
    expect(lib.plHasMore).toBe(false);

    await lib.syncPlaylist();

    expect(lib.syncingId).toBeNull();
    expect(lib.va.playlists[0]).toEqual(updatedPl);
    expect(lib.playlistItems).toEqual(syncedItems);
    expect(lib.plHasMore).toBe(false);
    expect(notifyMock).toHaveBeenCalledWith(
      t("library.playlist.synced", { name: updatedPl.name, count: 2 }),
    );
    expect(invokeMock).toHaveBeenCalledWith("playlist_sync", {
      playlistId: 10,
    });
    expect(invokeMock).toHaveBeenLastCalledWith("playlist_items", {
      playlistId: 10,
      afterPosition: null,
      limit: null,
    });
  });

  it("PS-02 addedCount===0 は項目再取得せず最新通知し、plHasMore===true 時は再取得をスキップする", async () => {
    const pl1 = makePlaylist({ id: 1, itemCount: 1 });
    const pl1After = makePlaylist({
      id: 1,
      itemCount: 1,
      syncedAt: "2026-11-27T13:00:00+00:00",
    });
    const page100 = Array.from({ length: 100 }, (_, i) =>
      makeEntry(i, `vid${String(i).padStart(8, "0")}`),
    );
    const pl2 = makePlaylist({ id: 2, itemCount: 100 });
    const pl2After = makePlaylist({
      id: 2,
      itemCount: 105,
      syncedAt: "2026-11-27T14:00:00+00:00",
    });

    invokeMock.mockImplementation((cmd: string, args?: { playlistId?: number }) => {
      if (cmd === "playlist_items") {
        return Promise.resolve(
          args?.playlistId === 1 ? [makeEntry(0, "vid00000001")] : page100,
        );
      }
      if (cmd === "playlist_sync") {
        if (args?.playlistId === 1) {
          return Promise.resolve({ playlist: pl1After, addedCount: 0 });
        }
        return Promise.resolve({ playlist: pl2After, addedCount: 5 });
      }
      return Promise.resolve(null);
    });

    const lib = createSession([pl1, pl2]);

    await lib.selectPlaylist(pl1);
    invokeMock.mockClear();
    await lib.syncPlaylist();

    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "playlist_items"),
    ).toHaveLength(0);
    expect(lib.va.playlists[0].syncedAt).toBe("2026-11-27T13:00:00+00:00");
    expect(notifyMock).toHaveBeenCalledWith(
      t("library.playlist.syncedNoChanges", { name: pl1After.name }),
    );

    notifyMock.mockClear();
    await lib.selectPlaylist(pl2);
    expect(lib.plHasMore).toBe(true);
    invokeMock.mockClear();
    await lib.syncPlaylist();

    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "playlist_items"),
    ).toHaveLength(0);
    expect(lib.va.playlists[1]).toEqual(pl2After);
    expect(notifyMock).toHaveBeenCalledWith(
      t("library.playlist.synced", { name: pl2After.name, count: 5 }),
    );
  });

  it("PS-03 多重実行ガード・選択切替時の項目保護・競合操作抑止・エラー時の syncingId 解除", async () => {
    const plA = makePlaylist({ id: 1, name: "PL A", itemCount: 1 });
    const plB = makePlaylist({ id: 2, name: "PL B", itemCount: 2 });
    const plAAfter = makePlaylist({
      id: 1,
      name: "PL A",
      itemCount: 2,
      syncedAt: "2026-11-27T15:00:00+00:00",
    });
    const entryA0 = makeEntry(0, "vidA0000001");
    const entryB0 = makeEntry(0, "vidB0000001");
    const entryB1 = makeEntry(1, "vidB0000002");
    const syncGate = deferred<PlaylistSyncOutcome>();
    const removeGate = deferred<PlaylistEntry | null>();
    let blockRemove = false;

    invokeMock.mockImplementation((cmd: string, args?: { playlistId?: number }) => {
      if (cmd === "playlist_items") {
        return Promise.resolve(
          args?.playlistId === 1 ? [entryA0] : [entryB0, entryB1],
        );
      }
      if (cmd === "playlist_sync") {
        return syncGate.promise;
      }
      if (cmd === "playlist_remove") {
        return blockRemove ? removeGate.promise : Promise.resolve(entryB0);
      }
      return Promise.resolve(null);
    });

    const lib = createSession([plA, plB]);
    await lib.selectPlaylist(plA);

    const first = lib.syncPlaylist();
    expect(lib.syncingId).toBe(1);
    // 多重押下は無視される
    await lib.syncPlaylist();
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "playlist_sync"),
    ).toHaveLength(1);

    // 同一プレイリスト同期中の削除・ソート・反転は抑止される
    await lib.removeItem(entryA0);
    await lib.sortByPublished();
    await lib.reverseItems();
    expect(
      invokeMock.mock.calls.filter(
        ([cmd]) =>
          cmd === "playlist_remove" ||
          cmd === "playlist_sort" ||
          cmd === "playlist_reverse",
      ),
    ).toHaveLength(0);
    expect(lib.sortBusy).toBe(false);
    expect(lib.playlistItems).toEqual([entryA0]);
    expect(lib.va.playlists[0].itemCount).toBe(1);

    // 同期中に別プレイリスト B へ切替えた場合、B に対する削除・ソートは許可される
    await lib.selectPlaylist(plB);
    expect(lib.selectedId).toBe(2);
    expect(lib.playlistItems[0].videoId).toBe("vidB0000001");

    await lib.removeItem(entryB0);
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "playlist_remove"),
    ).toHaveLength(1);
    expect(lib.playlistItems).toEqual([entryB1]);
    expect(lib.va.playlists[1].itemCount).toBe(1);

    await lib.sortByPublished();
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "playlist_sort"),
    ).toHaveLength(1);

    syncGate.resolve({ playlist: plAAfter, addedCount: 1 });
    await first;

    expect(lib.syncingId).toBeNull();
    // 一覧メタは更新されるが、表示中の PL B の項目は上書きされない
    expect(lib.va.playlists[0]).toEqual(plAAfter);
    expect(lib.selectedId).toBe(2);
    expect(lib.playlistItems.map((i) => i.videoId)).toEqual(["vidB0000001", "vidB0000002"]);

    // 削除処理の飛行中は同一プレイリストへの syncPlaylist を抑止し、
    // 削除確定時の ++itemsReq で飛行中の項目再取得を無効化する
    await lib.selectPlaylist(plA);
    const staleLoad = deferred<PlaylistEntry[]>();
    invokeMock.mockImplementationOnce(() => staleLoad.promise);
    const loading = lib.loadMoreItems();

    blockRemove = true;
    const removing = lib.removeItem(entryA0);
    await lib.syncPlaylist();
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "playlist_sync"),
    ).toHaveLength(1);

    removeGate.resolve(entryA0);
    await removing;
    staleLoad.resolve([makeEntry(9, "vidStale001")]);
    await loading;

    expect(lib.playlistItems).toEqual([]);
    expect(lib.va.playlists[0].itemCount).toBe(1);

    // 失敗時は syncFailed トーストを出し、syncingId を解除する
    invokeMock.mockImplementationOnce(() => Promise.reject(new Error("boom")));
    await lib.syncPlaylist();
    expect(lib.syncingId).toBeNull();
    expect(notifyMock).toHaveBeenLastCalledWith(
      t("library.playlist.syncFailed", { message: "boom" }),
    );
  });

  it("PS-04 大量追加（>100 件）のページング維持と空一覧からの同期反映", async () => {
    const emptyPl = makePlaylist({ id: 30, itemCount: 0 });
    const updatedPl = makePlaylist({
      id: 30,
      itemCount: 120,
      syncedAt: "2026-11-27T16:00:00+00:00",
    });
    const firstPage = Array.from({ length: 100 }, (_, i) =>
      makeEntry(i, `big${String(i).padStart(8, "0")}`),
    );
    const secondPage = Array.from({ length: 20 }, (_, i) =>
      makeEntry(100 + i, `big${String(100 + i).padStart(8, "0")}`),
    );

    invokeMock.mockImplementation(
      (cmd: string, args?: { afterPosition?: number | null; limit?: number | null }) => {
        if (cmd === "playlist_items") {
          if (args?.afterPosition === null && args?.limit === 100 && libInitialized) {
            return Promise.resolve(firstPage);
          }
          if (args?.afterPosition === 99 && args?.limit === 100) {
            return Promise.resolve(secondPage);
          }
          return Promise.resolve([]);
        }
        if (cmd === "playlist_sync") {
          return Promise.resolve({ playlist: updatedPl, addedCount: 120 });
        }
        return Promise.resolve(null);
      },
    );

    let libInitialized = false;
    const lib = createSession([emptyPl]);
    await lib.selectPlaylist(emptyPl);
    expect(lib.playlistItems).toEqual([]);
    expect(lib.plHasMore).toBe(false);

    libInitialized = true;
    await lib.syncPlaylist();

    expect(lib.playlistItems).toHaveLength(100);
    expect(lib.plHasMore).toBe(true);

    await lib.loadMoreItems();
    expect(lib.playlistItems).toHaveLength(120);
    expect(lib.plHasMore).toBe(false);
  });

  describe("PS-05 100 件ちょうどのプレイリストで末尾削除後に同期した行が一覧に表示される", () => {
    const midA = makeEntry(0, "midA0000001");
    const midB = makeEntry(1, "midB0000002");
    const midC = makeEntry(2, "midC0000003");
    const midPlBefore = makePlaylist({ id: 42, itemCount: 3 });
    const midPlAfterSync = makePlaylist({
      id: 42,
      itemCount: 3,
      syncedAt: "2026-11-27T18:10:00+00:00",
    });

    const bigInitial = Array.from({ length: 100 }, (_, i) =>
      makeEntry(
        i,
        i === 99 ? "bigOrig99" : `bigR${String(i).padStart(7, "0")}`,
      ),
    );
    const bigOrig99 = bigInitial[99];
    const bigSyncedItems = makeEntries(150, "bigS", 99);
    const bigRestoredOrig99 = makeEntry(249, "bigOrig99");
    const bigReloadPage = [
      ...bigInitial.slice(0, 99),
      ...bigSyncedItems.slice(0, 100),
    ];
    const bigTailPage = [...bigSyncedItems.slice(100), bigRestoredOrig99];
    const bigPlBefore = makePlaylist({ id: 43, itemCount: 100 });
    const bigPlAfterSync = makePlaylist({
      id: 43,
      itemCount: 249,
      syncedAt: "2026-11-27T18:20:00+00:00",
    });

    const twoPageAll = makeEntries(199, "twoP");
    const twoPageFirst = twoPageAll.slice(0, 100);
    const twoPageSecond = twoPageAll.slice(100);
    const twoPageItem150 = twoPageAll[150];

    it("100 件ちょうどのプレイリストで末尾削除後に同期した行が一覧に表示される", async () => {
      const initial100 = makeEntries(100, "exact");
      const syncedNew = makeEntry(99, "syncedAtPos99");
      const afterSync100 = [...initial100.slice(0, 99), syncedNew];

      const plBefore = makePlaylist({ id: 40, itemCount: 100 });
      const plAfter = makePlaylist({
        id: 40,
        itemCount: 100,
        syncedAt: "2026-11-27T17:00:00+00:00",
      });

      let synced = false;
      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            if (args?.afterPosition === null && !synced) {
              return Promise.resolve(initial100);
            }
            if (args?.afterPosition === null && synced) {
              return Promise.resolve(afterSync100);
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") {
            return Promise.resolve(initial100[99]);
          }
          if (cmd === "playlist_sync") {
            synced = true;
            return Promise.resolve({ playlist: plAfter, addedCount: 1 });
          }
          return Promise.resolve(null);
        },
      );

      const lib = createSession([plBefore]);
      await lib.selectPlaylist(plBefore);
      expect(lib.playlistItems).toHaveLength(100);
      expect(lib.plHasMore).toBe(true);

      // 末尾（position=99）を削除したあと同期を実行し、同じ position=99 に追記された行が表示されること
      await lib.removeItem(initial100[99]);
      expect(lib.playlistItems).toHaveLength(99);
      expect(lib.plHasMore).toBe(true);

      await lib.syncPlaylist();

      expect(lib.playlistItems).toHaveLength(100);
      expect(lib.playlistItems[99]).toEqual(syncedNew);
      expect(lib.plHasMore).toBe(false);
    });

    it("同期の再取得中に取り消しを実行しても syncReloadPromise 完了まで UI 反映を待機し再取得と復元の双方が欠落しない", async () => {
      const raceInitial = Array.from({ length: 100 }, (_, i) =>
        makeEntry(
          i,
          i === 99 ? "orig99" : `race${String(i).padStart(7, "0")}`,
        ),
      );
      const orig99 = raceInitial[99];
      const syncedPos99 = makeEntry(99, "syncedPos99");
      const restoredOrig99 = makeEntry(100, "orig99");
      const raceAfterSync = [...raceInitial.slice(0, 99), syncedPos99];
      const racePlBefore = makePlaylist({ id: 41, itemCount: 100 });
      const racePlAfter = makePlaylist({
        id: 41,
        itemCount: 100,
        syncedAt: "2026-11-27T18:00:00+00:00",
      });

      const reloadDef = deferred<PlaylistEntry[]>();
      const restoreDef = deferred<PlaylistEntry>();
      let raceSynced = false;
      let syncCallCount = 0;
      let restoreCallCount = 0;

      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            if (args?.afterPosition === null && !raceSynced) {
              return Promise.resolve(raceInitial);
            }
            if (args?.afterPosition === null && raceSynced) {
              return reloadDef.promise;
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") {
            return Promise.resolve(orig99);
          }
          if (cmd === "playlist_sync") {
            syncCallCount += 1;
            raceSynced = true;
            return Promise.resolve({ playlist: racePlAfter, addedCount: 1 });
          }
          if (cmd === "playlist_item_restore") {
            restoreCallCount += 1;
            return restoreDef.promise;
          }
          return Promise.resolve(null);
        },
      );

      const raceLib = createSession([racePlBefore]);
      await raceLib.selectPlaylist(racePlBefore);
      expect(raceLib.playlistItems).toHaveLength(100);
      expect(raceLib.plHasMore).toBe(true);

      const undoRun = await removeAndTakeUndo(raceLib, orig99);

      // syncPlaylist が playlist_sync 完了後に playlist_items 再取得を待機している間に Undo を発火する
      const syncTask = raceLib.syncPlaylist();
      await vi.waitFor(() => expect(raceSynced).toBe(true));

      undoRun();
      await vi.waitFor(() => expect(restoreCallCount).toBe(1));
      expect(raceLib.restoring).toBe(true);

      // 復元 IPC が返っても syncReloadPromise が終わるまで ++itemsReq せず待機し、
      // 復元中の再同期も抑止される
      restoreDef.resolve(restoredOrig99);
      await Promise.resolve();
      await Promise.resolve();
      expect(raceLib.playlistItems).toHaveLength(99);
      await raceLib.syncPlaylist();
      expect(syncCallCount).toBe(1);

      reloadDef.resolve(raceAfterSync);
      await syncTask;
      await vi.waitFor(() => expect(raceLib.playlistItems).toHaveLength(101));
      expect(raceLib.playlistItems[99]).toEqual(syncedPos99);
      expect(raceLib.playlistItems[100]).toEqual(restoredOrig99);
      expect(raceLib.va.playlists[0].itemCount).toBe(101);
      expect(raceLib.plHasMore).toBe(false);
      expect(raceLib.restoring).toBe(false);
    });

    it("同期のリモート取得中に中間削除を取り消したときは同期完了を待たずに復元を開始し同動画再取得時も itemCount を二重加算しない", async () => {
      const midSyncDef = deferred<PlaylistSyncOutcome>();
      const midReloadDef = deferred<PlaylistEntry[]>();
      const midRestoreDef = deferred<PlaylistEntry>();
      let midSynced = false;
      let midRestoreCalls = 0;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") {
          return midSynced
            ? midReloadDef.promise
            : Promise.resolve([midA, midB, midC]);
        }
        if (cmd === "playlist_remove") {
          return Promise.resolve(midB);
        }
        if (cmd === "playlist_sync") {
          midSynced = true;
          return midSyncDef.promise;
        }
        if (cmd === "playlist_item_restore") {
          midRestoreCalls += 1;
          return midRestoreDef.promise;
        }
        if (cmd === "playlist_list") {
          return Promise.resolve([midPlAfterSync]);
        }
        return Promise.resolve(null);
      });

      const midLib = createSession([midPlBefore]);
      await midLib.selectPlaylist(midPlBefore);
      const midUndoRun = await removeAndTakeUndo(midLib, midB);

      const midSyncTask = midLib.syncPlaylist();
      midUndoRun();
      await vi.waitFor(() => expect(midRestoreCalls).toBe(1));
      expect(midLib.restoring).toBe(true);

      midSyncDef.resolve({ playlist: midPlAfterSync, addedCount: 1 });
      await vi.waitFor(() =>
        expect(
          invokeMock.mock.calls.filter(([c]) => c === "playlist_items").length,
        ).toBe(2),
      );
      midReloadDef.resolve([midA, midC, makeEntry(3, "midB0000002")]);
      await midSyncTask;

      midRestoreDef.resolve(makeEntry(3, "midB0000002"));
      await vi.waitFor(() => expect(midLib.restoring).toBe(false));
      expect(midLib.playlistItems.map((i) => i.videoId)).toEqual([
        "midA0000001",
        "midC0000003",
        "midB0000002",
      ]);
      expect(midLib.playlistItems[2].position).toBe(3);
      expect(midLib.va.playlists[0].itemCount).toBe(3);
    });

    it("同期のリモート取得中に削除取り消しが先に確定したときは元の position へ戻り後続の同期完了後も元の並びと件数を保つ", async () => {
      const undoFirstSyncDef = deferred<PlaylistSyncOutcome>();
      const undoFirstRestoreDef = deferred<PlaylistEntry>();
      let undoFirstSyncCalls = 0;
      let undoFirstRestoreCalls = 0;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") {
          return Promise.resolve([midA, midB, midC]);
        }
        if (cmd === "playlist_remove") {
          return Promise.resolve(midB);
        }
        if (cmd === "playlist_sync") {
          undoFirstSyncCalls += 1;
          return undoFirstSyncDef.promise;
        }
        if (cmd === "playlist_item_restore") {
          undoFirstRestoreCalls += 1;
          return undoFirstRestoreDef.promise;
        }
        return Promise.resolve(null);
      });

      const undoFirstLib = createSession([midPlBefore]);
      await undoFirstLib.selectPlaylist(midPlBefore);
      const undoFirstRun = await removeAndTakeUndo(undoFirstLib, midB);

      const undoFirstSyncTask = undoFirstLib.syncPlaylist();
      await vi.waitFor(() => expect(undoFirstSyncCalls).toBe(1));
      undoFirstRun();
      await vi.waitFor(() => expect(undoFirstRestoreCalls).toBe(1));

      undoFirstRestoreDef.resolve(midB);
      await vi.waitFor(() => expect(undoFirstLib.restoring).toBe(false));
      expect(undoFirstLib.playlistItems.map((i) => i.videoId)).toEqual([
        "midA0000001",
        "midB0000002",
        "midC0000003",
      ]);
      expect(undoFirstLib.playlistItems.map((i) => i.position)).toEqual([
        0, 1, 2,
      ]);
      expect(undoFirstLib.va.playlists[0].itemCount).toBe(3);

      undoFirstSyncDef.resolve({ playlist: midPlAfterSync, addedCount: 0 });
      await undoFirstSyncTask;
      expect(undoFirstLib.playlistItems.map((i) => i.videoId)).toEqual([
        "midA0000001",
        "midB0000002",
        "midC0000003",
      ]);
      expect(undoFirstLib.playlistItems.map((i) => i.position)).toEqual([
        0, 1, 2,
      ]);
      expect(undoFirstLib.va.playlists[0].itemCount).toBe(3);
      expect(undoFirstLib.va.playlists[0].syncedAt).toBe(
        midPlAfterSync.syncedAt,
      );
    });

    it("大量同期の再取得中に Undo しても plTailPos を未読末尾の先へ進めず loadMoreItems が後続ページを飛ばさない", async () => {
      const bigReloadDef = deferred<PlaylistEntry[]>();
      const bigRestoreDef = deferred<PlaylistEntry>();
      let bigSynced = false;
      let bigRestoreCalls = 0;

      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            if (args?.afterPosition === null && !bigSynced) {
              return Promise.resolve(bigInitial);
            }
            if (args?.afterPosition === null && bigSynced) {
              return bigReloadDef.promise;
            }
            if (args?.afterPosition === 198) {
              return Promise.resolve(bigTailPage);
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") {
            return Promise.resolve(bigOrig99);
          }
          if (cmd === "playlist_sync") {
            bigSynced = true;
            return Promise.resolve({
              playlist: bigPlAfterSync,
              addedCount: 150,
            });
          }
          if (cmd === "playlist_item_restore") {
            bigRestoreCalls += 1;
            return bigRestoreDef.promise;
          }
          return Promise.resolve(null);
        },
      );

      const bigLib = createSession([bigPlBefore]);
      await bigLib.selectPlaylist(bigPlBefore);
      const bigUndoRun = await removeAndTakeUndo(bigLib, bigOrig99);

      const bigSyncTask = bigLib.syncPlaylist();
      await vi.waitFor(() => expect(bigSynced).toBe(true));

      bigUndoRun();
      await vi.waitFor(() => expect(bigRestoreCalls).toBe(1));
      bigRestoreDef.resolve(bigRestoredOrig99);
      await Promise.resolve();

      bigReloadDef.resolve(bigReloadPage);
      await bigSyncTask;
      await vi.waitFor(() => expect(bigLib.restoring).toBe(false));

      expect(bigLib.playlistItems).toHaveLength(199);
      expect(bigLib.playlistItems[198].position).toBe(198);
      expect(bigLib.plHasMore).toBe(true);
      expect(bigLib.va.playlists[0].itemCount).toBe(250);

      await bigLib.loadMoreItems();
      expect(bigLib.playlistItems).toHaveLength(250);
      expect(bigLib.playlistItems[199].position).toBe(199);
      expect(bigLib.playlistItems[249]).toEqual(bigRestoredOrig99);
      expect(bigLib.plHasMore).toBe(false);
    });

    it("Undo 開始後に再取得が復元より先に完了しても initialReload により plTailPos を進めず loadMoreItems が欠落しない", async () => {
      const bigRevReloadDef = deferred<PlaylistEntry[]>();
      const bigRevRestoreDef = deferred<PlaylistEntry>();
      let bigRevSynced = false;
      let bigRevRestoreCalls = 0;

      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            if (args?.afterPosition === null && !bigRevSynced) {
              return Promise.resolve(bigInitial);
            }
            if (args?.afterPosition === null && bigRevSynced) {
              return bigRevReloadDef.promise;
            }
            if (args?.afterPosition === 198) {
              return Promise.resolve(bigTailPage);
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") {
            return Promise.resolve(bigOrig99);
          }
          if (cmd === "playlist_sync") {
            bigRevSynced = true;
            return Promise.resolve({
              playlist: bigPlAfterSync,
              addedCount: 150,
            });
          }
          if (cmd === "playlist_item_restore") {
            bigRevRestoreCalls += 1;
            return bigRevRestoreDef.promise;
          }
          return Promise.resolve(null);
        },
      );

      const bigRevLib = createSession([bigPlBefore]);
      await bigRevLib.selectPlaylist(bigPlBefore);
      const bigRevUndoRun = await removeAndTakeUndo(bigRevLib, bigOrig99);

      const bigRevSyncTask = bigRevLib.syncPlaylist();
      await vi.waitFor(() => expect(bigRevSynced).toBe(true));

      bigRevUndoRun();
      await vi.waitFor(() => expect(bigRevRestoreCalls).toBe(1));

      bigRevReloadDef.resolve(bigReloadPage);
      await bigRevSyncTask;
      expect(bigRevLib.syncingId).toBeNull();

      bigRevRestoreDef.resolve(bigRestoredOrig99);
      await vi.waitFor(() => expect(bigRevLib.restoring).toBe(false));

      expect(bigRevLib.playlistItems).toHaveLength(199);
      expect(bigRevLib.playlistItems[198].position).toBe(198);
      expect(bigRevLib.plHasMore).toBe(true);
      expect(bigRevLib.va.playlists[0].itemCount).toBe(250);

      await bigRevLib.loadMoreItems();
      expect(bigRevLib.playlistItems).toHaveLength(250);
      expect(bigRevLib.playlistItems[199].position).toBe(199);
      expect(bigRevLib.playlistItems[249]).toEqual(bigRestoredOrig99);
      expect(bigRevLib.plHasMore).toBe(false);
    });

    it("syncReloadPromise が失敗しても復元成功分のローカル一覧反映と件数更新を維持し restoreFailed トーストを出さない", async () => {
      const failPlBefore = makePlaylist({ id: 44, itemCount: 3 });
      const failPlAfterSync = makePlaylist({
        id: 44,
        itemCount: 3,
        syncedAt: "2026-11-27T18:30:00+00:00",
      });
      const failReloadDef = deferred<PlaylistEntry[]>();
      const failRestoreDef = deferred<PlaylistEntry>();
      let failSynced = false;
      let failRestoreCalls = 0;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") {
          return failSynced
            ? failReloadDef.promise
            : Promise.resolve([midA, midB, midC]);
        }
        if (cmd === "playlist_remove") {
          return Promise.resolve(midC);
        }
        if (cmd === "playlist_sync") {
          failSynced = true;
          return Promise.resolve({ playlist: failPlAfterSync, addedCount: 1 });
        }
        if (cmd === "playlist_item_restore") {
          failRestoreCalls += 1;
          return failRestoreDef.promise;
        }
        return Promise.resolve(null);
      });

      const failLib = createSession([failPlBefore]);
      await failLib.selectPlaylist(failPlBefore);
      const failUndoRun = await removeAndTakeUndo(failLib, midC);

      notifyMock.mockClear();
      const failSyncTask = failLib.syncPlaylist();
      await vi.waitFor(() => expect(failSynced).toBe(true));

      failUndoRun();
      await vi.waitFor(() => expect(failRestoreCalls).toBe(1));
      const failRestoredC = makeEntry(3, "midC0000003");
      failRestoreDef.resolve(failRestoredC);
      await Promise.resolve();

      failReloadDef.reject(new Error("reload failed"));
      await failSyncTask;
      await vi.waitFor(() => expect(failLib.restoring).toBe(false));

      expect(failLib.playlistItems.map((i) => i.videoId)).toEqual([
        "midA0000001",
        "midB0000002",
        "midC0000003",
      ]);
      expect(failLib.va.playlists[0].itemCount).toBe(4);
      expect(failLib.syncingId).toBeNull();
      expect(notifyMock).toHaveBeenCalledWith(t("library.restored"));
      expect(notifyMock).toHaveBeenCalledWith(
        t("library.playlist.syncFailed", { message: "reload failed" }),
      );
      expect(notifyMock).not.toHaveBeenCalledWith(
        t("library.restoreFailed", { message: "reload failed" }),
      );
    });

    it("同期が Undo より先に完了してから残存トーストの Undo を押しても既読ページへ末尾復元項目を差し込まず欠落なく読み込む", async () => {
      let postSyncSynced = false;
      const postSyncAfterPositions: Array<number | null | undefined> = [];

      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            postSyncAfterPositions.push(args?.afterPosition);
            if (args?.afterPosition === null && !postSyncSynced) {
              return Promise.resolve(bigInitial);
            }
            if (args?.afterPosition === null && postSyncSynced) {
              return Promise.resolve(bigReloadPage);
            }
            if (args?.afterPosition === 198) {
              return Promise.resolve(bigTailPage);
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") {
            return Promise.resolve(bigOrig99);
          }
          if (cmd === "playlist_sync") {
            postSyncSynced = true;
            return Promise.resolve({
              playlist: bigPlAfterSync,
              addedCount: 150,
            });
          }
          if (cmd === "playlist_item_restore") {
            return Promise.resolve(bigRestoredOrig99);
          }
          return Promise.resolve(null);
        },
      );

      const postSyncLib = createSession([bigPlBefore]);
      await postSyncLib.selectPlaylist(bigPlBefore);
      const postSyncUndoRun = await removeAndTakeUndo(postSyncLib, bigOrig99);

      await postSyncLib.syncPlaylist();
      expect(postSyncLib.syncingId).toBeNull();
      expect(postSyncLib.playlistItems).toHaveLength(199);
      expect(postSyncLib.playlistItems[198].position).toBe(198);
      expect(postSyncLib.plHasMore).toBe(true);

      postSyncUndoRun();
      await vi.waitFor(() => expect(postSyncLib.restoring).toBe(false));

      expect(postSyncLib.playlistItems).toHaveLength(199);
      expect(postSyncLib.playlistItems[198].position).toBe(198);
      expect(postSyncLib.plHasMore).toBe(true);
      expect(postSyncLib.va.playlists[0].itemCount).toBe(250);

      await postSyncLib.loadMoreItems();
      expect(postSyncAfterPositions.at(-1)).toBe(198);
      expect(postSyncLib.playlistItems).toHaveLength(250);
      expect(postSyncLib.playlistItems[199].position).toBe(199);
      expect(postSyncLib.playlistItems[249]).toEqual(bigRestoredOrig99);
      expect(postSyncLib.plHasMore).toBe(false);
    });

    it("2 ページ目を削除後に 1 ページ目へ再取得された状態で残存トーストの Undo を実行しても次ページを飛ばさずに読み込む", async () => {
      const twoPageAfterPositions: Array<number | null | undefined> = [];
      let twoPageRemoved = false;

      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            twoPageAfterPositions.push(args?.afterPosition);
            if (args?.afterPosition === null) {
              return Promise.resolve(twoPageFirst);
            }
            if (args?.afterPosition === 99) {
              return Promise.resolve(
                twoPageRemoved
                  ? twoPageSecond.filter((i) => i.position !== 150)
                  : twoPageSecond,
              );
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") {
            twoPageRemoved = true;
            return Promise.resolve(twoPageItem150);
          }
          if (cmd === "playlist_sync") {
            return Promise.resolve({
              playlist: makePlaylist({
                id: 45,
                itemCount: 198,
                syncedAt: "2026-11-27T18:40:00+00:00",
              }),
              addedCount: 0,
            });
          }
          if (cmd === "playlist_item_restore") {
            twoPageRemoved = false;
            return Promise.resolve(twoPageItem150);
          }
          return Promise.resolve(null);
        },
      );

      const twoPagePl = makePlaylist({ id: 45, itemCount: 199 });
      const twoPageLib = createSession([twoPagePl]);
      await twoPageLib.selectPlaylist(twoPagePl);
      await twoPageLib.loadMoreItems();
      expect(twoPageLib.playlistItems).toHaveLength(199);
      expect(twoPageLib.plHasMore).toBe(false);

      const twoPageUndoRun = await removeAndTakeUndo(twoPageLib, twoPageItem150);

      await twoPageLib.selectPlaylist(twoPagePl);
      await twoPageLib.syncPlaylist();
      expect(twoPageLib.playlistItems).toHaveLength(100);
      expect(twoPageLib.plHasMore).toBe(true);

      twoPageUndoRun();
      await vi.waitFor(() => expect(twoPageLib.restoring).toBe(false));

      expect(twoPageLib.playlistItems).toHaveLength(100);
      expect(twoPageLib.playlistItems[99].position).toBe(99);
      expect(twoPageLib.plHasMore).toBe(true);
      expect(twoPageLib.va.playlists[0].itemCount).toBe(199);

      await twoPageLib.loadMoreItems();
      expect(twoPageAfterPositions.at(-1)).toBe(99);
      expect(twoPageLib.playlistItems).toHaveLength(199);
      expect(twoPageLib.playlistItems[100].position).toBe(100);
      expect(twoPageLib.playlistItems[150]).toEqual(twoPageItem150);
      expect(twoPageLib.plHasMore).toBe(false);
    });

    it("通常末尾削除の直後に Undo したら元位置が既読ページへ戻り loadMoreItems が重複なく読み込む", async () => {
      const directUndoAfterPositions: Array<number | null | undefined> = [];
      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            directUndoAfterPositions.push(args?.afterPosition);
            if (args?.afterPosition === null) return Promise.resolve(twoPageFirst);
            if (args?.afterPosition === 99) return Promise.resolve(twoPageSecond);
            return Promise.resolve([]);
          }
          if (cmd === "playlist_remove") return Promise.resolve(twoPageFirst[99]);
          if (cmd === "playlist_item_restore") return Promise.resolve(twoPageFirst[99]);
          return Promise.resolve(null);
        },
      );
      const directUndoPl = makePlaylist({ id: 46, itemCount: 199 });
      const directUndoLib = createSession([directUndoPl]);
      await directUndoLib.selectPlaylist(directUndoPl);
      const directUndoRun = await removeAndTakeUndo(
        directUndoLib,
        twoPageFirst[99],
      );
      directUndoRun();
      await vi.waitFor(() => expect(directUndoLib.restoring).toBe(false));
      expect(directUndoLib.playlistItems).toHaveLength(100);
      expect(directUndoLib.playlistItems[99]).toEqual(twoPageFirst[99]);
      await directUndoLib.loadMoreItems();
      expect(directUndoAfterPositions.at(-1)).toBe(99);
      expect(directUndoLib.playlistItems).toHaveLength(199);
      expect(directUndoLib.plHasMore).toBe(false);
    });
  });

  describe("PS-06 ページング競合・削除復元完了逆転・再選択後復元・新規作成時の状態初期化", () => {
    const page100 = makeEntries(100, "pb");
    const pageTail50 = makeEntries(50, "pb", 100);
    const syncedExtra5 = makeEntries(5, "pb", 150);
    const pbPlBefore = makePlaylist({ id: 50, itemCount: 150 });
    const pbPlAfter = makePlaylist({
      id: 50,
      itemCount: 155,
      syncedAt: "2026-11-27T19:00:00+00:00",
    });
    const a1Items = makeEntries(10, "pa1_");

    it("loadMoreItems 実行中の syncPlaylist はスキップされ完了後に全件読み込みできる", async () => {
      const loadMoreDef = deferred<PlaylistEntry[]>();
      const syncDef = deferred<PlaylistSyncOutcome>();
      let pbSyncCalls = 0;
      let pbTailLoaded = false;

      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            if (args?.afterPosition === null) return Promise.resolve(page100);
            if (args?.afterPosition === 99 && !pbTailLoaded) {
              pbTailLoaded = true;
              return loadMoreDef.promise;
            }
            if (args?.afterPosition === 99) {
              return Promise.resolve([...pageTail50, ...syncedExtra5]);
            }
            return Promise.resolve([]);
          }
          if (cmd === "playlist_sync") {
            pbSyncCalls += 1;
            return syncDef.promise;
          }
          return Promise.resolve(null);
        },
      );

      const pbLib = createSession([pbPlBefore]);
      await pbLib.selectPlaylist(pbPlBefore);
      expect(pbLib.plHasMore).toBe(true);

      const loadTask = pbLib.loadMoreItems();
      expect(pbLib.plLoadingMore).toBe(true);
      await pbLib.syncPlaylist();
      expect(pbSyncCalls).toBe(0);

      loadMoreDef.resolve(pageTail50);
      await loadTask;
      expect(pbLib.plLoadingMore).toBe(false);
      expect(pbLib.playlistItems).toHaveLength(150);
      expect(pbLib.plHasMore).toBe(false);
    });

    it("syncPlaylist 実行中の loadMoreItems はスキップされ完了後に追記分を取り込める", async () => {
      const pb2SyncDef = deferred<PlaylistSyncOutcome>();
      let pb2LoadMoreCalls = 0;
      let pb2Synced = false;
      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            if (args?.afterPosition === null) return Promise.resolve(page100);
            pb2LoadMoreCalls += 1;
            return Promise.resolve(
              pb2Synced ? [...pageTail50, ...syncedExtra5] : pageTail50,
            );
          }
          if (cmd === "playlist_sync") {
            pb2Synced = true;
            return pb2SyncDef.promise;
          }
          return Promise.resolve(null);
        },
      );

      const pb2Lib = createSession([pbPlBefore]);
      await pb2Lib.selectPlaylist(pbPlBefore);
      const pb2SyncTask = pb2Lib.syncPlaylist();
      expect(pb2Lib.syncingId).toBe(50);
      await pb2Lib.loadMoreItems();
      expect(pb2LoadMoreCalls).toBe(0);

      pb2SyncDef.resolve({ playlist: pbPlAfter, addedCount: 5 });
      await pb2SyncTask;
      expect(pb2Lib.plHasMore).toBe(true);
      await pb2Lib.loadMoreItems();
      expect(pb2LoadMoreCalls).toBe(1);
      expect(pb2Lib.playlistItems).toHaveLength(155);
      expect(pb2Lib.plHasMore).toBe(false);
    });

    it("syncPlaylist addedCount=0 待機中に Undo が先了しても stale itemCount で巻き戻らない", async () => {
      const a1PlInitial = makePlaylist({ id: 51, itemCount: 10 });
      const a1PlStale = makePlaylist({
        id: 51,
        itemCount: 9,
        syncedAt: "2026-11-27T19:10:00+00:00",
      });
      const a1PlFresh = makePlaylist({
        id: 51,
        itemCount: 10,
        syncedAt: "2026-11-27T19:10:00+00:00",
      });
      const a1SyncDef = deferred<PlaylistSyncOutcome>();
      const a1RestoreDef = deferred<PlaylistEntry>();

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") return Promise.resolve(a1Items);
        if (cmd === "playlist_remove") return Promise.resolve(a1Items[9]);
        if (cmd === "playlist_item_restore") return a1RestoreDef.promise;
        if (cmd === "playlist_sync") return a1SyncDef.promise;
        if (cmd === "playlist_list") return Promise.resolve([a1PlFresh]);
        return Promise.resolve(null);
      });

      const a1Lib = createSession([a1PlInitial]);
      await a1Lib.selectPlaylist(a1PlInitial);
      const a1UndoRun = await removeAndTakeUndo(a1Lib, a1Items[9]);
      expect(a1Lib.va.playlists[0].itemCount).toBe(9);

      const a1SyncTask = a1Lib.syncPlaylist();
      a1UndoRun();
      a1RestoreDef.resolve(a1Items[9]);
      await vi.waitFor(() => expect(a1Lib.restoring).toBe(false));
      expect(a1Lib.va.playlists[0].itemCount).toBe(10);

      a1SyncDef.resolve({ playlist: a1PlStale, addedCount: 0 });
      await a1SyncTask;
      expect(a1Lib.playlistItems).toHaveLength(10);
      expect(a1Lib.va.playlists[0].itemCount).toBe(10);
      expect(a1Lib.va.playlists[0].syncedAt).toBe(a1PlFresh.syncedAt);
    });

    it("syncPlaylist addedCount=1 待機中に Undo が先了しても playlist_list で 11 件へ収束する", async () => {
      const a2Added = makeEntry(10, "pa2_added01");
      const a2PlStale = makePlaylist({
        id: 52,
        itemCount: 10,
        syncedAt: "2026-11-27T19:20:00+00:00",
      });
      const a2PlFresh = makePlaylist({
        id: 52,
        itemCount: 11,
        syncedAt: "2026-11-27T19:20:00+00:00",
      });
      const a2SyncDef = deferred<PlaylistSyncOutcome>();
      const a2RestoreDef = deferred<PlaylistEntry>();
      let a2Synced = false;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") {
          return Promise.resolve(a2Synced ? [...a1Items, a2Added] : a1Items);
        }
        if (cmd === "playlist_remove") return Promise.resolve(a1Items[9]);
        if (cmd === "playlist_item_restore") return a2RestoreDef.promise;
        if (cmd === "playlist_sync") {
          a2Synced = true;
          return a2SyncDef.promise;
        }
        if (cmd === "playlist_list") return Promise.resolve([a2PlFresh]);
        return Promise.resolve(null);
      });

      const a2PlInitial = makePlaylist({ id: 52, itemCount: 10 });
      const a2Lib = createSession([a2PlInitial]);
      await a2Lib.selectPlaylist(a2PlInitial);
      const a2UndoRun = await removeAndTakeUndo(a2Lib, a1Items[9]);

      const a2SyncTask = a2Lib.syncPlaylist();
      a2UndoRun();
      a2RestoreDef.resolve(a1Items[9]);
      await vi.waitFor(() => expect(a2Lib.restoring).toBe(false));
      expect(a2Lib.va.playlists[0].itemCount).toBe(10);

      a2SyncDef.resolve({ playlist: a2PlStale, addedCount: 1 });
      await a2SyncTask;
      expect(a2Lib.playlistItems).toHaveLength(11);
      expect(a2Lib.va.playlists[0].itemCount).toBe(11);
    });

    it("Undo 飛行中に selectPlaylist で復元済み項目を再読込しても itemCount + 1 を抑止しない", async () => {
      const iItems = makeEntries(5, "pi_");
      const iPl = makePlaylist({ id: 53, itemCount: 5 });
      const iRestoreDef = deferred<PlaylistEntry>();
      let iRestoredInDb = false;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") {
          return Promise.resolve(iRestoredInDb ? iItems : iItems.slice(0, 4));
        }
        if (cmd === "playlist_remove") return Promise.resolve(iItems[4]);
        if (cmd === "playlist_item_restore") return iRestoreDef.promise;
        return Promise.resolve(null);
      });

      const iLib = createSession([iPl]);
      iRestoredInDb = true;
      await iLib.selectPlaylist(iPl);
      iRestoredInDb = false;
      const iUndoRun = await removeAndTakeUndo(iLib, iItems[4]);
      expect(iLib.va.playlists[0].itemCount).toBe(4);

      iUndoRun();
      iRestoredInDb = true;
      await iLib.selectPlaylist(iPl);
      expect(iLib.playlistItems).toHaveLength(5);

      iRestoreDef.resolve(iItems[4]);
      await vi.waitFor(() => expect(iLib.restoring).toBe(false));
      expect(iLib.playlistItems).toHaveLength(5);
      expect(iLib.va.playlists[0].itemCount).toBe(5);
    });

    it("ページング中のプレイリスト選択後に createPlaylist したら plHasMore が false へ戻る", async () => {
      const createdPl = makePlaylist({
        id: 54,
        name: "New Empty PL",
        itemCount: 0,
        sourceListId: null,
        syncedAt: null,
      });
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") return Promise.resolve(page100);
        if (cmd === "playlist_create") return Promise.resolve(createdPl);
        return Promise.resolve(null);
      });

      const cLib = createSession([pbPlBefore]);
      await cLib.selectPlaylist(pbPlBefore);
      expect(cLib.plHasMore).toBe(true);

      cLib.newPlaylistName = "New Empty PL";
      await cLib.createPlaylist();
      expect(cLib.selectedId).toBe(54);
      expect(cLib.playlistItems).toEqual([]);
      expect(cLib.plHasMore).toBe(false);
    });

    it("同期中の名前変更と一覧並べ替え保存中に syncPlaylist が再取得する際 playlist_reorder_lists 完了を待ってから playlist_list を呼ぶ", async () => {
      const ordPl1 = makePlaylist({ id: 55, name: "First", sortOrder: 0 });
      const ordPl2 = makePlaylist({ id: 56, name: "Second", sortOrder: 1 });
      const ordRenamed1 = makePlaylist({
        id: 55,
        name: "Renamed",
        sortOrder: 1,
        syncedAt: "2026-11-27T19:30:00+00:00",
      });
      const reorderListsDef = deferred<void>();
      const ordSyncDef = deferred<PlaylistSyncOutcome>();
      let ordListCalls = 0;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") return Promise.resolve([]);
        if (cmd === "playlist_reorder_lists") return reorderListsDef.promise;
        if (cmd === "playlist_rename") return Promise.resolve(null);
        if (cmd === "playlist_sync") return ordSyncDef.promise;
        if (cmd === "playlist_list") {
          ordListCalls += 1;
          return Promise.resolve([ordPl2, ordRenamed1]);
        }
        return Promise.resolve(null);
      });

      const ordLib = createSession([ordPl1, ordPl2]);
      await ordLib.selectPlaylist(ordPl1);

      ordLib.moveList(0, 1);
      const ordSyncTask = ordLib.syncPlaylist();
      ordLib.beginRename(ordPl1);
      ordLib.renameText = "Renamed";
      await ordLib.commitRename(ordPl1);

      ordSyncDef.resolve({
        playlist: makePlaylist({
          id: 55,
          name: "First",
          sortOrder: 0,
          syncedAt: "2026-11-27T19:30:00+00:00",
        }),
        addedCount: 0,
      });
      await Promise.resolve();
      await Promise.resolve();
      expect(ordListCalls).toBe(0);

      reorderListsDef.resolve();
      await ordSyncTask;
      expect(ordListCalls).toBe(1);
      expect(ordLib.va.playlists.map((p) => p.id)).toEqual([56, 55]);
      expect(ordLib.va.playlists[1].name).toBe("Renamed");
    });

    it("削除取り消し中に syncPlaylist で一覧更新が起きた場合も playlist_reorder_lists 完了を待ってから playlist_list を呼ぶ", async () => {
      const uoPl1Before = makePlaylist({
        id: 57,
        name: "U1",
        sortOrder: 0,
        itemCount: 2,
      });
      const uoPl2 = makePlaylist({
        id: 58,
        name: "U2",
        sortOrder: 1,
        itemCount: 0,
      });
      const uoPl1AfterSync = makePlaylist({
        id: 57,
        name: "U1",
        sortOrder: 0,
        itemCount: 1,
        syncedAt: "2026-11-27T19:40:00+00:00",
      });
      const uoPl1AfterBoth = makePlaylist({
        id: 57,
        name: "U1",
        sortOrder: 1,
        itemCount: 2,
        syncedAt: "2026-11-27T19:40:00+00:00",
      });
      const uoEntryA = makeEntry(0, "uoA00000001");
      const uoEntryB = makeEntry(1, "uoB00000002");
      const uoSyncDef = deferred<PlaylistSyncOutcome>();
      const uoRestoreDef = deferred<PlaylistEntry>();
      const uoReorderDef = deferred<void>();
      let uoListCalls = 0;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items")
          return Promise.resolve([uoEntryA, uoEntryB]);
        if (cmd === "playlist_remove") return Promise.resolve(uoEntryB);
        if (cmd === "playlist_sync") return uoSyncDef.promise;
        if (cmd === "playlist_item_restore") return uoRestoreDef.promise;
        if (cmd === "playlist_reorder_lists") return uoReorderDef.promise;
        if (cmd === "playlist_list") {
          uoListCalls += 1;
          return Promise.resolve([uoPl2, uoPl1AfterBoth]);
        }
        return Promise.resolve(null);
      });

      const uoLib = createSession([uoPl1Before, uoPl2]);
      await uoLib.selectPlaylist(uoPl1Before);
      const uoUndoRun = await removeAndTakeUndo(uoLib, uoEntryB);

      const uoSyncTask = uoLib.syncPlaylist();
      uoUndoRun();
      uoSyncDef.resolve({ playlist: uoPl1AfterSync, addedCount: 0 });
      await uoSyncTask;

      uoLib.moveList(0, 1);
      uoRestoreDef.resolve(uoEntryB);
      await Promise.resolve();
      await Promise.resolve();
      expect(uoListCalls).toBe(0);

      uoReorderDef.resolve();
      await vi.waitFor(() => expect(uoLib.restoring).toBe(false));
      expect(uoListCalls).toBe(1);
      expect(uoLib.va.playlists.map((p) => p.id)).toEqual([58, 57]);
      expect(uoLib.va.playlists[1].itemCount).toBe(2);
    });
  });

  describe("library-page pure helpers and reorder boundaries", () => {
    it("moveArrayItem は前後移動・同位置・境界外入力を非破壊で処理する", () => {
      const src = ["a", "b", "c"];
      expect(moveArrayItem(src, 0, 2)).toEqual(["b", "c", "a"]);
      expect(moveArrayItem(src, 2, 0)).toEqual(["c", "a", "b"]);
      expect(moveArrayItem(src, 1, 1)).toEqual(["a", "b", "c"]);
      expect(moveArrayItem(src, -1, 1)).toEqual(["a", "b", "c"]);
      expect(moveArrayItem(src, 0, 3)).toEqual(["a", "b", "c"]);
      expect(moveArrayItem([], 0, 0)).toEqual([]);
      expect(src).toEqual(["a", "b", "c"]);
    });

    it("mergeUniquePlaylistItems は既存 videoId を重複排除しつつ順序を保って追記する", () => {
      const existing = [makeEntry(0, "v0"), makeEntry(1, "v1")];
      const incoming = [makeEntry(1, "v1"), makeEntry(2, "v2")];
      expect(mergeUniquePlaylistItems(existing, incoming)).toEqual([
        existing[0],
        existing[1],
        incoming[1],
      ]);
      expect(mergeUniquePlaylistItems([], incoming)).toEqual(incoming);
      expect(mergeUniquePlaylistItems(existing, [])).toEqual(existing);

      const duplicatedIncoming = [
        makeEntry(2, "v2"),
        makeEntry(3, "v2"),
        makeEntry(4, "v3"),
      ];
      expect(mergeUniquePlaylistItems([], duplicatedIncoming)).toEqual([
        duplicatedIncoming[0],
        duplicatedIncoming[2],
      ]);
    });

    it("moveItem と moveList は境界外移動で IPC を呼ばず状態を変えない", async () => {
      const pl1 = makePlaylist({ id: 60, name: "P1", sortOrder: 0, itemCount: 2 });
      const pl2 = makePlaylist({ id: 61, name: "P2", sortOrder: 1, itemCount: 0 });
      const items = [makeEntry(0, "m0"), makeEntry(1, "m1")];
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") return Promise.resolve(items);
        return Promise.resolve(null);
      });

      const lib = createSession([pl1, pl2]);
      await lib.selectPlaylist(pl1);
      invokeMock.mockClear();

      lib.moveItem(0, -1);
      lib.moveItem(1, 1);
      lib.moveList(0, -1);
      lib.moveList(1, 1);

      expect(invokeMock).not.toHaveBeenCalled();
      expect(lib.playlistItems).toEqual(items);
      expect(lib.va.playlists.map((p) => p.id)).toEqual([60, 61]);
    });

    it("loadMoreItems は重複 videoId を除いて追記し plHasMore を更新する", async () => {
      const pl = makePlaylist({ id: 62, itemCount: 102 });
      const page1 = makeEntries(100, "dup");
      const movedExistingEntry = { ...page1[50], position: 100 };
      const page2WithOverlap = [
        movedExistingEntry,
        makeEntry(101, "dup00000100"),
        makeEntry(102, "dup00000101"),
      ];
      invokeMock.mockImplementation(
        (cmd: string, args?: { afterPosition?: number | null }) => {
          if (cmd === "playlist_items") {
            return Promise.resolve(
              args?.afterPosition === null ? page1 : page2WithOverlap,
            );
          }
          return Promise.resolve(null);
        },
      );

      const lib = createSession([pl]);
      await lib.selectPlaylist(pl);
      expect(lib.plHasMore).toBe(true);

      await lib.loadMoreItems();
      expect(lib.playlistItems).toHaveLength(102);
      expect(lib.playlistItems.at(-1)?.videoId).toBe("dup00000101");
      expect(lib.plHasMore).toBe(false);
    });

    it("deletePlaylist は選択中プレイリストの項目一覧とページング状態を初期化する", async () => {
      const pl = makePlaylist({ id: 63, itemCount: 100 });
      const page1 = makeEntries(100, "del");
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "playlist_items") return Promise.resolve(page1);
        return Promise.resolve(null);
      });

      const lib = createSession([pl]);
      await lib.selectPlaylist(pl);
      expect(lib.selectedId).toBe(63);
      expect(lib.playlistItems).toHaveLength(100);
      expect(lib.plHasMore).toBe(true);

      await lib.deletePlaylist(pl);
      expect(lib.selectedId).toBeNull();
      expect(lib.playlistItems).toEqual([]);
      expect(lib.plHasMore).toBe(false);
    });

    it("setSearchQuery と setHistoryQuery はデバウンス・空白即時リセット・dispose キャンセルを守る", async () => {
      vi.useFakeTimers();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "library_search") {
          return Promise.resolve([
            {
              source: "history",
              videoId: "s0000000001",
              title: "Search Hit",
              channelId: "UC0000000000000000000001",
              channelTitle: "Channel",
              thumbnailUrl: null,
              publishedAt: null,
              lastWatchedAt: null,
              playlistNames: [],
            },
          ]);
        }
        if (cmd === "history_list") {
          return Promise.resolve({ items: [], nextCursor: null });
        }
        return Promise.resolve(null);
      });

      const lib = createSession([]);
      lib.setSearchQuery("abc");
      expect(invokeMock).not.toHaveBeenCalled();

      await vi.advanceTimersByTimeAsync(180);
      expect(invokeMock).toHaveBeenCalledWith("library_search", {
        query: "abc",
        limit: 200,
      });
      expect(lib.searchItems).toHaveLength(1);

      lib.setSearchQuery("   ");
      expect(lib.searchItems).toEqual([]);

      invokeMock.mockClear();
      lib.setHistoryQuery("first");
      lib.setHistoryQuery("second");
      await vi.advanceTimersByTimeAsync(180);
      expect(invokeMock).toHaveBeenCalledTimes(1);
      expect(invokeMock).toHaveBeenLastCalledWith("history_list", {
        cursor: null,
        query: "second",
        limit: 500,
      });

      invokeMock.mockClear();
      lib.setHistoryQuery("   ");
      expect(invokeMock).toHaveBeenCalledTimes(1);
      expect(invokeMock).toHaveBeenLastCalledWith("history_list", {
        cursor: null,
        query: "   ",
        limit: 500,
      });

      invokeMock.mockClear();
      lib.setHistoryQuery("pending-history");
      lib.setSearchQuery("pending");
      lib.dispose();
      await vi.advanceTimersByTimeAsync(180);
      expect(invokeMock).not.toHaveBeenCalled();
    });
  });
});
