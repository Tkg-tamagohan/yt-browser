// Phase 0 計測フック（Issue #236 / M3・M6）。
// `DOMContentLoaded` 到達時に Rust 側の `perf_mark` コマンドへ 1 回だけ通知する。
// `YB_PERF_LOG=1` 未指定時はバックエンド側で即座に `enabled: false` を返して何もしない。
// `YB_PERF_M6_ITEMS` 指定時のみ、OS 非依存（WebView2 / WebKitGTK 共通）で
// `/feed` 一覧初回レンダリング時間を `performance.measure` で計測して記録する。

import { invoke } from "@tauri-apps/api/core";

export interface PerfMarkResponse {
  enabled: boolean;
  m6Items: number | null;
  m6Runs: number | null;
}

let domReadySent = false;

function waitForCondition(
  predicate: () => boolean,
  timeoutMs: number,
): Promise<boolean> {
  return new Promise((resolve) => {
    const deadline = performance.now() + timeoutMs;
    const poll = () => {
      if (predicate()) {
        resolve(true);
        return;
      }
      if (performance.now() >= deadline) {
        resolve(false);
        return;
      }
      requestAnimationFrame(poll);
    };
    requestAnimationFrame(poll);
  });
}

function nextTwoFrames(): Promise<void> {
  return new Promise((resolve) => {
    requestAnimationFrame(() => {
      requestAnimationFrame(() => resolve());
    });
  });
}

async function runM6FeedRenderBenchmark(
  itemCount: number,
  runs: number,
): Promise<void> {
  const navReady = await waitForCondition(
    () => document.querySelector("nav.app-nav") !== null,
    30_000,
  );
  if (!navReady) {
    await invoke<PerfMarkResponse>("perf_mark", {
      phase: "m6_error",
      clientMs: null,
    }).catch(() => {});
    return;
  }

  for (let i = 0; i < runs; i++) {
    const homeLink = document.querySelector<HTMLAnchorElement>(
      'nav.app-nav a[href="/"]',
    );
    if (!homeLink) {
      await invoke<PerfMarkResponse>("perf_mark", {
        phase: "m6_error",
        clientMs: null,
      }).catch(() => {});
      return;
    }
    homeLink.click();
    const homeReady = await waitForCondition(
      () =>
        document.querySelector("main.container .play-form") !== null &&
        document.getElementsByClassName("vr").length === 0,
      15_000,
    );
    if (!homeReady) {
      await invoke<PerfMarkResponse>("perf_mark", {
        phase: "m6_error",
        clientMs: null,
      }).catch(() => {});
      return;
    }

    performance.clearMarks("m6-start");
    performance.clearMarks("m6-end");
    performance.clearMeasures("m6-render");
    performance.mark("m6-start");

    const feedLink = document.querySelector<HTMLAnchorElement>(
      'nav.app-nav a[href="/feed"]',
    );
    if (!feedLink) {
      await invoke<PerfMarkResponse>("perf_mark", {
        phase: "m6_error",
        clientMs: null,
      }).catch(() => {});
      return;
    }
    feedLink.click();

    const rowsReady = await waitForCondition(
      () => document.getElementsByClassName("vr").length >= itemCount,
      20_000,
    );
    if (!rowsReady) {
      await invoke<PerfMarkResponse>("perf_mark", {
        phase: "m6_error",
        clientMs: null,
      }).catch(() => {});
      return;
    }

    // レイアウト確定と次フレームペイント完了を待つ
    void document.body.offsetHeight;
    await nextTwoFrames();
    performance.mark("m6-end");
    const measure = performance.measure("m6-render", "m6-start", "m6-end");
    await invoke<PerfMarkResponse>("perf_mark", {
      phase: "m6_feed_render",
      clientMs: measure.duration,
    }).catch(() => {});
  }

  await invoke<PerfMarkResponse>("perf_mark", {
    phase: "m6_done",
    clientMs: null,
  }).catch(() => {});
}

/**
 * `DOMContentLoaded` 到達をバックエンドへ記録する（1 プロセスにつき 1 回のみ）。
 * `onPerfStatus` はバックエンド応答の `enabled` を受け取る（計測時は自動更新抑止に使う）。
 */
export function markDomContentLoaded(
  onPerfStatus?: (enabled: boolean) => void,
): void {
  if (domReadySent || typeof document === "undefined") {
    return;
  }
  const send = () => {
    if (domReadySent) return;
    domReadySent = true;
    const clientMs =
      typeof performance !== "undefined" ? performance.now() : undefined;
    void invoke<PerfMarkResponse>("perf_mark", {
      phase: "dom_content_loaded",
      clientMs: clientMs ?? null,
    })
      .then((res) => {
        const enabled = Boolean(res?.enabled);
        onPerfStatus?.(enabled);
        if (enabled && res?.m6Items && res.m6Items > 0) {
          void runM6FeedRenderBenchmark(res.m6Items, res.m6Runs ?? 5);
        }
      })
      .catch(() => {
        // Tauri ランタイム外（テスト等）では計測無効として扱う
        onPerfStatus?.(false);
      });
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", send, { once: true });
  } else {
    send();
  }
}
