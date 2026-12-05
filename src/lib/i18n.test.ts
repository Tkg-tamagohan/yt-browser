// i18n のロケール解決とリソース網羅のテスト（FR-81、仕様決定 DF）。
// LN-01: en リソースが ja の全キーを網羅する（フォールバック対象なし）
// LN-02: resolveMessage のロケール別解決・ja フォールバック・未知キー
// LN-03: setLocale / currentLocale の反映と t() のプレースホルダー置換
// LN-04: Phase 92 の YouTube Data API キー関連メッセージ解決と protectedNote 5 キー記載
// LN-05: Phase 96 のプレイリスト同期関連メッセージ解決とプレースホルダー整合
// LN-06: チャンク先読み・localeReqSeq 競合破棄・ロード失敗時辞書維持（Issue #240）
// LN-07: デマクサキャッシュ上限の i18n 文言解決（Issue #241）
import { afterEach, beforeAll, describe, expect, test, vi } from "vitest";
import { en } from "./i18n-en";
import { ja } from "./i18n-ja";
import {
  currentLocale,
  fallbackKeys,
  isLocaleLoaded,
  loadLocale,
  LOCALES,
  messageKeys,
  preloadInitialLocale,
  readCachedLocale,
  resetI18nForTest,
  resolveMessage,
  setLocale,
  t,
  type Locale,
  type MessageDict,
  type MessageKey,
} from "./i18n";

beforeAll(async () => {
  await loadLocale("ja");
  await loadLocale("en");
});

describe("LN-01 en リソースの網羅", () => {
  test("en は ja の全キーを持つ（フォールバック対象なし）", () => {
    expect(fallbackKeys("en")).toEqual([]);
  });

  test("en に ja へ無い余剰キーが存在しない", () => {
    const jaSet = new Set<string>(messageKeys());
    const extra = Object.keys(en).filter((key) => !jaSet.has(key));
    expect(extra).toEqual([]);
  });

  test("全キーが en で文言へ解決される", () => {
    // 解決値が空でなくキー名そのまま（未解決）でないことを確認する
    expect(messageKeys().length).toBeGreaterThan(0);
    for (const key of messageKeys()) {
      const resolved = resolveMessage("en", key);
      expect(resolved, `${key} の en 文言`).not.toBe(key);
      expect(resolved.trim(), `${key} の en 文言`).not.toBe("");
    }
  });

  test("ja と en で埋め込みプレースホルダー名が一致する", () => {
    const extractPlaceholders = (msg: string): string[] => {
      const names = new Set<string>();
      for (const m of msg.matchAll(/\{(\w+)\}/g)) {
        names.add(m[1]);
      }
      return Array.from(names).sort();
    };
    for (const key of messageKeys()) {
      const jaPh = extractPlaceholders(resolveMessage("ja", key));
      const enPh = extractPlaceholders(resolveMessage("en", key));
      expect(enPh, `${key} のプレースホルダーが ja と一致しない`).toEqual(jaPh);
    }
  });
});

describe("LN-02 resolveMessage の解決", () => {
  test("ロケールごとにその言語の文言を返す", () => {
    expect(resolveMessage("ja", "nav.feed")).toBe("フィード");
    expect(resolveMessage("en", "nav.feed")).toBe("Feed");
    expect(resolveMessage("ja", "settings.ui.language")).toBe("UI 言語");
    expect(resolveMessage("en", "settings.ui.language")).toBe("UI language");
  });

  test("どちらの言語にも無いキーはキー名をそのまま返す", () => {
    // MessageKey 型外の未知キーはキャストで注入する
    const bogus = "nonexistent" as MessageKey;
    expect(resolveMessage("en", bogus)).toBe("nonexistent");
    expect(resolveMessage("ja", bogus)).toBe("nonexistent");
  });
});

