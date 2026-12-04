// Phase 0 計測フック（Issue #236 / M3）。
// `DOMContentLoaded` 到達時に Rust 側の `perf_mark` コマンドへ 1 回だけ通知する。
// `YB_PERF_LOG=1` 未指定時はバックエンド側で即座に false を返して何もしない。

import { invoke } from "@tauri-apps/api/core";

let domReadySent = false;

/**
 * `DOMContentLoaded` 到達をバックエンドへ記録する（1 プロセスにつき 1 回のみ）。
 */
export function markDomContentLoaded(): void {
  if (domReadySent || typeof document === "undefined") {
    return;
  }
  const send = () => {
    if (domReadySent) return;
    domReadySent = true;
    const clientMs =
      typeof performance !== "undefined" ? performance.now() : undefined;
    void invoke<boolean>("perf_mark", {
      phase: "dom_content_loaded",
      clientMs: clientMs ?? null,
    }).catch(() => {
      // Tauri ランタイム外（テスト等）では無視する
    });
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", send, { once: true });
  } else {
    send();
  }
}
