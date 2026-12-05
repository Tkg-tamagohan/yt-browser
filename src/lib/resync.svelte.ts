// WebView2 復帰時の `app://resync` 購読と各ドメインへの差分再取得ディスパッチ
// （Phase 3C / Issue #243・決定 D）。

import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { refreshLiveWaits } from "$lib/livewait.svelte";
import { resyncPlayers } from "$lib/players.svelte";
import {
  dispatchResyncDomains,
  type AppResyncPayload,
} from "$lib/resync-logic";

const feedResyncHandlers = new Set<() => void>();

/// フィード画面がマウント中だけ `app://resync` の `feed` ドメイン再取得を受け取るフックを登録する。
export function registerFeedResyncHandler(handler: () => void): () => void {
  feedResyncHandlers.add(handler);
  return () => {
    feedResyncHandlers.delete(handler);
  };
}

/// メインウィンドウのレイアウトで `app://resync` を購読し、dirty ドメインのみ差分再取得させる。
export function initAppResync(): () => void {
  let disposed = false;
  let unlisten: UnlistenFn | null = null;

  void listen<AppResyncPayload>("app://resync", (ev) => {
    if (disposed) return;
    void dispatchResyncDomains(ev.payload, {
      feed: () => {
        for (const handler of feedResyncHandlers) {
          handler();
        }
      },
      live: () => {
        void refreshLiveWaits();
      },
      player: () => {
        void resyncPlayers();
      },
    });
  })
    .then((u) => {
      if (disposed) {
        u();
      } else {
        unlisten = u;
      }
    })
    .catch(() => {
      // イベント購読失敗時は各画面の通常操作で復帰可能
    });

  return () => {
    disposed = true;
    unlisten?.();
    unlisten = null;
  };
}