describe("LN-03 setLocale と t()", () => {
  test("setLocale が現行ロケールと t() の解決を切り替える", async () => {
    try {
      expect(currentLocale()).toBe("ja");
      expect(t("nav.feed")).toBe("フィード");
      await setLocale("en");
      expect(currentLocale()).toBe("en");
      expect(t("nav.feed")).toBe("Feed");
    } finally {
      await setLocale("ja");
    }
  });

  test("プレースホルダーはどちらの言語でも置換する", async () => {
    try {
      await setLocale("en");
      expect(t("player.ended", { reason: "eof" })).toBe(
        "Playback ended (eof)",
      );
      await setLocale("ja");
      expect(t("player.ended", { reason: "eof" })).toBe(
        "再生が終了しました（eof）",
      );
    } finally {
      await setLocale("ja");
    }
  });

  test("LOCALES は ja / en を持つ", () => {
    expect(LOCALES).toContain("ja");
    expect(LOCALES).toContain("en");
  });
});

describe("LN-04 YouTube Data API キーの i18n キーと保護対象案内", () => {
  test("protectedNote は ja/en ともに 5 つのローカル保護設定を列挙する", () => {
    const expectedKeys = [
      "youtube.api_key",
      "ytdlp.po_token",
      "ytdlp.path",
      "mpv.extra_args",
      "setup.deps_shown",
    ];
    for (const locale of LOCALES) {
      const note = resolveMessage(locale, "settings.ops.protectedNote");
      for (const settingKey of expectedKeys) {
        expect(note, `${locale}: ${settingKey}`).toContain(settingKey);
      }
    }
  });

  test("settings.deps.youtubeApiKey 系キーが ja/en で解決されプレースホルダーを置換できる", async () => {
    const keys: MessageKey[] = [
      "settings.deps.youtubeApiKey",
      "settings.deps.youtubeApiKeyPlaceholder",
      "settings.deps.youtubeApiKeyDesc",
      "settings.deps.youtubeApiKeyShow",
      "settings.deps.youtubeApiKeyHide",
      "settings.deps.youtubeApiKeyTest",
      "settings.deps.youtubeApiKeyTesting",
      "settings.deps.youtubeApiKeyTestOk",
      "settings.deps.youtubeApiKeyTestFailed",
      "settings.deps.youtubeApiKeyStatusUnset",
      "settings.deps.youtubeApiKeyStatusActive",
      "settings.deps.youtubeApiKeyStatusKeyInvalid",
      "settings.deps.youtubeApiKeyStatusSharedQuota",
      "settings.deps.youtubeApiKeyStatusSearchQuota",
      "settings.deps.youtubeApiKeyResetAt",
    ];
    for (const locale of LOCALES) {
      for (const key of keys) {
        const msg = resolveMessage(locale, key);
        expect(msg).not.toBe(key);
        expect(msg.trim()).not.toBe("");
      }
    }

    try {
      await setLocale("ja");
      expect(
        t("settings.deps.youtubeApiKeyTestFailed", { reason: "keyInvalid" }),
      ).toContain("keyInvalid");
      expect(
        t("settings.deps.youtubeApiKeyResetAt", { time: "11/28 17:01" }),
      ).toContain("11/28 17:01");

      await setLocale("en");
      expect(
        t("settings.deps.youtubeApiKeyTestFailed", { reason: "keyInvalid" }),
      ).toContain("keyInvalid");
      expect(
        t("settings.deps.youtubeApiKeyResetAt", { time: "11/28 17:01" }),
      ).toContain("11/28 17:01");
    } finally {
      await setLocale("ja");
    }
  });
});

