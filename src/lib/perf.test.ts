// Phase 0 起動計測フック（Issue #236 / M3）の単体テスト。
// PF-01: DOMContentLoaded 到達時に perf_mark を 1 回だけ invoke する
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

    markDomContentLoaded();
    markDomContentLoaded();

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("perf_mark", {
      phase: "dom_content_loaded",
      clientMs: 42.5,
    });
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
