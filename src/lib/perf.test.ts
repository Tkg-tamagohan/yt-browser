// Phase 0 起動・描画計測フック（Issue #236 / M3・M6）の単体テスト。
// PF-01: DOMContentLoaded 到達時に perf_mark を 1 回だけ invoke し onPerfStatus を通知する
// PF-02: M6 描画計測ループの正常遷移と `/` 遷移失敗時の m6_error 通知を検証する
import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(() =>
    Promise.resolve({ enabled: false, m6Items: null, m6Runs: null }),
  ),
}));

describe("PF-01 markDomContentLoaded", () => {
  afterEach(() => {
    vi.resetModules();
    vi.clearAllMocks();
    vi.unstubAllGlobals();
  });

  test("readyState が complete なら perf_mark を 1 回だけ invoke する", async () => {
    vi.stubGlobal("document", {
      readyState: "complete",
      addEventListener: vi.fn(),
    });
    vi.stubGlobal("performance", {
      now: () => 42.5,
    });

    const { invoke } = await import("@tauri-apps/api/core");
    const { markDomContentLoaded } = await import("./perf");
    const onStatus = vi.fn();

    markDomContentLoaded(onStatus);
    markDomContentLoaded(onStatus);
    await Promise.resolve();

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("perf_mark", {
      phase: "dom_content_loaded",
      clientMs: 42.5,
    });
    expect(onStatus).toHaveBeenCalledWith(false);
  });

  test("readyState が loading なら DOMContentLoaded 発火時に 1 回だけ invoke する", async () => {
    let listener: (() => void) | null = null;
    vi.stubGlobal("document", {
      readyState: "loading",
      addEventListener: vi.fn((event: string, cb: () => void) => {
        if (event === "DOMContentLoaded") {
          listener = cb;
        }
      }),
    });
    vi.stubGlobal("performance", {
      now: () => 88.25,
    });

    const { invoke } = await import("@tauri-apps/api/core");
    const { markDomContentLoaded } = await import("./perf");

    markDomContentLoaded();
    expect(invoke).not.toHaveBeenCalled();
    expect(listener).not.toBeNull();

    listener!();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("perf_mark", {
      phase: "dom_content_loaded",
      clientMs: 88.25,
    });
  });
});

describe("PF-02 M6 feed render benchmark", () => {
  afterEach(() => {
    vi.resetModules();
    vi.clearAllMocks();
    vi.unstubAllGlobals();
  });

  test("m6Items 指定時に / → /feed 遷移して m6_feed_render と m6_done を記録する", async () => {
    let route: "/" | "/feed" = "/";
    let now = 0;
    const homeLink = { click: vi.fn(() => { route = "/"; }) };
    const feedLink = { click: vi.fn(() => { route = "/feed"; }) };
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      now += 16;
      queueMicrotask(() => cb(now));
      return 1;
    });
    vi.stubGlobal("performance", {
      now: () => now,
      clearMarks: vi.fn(),
      clearMeasures: vi.fn(),
      mark: vi.fn(),
      measure: vi.fn(() => ({ duration: 123.4 })),
    });
    vi.stubGlobal("document", {
      readyState: "complete",
      addEventListener: vi.fn(),
      body: { offsetHeight: 800 },
      querySelector: vi.fn((sel: string) => {
        if (sel === "nav.app-nav") return {};
        if (sel === 'nav.app-nav a[href="/"]') return homeLink;
        if (sel === 'nav.app-nav a[href="/feed"]') return feedLink;
        if (sel === "main.container .play-form") return route === "/" ? {} : null;
        return null;
      }),
      getElementsByClassName: vi.fn((cls: string) =>
        cls === "vr" && route === "/feed" ? { length: 500 } : { length: 0 },
      ),
    });

    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce({
      enabled: true,
      m6Items: 500,
      m6Runs: 2,
    });
    const { markDomContentLoaded } = await import("./perf");
    const onStatus = vi.fn();

    markDomContentLoaded(onStatus);
    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("perf_mark", {
        phase: "m6_done",
        clientMs: null,
      });
    });

    expect(onStatus).toHaveBeenCalledWith(true);
    expect(invoke).toHaveBeenCalledWith("perf_mark", {
      phase: "m6_feed_render",
      clientMs: 123.4,
    });
  });

  test("ホームリンク不在時は m6_error を通知して中断する", async () => {
    let now = 0;
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      now += 16;
      queueMicrotask(() => cb(now));
      return 1;
    });
    vi.stubGlobal("performance", {
      now: () => now,
      clearMarks: vi.fn(),
      clearMeasures: vi.fn(),
      mark: vi.fn(),
      measure: vi.fn(),
    });
    vi.stubGlobal("document", {
      readyState: "complete",
      addEventListener: vi.fn(),
      body: { offsetHeight: 800 },
      querySelector: vi.fn((sel: string) => {
        if (sel === "nav.app-nav") return {};
        return null;
      }),
      getElementsByClassName: vi.fn(() => ({ length: 500 })),
    });

    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce({
      enabled: true,
      m6Items: 500,
      m6Runs: 1,
    });
    const { markDomContentLoaded } = await import("./perf");

    markDomContentLoaded();
    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("perf_mark", {
        phase: "m6_error",
        clientMs: null,
      });
    });

    expect(invoke).not.toHaveBeenCalledWith("perf_mark", {
      phase: "m6_done",
      clientMs: null,
    });
  });
});