describe("LN-05 Phase 96 プレイリスト同期の i18n キーとプレースホルダー", () => {
  test("library.playlist.sync 系キーが ja/en で解決されプレースホルダーを置換できる", async () => {
    const keys: MessageKey[] = [
      "library.playlist.sync",
      "library.playlist.syncing",
      "library.playlist.synced",
      "library.playlist.syncedNoChanges",
      "library.playlist.syncFailed",
      "library.playlist.lastSynced",
    ];
    for (const locale of LOCALES) {
      for (const key of keys) {
        const msg = resolveMessage(locale, key);
        expect(msg).not.toBe(key);
        expect(msg.trim()).not.toBe("");
      }
    }

    try {
      await setLocale("ja");
      expect(
        t("library.playlist.synced", { name: "お気に入り音楽", count: 3 }),
      ).toContain("+3");
      expect(
        t("library.playlist.syncedNoChanges", { name: "お気に入り音楽" }),
      ).toContain("お気に入り音楽");
      expect(
        t("library.playlist.syncFailed", { message: "timeout" }),
      ).toContain("timeout");
      expect(
        t("library.playlist.lastSynced", { time: "2026/11/28 00:00" }),
      ).toContain("2026/11/28 00:00");

      await setLocale("en");
      expect(
        t("library.playlist.synced", { name: "Mix", count: 3 }),
      ).toContain("+3");
      expect(
        t("library.playlist.syncedNoChanges", { name: "Mix" }),
      ).toContain("Mix");
      expect(
        t("library.playlist.syncFailed", { message: "timeout" }),
      ).toContain("timeout");
      expect(
        t("library.playlist.lastSynced", { time: "11/28/2026" }),
      ).toContain("11/28/2026");
    } finally {
      await setLocale("ja");
    }
  });
});

describe("LN-06 チャンク先読み・localeReqSeq 競合破棄・ロード失敗時辞書維持（Issue #240）", () => {
  function createMemoryStorage(initial?: Record<string, string>) {
    const map = new Map<string, string>(Object.entries(initial ?? {}));
    return {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => {
        map.set(k, v);
      },
      removeItem: (k: string) => {
        map.delete(k);
      },
      clear: () => map.clear(),
    };
  }

  function deferred<T>() {
    let resolve!: (v: T) => void;
    let reject!: (err: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  afterEach(async () => {
    vi.unstubAllGlobals();
    resetI18nForTest();
    await loadLocale("ja");
    await loadLocale("en");
  });

  test("LN-06-1: preloadInitialLocale は localStorage の en を 1 言語だけ先読みし ja を読み込まない", async () => {
    const storage = createMemoryStorage({ yb_ui_language: "en" });
    vi.stubGlobal("localStorage", storage);
    const loaded: Locale[] = [];
    resetI18nForTest({
      loader: async (locale) => {
        loaded.push(locale);
        return locale === "en" ? en : ja;
      },
    });

    const selected = await preloadInitialLocale();
    expect(selected).toBe("en");
    expect(currentLocale()).toBe("en");
    expect(loaded).toEqual(["en"]);
    expect(isLocaleLoaded("en")).toBe(true);
    expect(isLocaleLoaded("ja")).toBe(false);
    expect(t("nav.feed")).toBe("Feed");
  });

  test("LN-06-2: localStorage 未保存または不正値時は既定の ja のみを先読みする", async () => {
    const storage = createMemoryStorage({ yb_ui_language: "fr" });
    vi.stubGlobal("localStorage", storage);
    expect(readCachedLocale()).toBe("ja");
    const loaded: Locale[] = [];
    resetI18nForTest({
      loader: async (locale) => {
        loaded.push(locale);
        return locale === "en" ? en : ja;
      },
    });

    const selected = await preloadInitialLocale();
    expect(selected).toBe("ja");
    expect(loaded).toEqual(["ja"]);
    expect(isLocaleLoaded("ja")).toBe(true);
    expect(isLocaleLoaded("en")).toBe(false);
    expect(t("nav.feed")).toBe("フィード");
  });

  test("LN-06-3: 連続切替（en → ja → en）で古い非同期応答を localeReqSeq で破棄する", async () => {
    const storage = createMemoryStorage();
    vi.stubGlobal("localStorage", storage);
    const enReq1 = deferred<MessageDict>();
    const jaReq2 = deferred<MessageDict>();
    const enReq3 = deferred<MessageDict>();
    const calls: Locale[] = [];

    resetI18nForTest({
      loader: (locale) => {
        calls.push(locale);
        if (calls.length === 1) return enReq1.promise;
        if (calls.length === 2) return jaReq2.promise;
        return enReq3.promise;
      },
    });

    const p1 = setLocale("en");
    const p2 = setLocale("ja");
    const p3 = setLocale("en");

    // 最新の 3 番目（en）が先に解決し、その後 2 番目（ja）と 1 番目（en）が遅れて解決する
    enReq3.resolve(en);
    expect(await p3).toBe(true);
    expect(currentLocale()).toBe("en");
    expect(t("nav.feed")).toBe("Feed");

    jaReq2.resolve(ja);
    expect(await p2).toBe(false);
    expect(currentLocale()).toBe("en");
    expect(t("nav.feed")).toBe("Feed");
    expect(storage.getItem("yb_ui_language")).toBe("en");

    enReq1.resolve(en);
    expect(await p1).toBe(false);
    expect(currentLocale()).toBe("en");
  });

  test("LN-06-4: 辞書ロード失敗時は現在辞書と localStorage を維持して通知する", async () => {
    const storage = createMemoryStorage({ yb_ui_language: "ja" });
    vi.stubGlobal("localStorage", storage);
    const errors: Array<{ msg: string; locale: Locale }> = [];
    resetI18nForTest({
      loader: async (locale) => {
        if (locale === "ja") return ja;
        throw new Error("chunk load failed");
      },
      onError: (msg, locale) => {
        errors.push({ msg, locale });
      },
    });

    await preloadInitialLocale();
    expect(currentLocale()).toBe("ja");
    expect(t("nav.feed")).toBe("フィード");

    const ok = await setLocale("en");
    expect(ok).toBe(false);
    expect(currentLocale()).toBe("ja");
    expect(t("nav.feed")).toBe("フィード");
    expect(storage.getItem("yb_ui_language")).toBe("ja");
    expect(errors).toHaveLength(1);
    expect(errors[0].locale).toBe("en");
    expect(errors[0].msg).toContain("en");
  });

  test("LN-06-5: 後続切替が成功した後の古い失敗応答では通知せず現在言語を維持する", async () => {
    const storage = createMemoryStorage();
    vi.stubGlobal("localStorage", storage);
    const slowEn = deferred<MessageDict>();
    const errors: Array<{ msg: string; locale: Locale }> = [];

    resetI18nForTest({
      loader: async (locale) => {
        if (locale === "en") return slowEn.promise;
        return ja;
      },
      onError: (msg, locale) => {
        errors.push({ msg, locale });
      },
    });

    const pEn = setLocale("en");
    const pJa = setLocale("ja");
    expect(await pJa).toBe(true);
    expect(currentLocale()).toBe("ja");

    slowEn.reject(new Error("stale failure"));
    expect(await pEn).toBe(false);
    expect(currentLocale()).toBe("ja");
    expect(errors).toHaveLength(0);
  });
});

describe("LN-07 デマクサキャッシュ上限の i18n 文言（Issue #241）", () => {
  test("demuxerMaxBytes / demuxerMaxBackBytes / auto が ja・en で解決される", () => {
    expect(resolveMessage("ja", "settings.hdr.demuxerMaxBytes")).toBe(
      "先読みキャッシュ上限 (demuxer-max-bytes)",
    );
    expect(resolveMessage("ja", "settings.hdr.demuxerMaxBackBytes")).toBe(
      "巻き戻しキャッシュ上限 (demuxer-max-back-bytes)",
    );
    expect(resolveMessage("ja", "settings.hdr.auto")).toBe("自動（mpv 既定）");

    expect(resolveMessage("en", "settings.hdr.demuxerMaxBytes")).toBe(
      "Read-ahead cache limit (demuxer-max-bytes)",
    );
    expect(resolveMessage("en", "settings.hdr.demuxerMaxBackBytes")).toBe(
      "Back-buffer cache limit (demuxer-max-back-bytes)",
    );
    expect(resolveMessage("en", "settings.hdr.auto")).toBe(
      "Auto (mpv default)",
    );
  });
});
