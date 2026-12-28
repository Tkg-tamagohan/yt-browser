// 拡張側の URL・位置ロジックの回帰テスト（FR-17・FR-51、仕様決定 AC・CB・DN）
// CB-01: withTimeParam — t= の付与・既存 t= の上書き・他クエリの温存
// CB-02: hasUsablePosition — t= を付ける意味がある再生位置の判定
// CB-03: classifyKind / classify / schemePrefix — URL 種別判定と末尾境界
// CB-04: manifest.json・popup.html/js・shared.js 間の構文・DOM ID・export 整合
// CB-05: formatPositionPreview — 再生位置プレビュー文字列（M:SS / H:MM:SS / 無効値）
// CB-06: runWithTimeout / formatNativeErrorReason — タイムアウト識別とエラー文言分岐
// CB-07: shouldApplyActionState — アクション状態同期の世代ガードと競合回帰
// CB-08: resolveTimedOpenUrl — クリック時再取得のタブ ID/URL 一致確認とフォールバック
// CB-09: Twitch URL 判定・時間引き継ぎ・manifest 整合・content.js VOD 位置制御
// EXT-01〜04: invoke 検証エラー応答・video_position タイムアウト/二重押下抑止・openViaScheme 許可リスト・list_playlists 正規化
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import * as sharedExports from "./shared.js";
import {
  ALLOWED_INVOKE_ACTIONS,
  classify,
  classifyKind,
  formatNativeErrorReason,
  formatPositionPreview,
  hasUsablePosition,
  isAllowedInvokeAction,
  isTrustedExtensionSender,
  normalizePlaylists,
  resolveTimedOpenUrl,
  runWithTimeout,
  schemePrefix,
  shouldApplyActionState,
  withTimeParam,
} from "./shared.js";

const WATCH = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";

describe("CB-01 withTimeParam", () => {
  test("watch URL に t=<秒> を付ける", () => {
    assert.equal(withTimeParam(WATCH, 2630), `${WATCH}&t=2630`);
  });

  test("小数秒は整数へ切り捨てる", () => {
    assert.equal(withTimeParam(WATCH, 12.9), `${WATCH}&t=12`);
  });

  test("既存の t= は上書きし、list= など他のクエリは温存する", () => {
    const withList = `${WATCH}&list=PLtest12345&t=10`;
    assert.equal(
      withTimeParam(withList, 42),
      `${WATCH}&list=PLtest12345&t=42`,
    );
  });

  test("youtu.be の t= も書き換える", () => {
    assert.equal(
      withTimeParam("https://youtu.be/dQw4w9WgXcQ?t=1h2m3s", 90),
      "https://youtu.be/dQw4w9WgXcQ?t=90",
    );
  });
});

describe("CB-02 hasUsablePosition", () => {
  test("1 秒以上の有限数だけを受理する", () => {
    assert.equal(hasUsablePosition(90), true);
    assert.equal(hasUsablePosition(1), true);
    assert.equal(hasUsablePosition(0.5), false);
    assert.equal(hasUsablePosition(0), false);
    assert.equal(hasUsablePosition(-3), false);
  });

  test("非数・非数値は受理しない", () => {
    assert.equal(hasUsablePosition(Number.NaN), false);
    assert.equal(hasUsablePosition(Number.POSITIVE_INFINITY), false);
    assert.equal(hasUsablePosition(null), false);
    assert.equal(hasUsablePosition(undefined), false);
    assert.equal(hasUsablePosition("90"), false);
  });
});

describe("CB-03 classifyKind / classify / schemePrefix", () => {
  test("動画 URL を video と判定する（watch / youtu.be / shorts / live / music / m / 複合）", () => {
    for (const url of [
      WATCH,
      `${WATCH}&list=PLtest12345`,
      "https://youtu.be/dQw4w9WgXcQ",
      "https://www.youtube.com/shorts/dQw4w9WgXcQ",
      "https://www.youtube.com/shorts/dQw4w9WgXcQ/",
      "https://www.youtube.com/live/dQw4w9WgXcQ",
      "https://www.youtube.com/live/dQw4w9WgXcQ/",
      "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
      "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
    ]) {
      assert.equal(classifyKind(url), "video", url);
      assert.equal(classify(url), true, url);
    }
  });

  test("プレイリスト URL を playlist と判定する", () => {
    for (const url of [
      "https://www.youtube.com/playlist?list=PLtest12345",
      "https://music.youtube.com/playlist?list=PLtest12345",
    ]) {
      assert.equal(classifyKind(url), "playlist", url);
      assert.equal(classify(url), true, url);
    }
  });

  test("対象外・不正 ID・12 文字以上の shorts/live を null とする", () => {
    for (const url of [
      "https://www.youtube.com/",
      "https://example.com/watch?v=dQw4w9WgXcQ",
      "https://www.youtube.com/watch?v=short",
      "https://www.youtube.com/shorts/dQw4w9WgXcQextra",
      "https://www.youtube.com/live/dQw4w9WgXcQextra",
      "https://youtu.be/dQw4w9WgXcQextra",
      "https://www.youtube.com/playlist",
      "ftp://www.youtube.com/watch?v=dQw4w9WgXcQ",
      "not a url",
    ]) {
      assert.equal(classifyKind(url), null, url);
      assert.equal(classify(url), false, url);
    }
  });

  test("schemePrefix が action ごとのスキームプレフィックスを返す", () => {
    assert.equal(schemePrefix("open"), "yt-browser://open?url=");
    assert.equal(schemePrefix("queue"), "yt-browser://queue?url=");
    assert.equal(
      schemePrefix("playlist_add"),
      "yt-browser://playlist_add?url=",
    );
  });
});

describe("runWithTimeout", () => {
  test("期限前に完了した場合は応答を 1 回返し、その後のタイムアウトを発火させない", (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const calls = [];
    runWithTimeout(
      (done) => {
        setTimeout(() => done({ ok: true }, null), 100);
      },
      5000,
      (err, res) => calls.push({ err, res }),
    );
    t.mock.timers.tick(100);
    assert.deepEqual(calls, [{ err: null, res: { ok: true } }]);
    t.mock.timers.tick(5000);
    assert.equal(calls.length, 1);
  });

  test("期限内に応答しない場合はタイムアウトで確定し、遅延到着した応答を無視する", (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const calls = [];
    let lateDone = null;
    runWithTimeout(
      (done) => {
        lateDone = done;
      },
      5000,
      (err, res) => calls.push({ err, res }),
    );
    t.mock.timers.tick(5000);
    assert.equal(calls.length, 1);
    assert.ok(calls[0].err instanceof Error);
    assert.equal(calls[0].res, null);

    lateDone?.({ ok: true }, null);
    assert.equal(calls.length, 1);
  });
});

describe("isTrustedExtensionSender", () => {
  const SELF_ID = "abcdefghijklmnopabcdefghijklmnop";

  test("同一拡張 ID かつタブ非経由の送信元のみ受理する", () => {
    assert.equal(isTrustedExtensionSender({ id: SELF_ID }, SELF_ID), true);
    assert.equal(
      isTrustedExtensionSender({ id: SELF_ID, url: "chrome-extension://x/popup.html" }, SELF_ID),
      true,
    );
  });

  test("他拡張・タブ経由（content script）・不正送信元を拒否する", () => {
    assert.equal(isTrustedExtensionSender({ id: "other-ext-id" }, SELF_ID), false);
    assert.equal(
      isTrustedExtensionSender({ id: SELF_ID, tab: { id: 1 } }, SELF_ID),
      false,
    );
    assert.equal(isTrustedExtensionSender(null, SELF_ID), false);
    assert.equal(isTrustedExtensionSender(undefined, SELF_ID), false);
    assert.equal(isTrustedExtensionSender({ id: SELF_ID }, ""), false);
    assert.equal(isTrustedExtensionSender({ id: SELF_ID }, undefined), false);
  });
});

describe("CB-04 拡張マニフェスト・DOM ID・共有モジュールの整合", () => {
  const extDir = dirname(fileURLToPath(import.meta.url));

  test("manifest.json が参照するファイルがすべて存在する", () => {
    const manifest = JSON.parse(
      readFileSync(join(extDir, "manifest.json"), "utf-8"),
    );
    assert.equal(manifest.manifest_version, 3);

    const refs = [];
    if (manifest.background?.service_worker) {
      refs.push(manifest.background.service_worker);
    }
    if (manifest.action?.default_popup) {
      refs.push(manifest.action.default_popup);
    }
    for (const cs of manifest.content_scripts ?? []) {
      for (const jsFile of cs.js ?? []) {
        refs.push(jsFile);
      }
      for (const cssFile of cs.css ?? []) {
        refs.push(cssFile);
      }
    }
    assert.ok(refs.length > 0);
    for (const rel of refs) {
      assert.equal(existsSync(join(extDir, rel)), true, `${rel} が存在しない`);
    }
  });

  test("popup.js が参照する DOM ID と popup.html の script 参照が一致する", () => {
    const popupHtml = readFileSync(join(extDir, "popup.html"), "utf-8");
    const popupJs = readFileSync(join(extDir, "popup.js"), "utf-8");

    const htmlIds = new Set(
      [...popupHtml.matchAll(/\bid\s*=\s*["']([^"']+)["']/g)].map((m) => m[1]),
    );
    const jsIds = [
      ...popupJs.matchAll(/document\.getElementById\(\s*["']([^"']+)["']\s*\)/g),
    ].map((m) => m[1]);
    assert.ok(jsIds.length > 0);
    for (const id of jsIds) {
      assert.equal(htmlIds.has(id), true, `popup.html に #${id} が無い`);
    }

    const scripts = [
      ...popupHtml.matchAll(/<script[^>]*\bsrc\s*=\s*["']([^"']+)["']/gi),
    ].map((m) => m[1]);
    for (const src of scripts) {
      assert.equal(
        existsSync(join(extDir, src.replace(/^\.\//, ""))),
        true,
        `popup.html が参照する ${src} が存在しない`,
      );
    }
  });

  test("extension JS の ./shared.js import がすべて export されている", () => {
    const importRe = /import\s*\{([^}]+)\}\s*from\s*["']\.\/shared\.js["']/g;
    let totalChecked = 0;
    for (const file of ["background.js", "popup.js", "content.js"]) {
      const text = readFileSync(join(extDir, file), "utf-8");
      for (const m of text.matchAll(importRe)) {
        const specs = m[1]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        for (const spec of specs) {
          const exportedName = spec.split(/\s+as\s+/)[0].trim();
          assert.equal(
            Object.hasOwn(sharedExports, exportedName),
            true,
            `${file} が import する shared.js の ${exportedName} が存在しない`,
          );
          totalChecked += 1;
        }
      }
    }
    assert.ok(totalChecked > 0);
  });

  test("全 extension JS が個別の node --check 構文検査を通過する", () => {
    for (const file of [
      "background.js",
      "content.js",
      "popup.js",
      "shared.js",
      "shared.test.js",
    ]) {
      execFileSync(process.execPath, ["--check", join(extDir, file)], {
        stdio: "pipe",
      });
    }
  });
});

describe("CB-05 formatPositionPreview", () => {
  test("1 時間未満は M:SS、1 時間以上は H:MM:SS へ切り捨て整形する", () => {
    assert.equal(formatPositionPreview(1), "0:01");
    assert.equal(formatPositionPreview(9.9), "0:09");
    assert.equal(formatPositionPreview(65), "1:05");
    assert.equal(formatPositionPreview(3599), "59:59");
    assert.equal(formatPositionPreview(3600), "1:00:00");
    assert.equal(formatPositionPreview(3661.8), "1:01:01");
  });

  test("1 秒未満・非数・非数値は null を返す", () => {
    for (const bad of [
      0,
      0.5,
      -3,
      Number.NaN,
      Number.POSITIVE_INFINITY,
      null,
      undefined,
      "90",
    ]) {
      assert.equal(formatPositionPreview(bad), null, String(bad));
    }
  });
});

describe("CB-06 runWithTimeout / formatNativeErrorReason", () => {
  test("runWithTimeout のタイムアウトエラーは Error 互換かつ NativeTimeoutError 名を持つ", (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    let capturedErr = null;
    runWithTimeout(
      () => {},
      5000,
      (err) => {
        capturedErr = err;
      },
    );
    t.mock.timers.tick(5000);
    assert.ok(capturedErr instanceof Error);
    assert.equal(capturedErr.name, "NativeTimeoutError");
    const reason = formatNativeErrorReason(capturedErr, null);
    assert.match(reason, /タイムアウト/);
    assert.ok(reason.includes(capturedErr.message));
  });

  test("ホスト未登録・その他通信切断・アプリ応答エラーを分岐して整形する", () => {
    const notFound = new Error("Specified native messaging host not found.");
    const notFoundReason = formatNativeErrorReason(notFound, null);
    assert.match(notFoundReason, /未登録/);
    assert.ok(notFoundReason.includes(notFound.message));

    const noSuchApp = new Error("No such native application io.example.app");
    assert.match(formatNativeErrorReason(noSuchApp, null), /未登録/);

    const disconnected = new Error("Native host has exited.");
    const disconnectedReason = formatNativeErrorReason(disconnected, null);
    assert.match(disconnectedReason, /通信が切断/);
    assert.doesNotMatch(disconnectedReason, /タイムアウト|未登録/);
    assert.ok(disconnectedReason.includes(disconnected.message));

    // err.name が NativeTimeoutError でない場合は文言に timeout を含んでも通信切断扱い
    const genericWithTimeoutWord = new Error("read timeout while reading pipe");
    assert.match(
      formatNativeErrorReason(genericWithTimeoutWord, null),
      /通信が切断/,
    );

    assert.equal(
      formatNativeErrorReason(null, { ok: false, error: "bad_url" }),
      "アプリが失敗を返しました（bad_url）",
    );
    for (const emptyRes of [null, undefined, {}, { error: "" }]) {
      assert.equal(
        formatNativeErrorReason(null, emptyRes),
        "アプリが失敗を返しました（unknown）",
      );
    }
  });
});

function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(rounds = 24) {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
  }
}

let backgroundImportCounter = 0;

async function loadBackgroundWithStub(overrides = {}) {
  const listeners = {
    onUpdated: null,
    onRemoved: null,
    onActivated: null,
    onMessage: null,
  };
  const actionCalls = [];
  const runtimeId = "test-extension-id";

  const chromeStub = {
    runtime: {
      id: runtimeId,
      lastError: null,
      onMessage: {
        addListener(fn) {
          listeners.onMessage = fn;
        },
      },
      onInstalled: { addListener() {} },
      onStartup: { addListener() {} },
      sendNativeMessage(_host, msg, cb) {
        if (overrides.sendNativeMessage) {
          overrides.sendNativeMessage(cb, msg);
          return;
        }
        cb({ ok: false, error: "host_failed" });
      },
    },
    action: {
      disable: overrides.disable ?? (async (tabId) => {
        actionCalls.push({ method: "disable", tabId });
      }),
      enable: overrides.enable ?? (async (tabId) => {
        actionCalls.push({ method: "enable", tabId });
      }),
      setBadgeText: overrides.setBadgeText ?? (async () => {}),
      setBadgeBackgroundColor:
        overrides.setBadgeBackgroundColor ?? (async () => {}),
      setTitle: overrides.setTitle ?? (async () => {}),
    },
    tabs: {
      query: overrides.query ?? (async () => []),
      get: overrides.get ?? (async (tabId) => ({ id: tabId, url: "https://example.com/" })),
      create: overrides.create ?? ((_opts, cb) => cb?.(undefined)),
      remove: overrides.remove ?? ((_tabId, cb) => cb?.()),
      onUpdated: {
        addListener(fn) {
          listeners.onUpdated = fn;
        },
      },
      onRemoved: {
        addListener(fn) {
          listeners.onRemoved = fn;
        },
      },
      onActivated: {
        addListener(fn) {
          listeners.onActivated = fn;
        },
      },
    },
    contextMenus: {
      removeAll(cb) {
        cb?.();
      },
      create() {},
      onClicked: { addListener() {} },
    },
  };

  const prevChrome = globalThis.chrome;
  globalThis.chrome = chromeStub;
  backgroundImportCounter += 1;
  const mod = await import(`./background.js?case=${backgroundImportCounter}`);
  await flushMicrotasks();

  const sendTrustedMessage = (msg) =>
    new Promise((resolve) => {
      listeners.onMessage(msg, { id: runtimeId }, resolve);
    });

  const restore = () => {
    if (prevChrome === undefined) {
      delete globalThis.chrome;
    } else {
      globalThis.chrome = prevChrome;
    }
  };

  return { listeners, actionCalls, sendTrustedMessage, restore, mod };
}

describe("EI-03 showFailure 失敗・閉鎖競合ガード", () => {
  test("setTitle 失敗時は failureReasonsByTab に失敗理由を残さない", async () => {
    const prevWarn = console.warn;
    console.warn = () => {};
    let harness;
    try {
      harness = await loadBackgroundWithStub({
        setTitle: async () => {
          throw new Error("tab vanished");
        },
      });
      await harness.sendTrustedMessage({
        type: "invoke",
        action: "open",
        url: WATCH,
        tabId: 42,
      });
      await flushMicrotasks();
      const status = await harness.sendTrustedMessage({
        type: "get_status",
        tabId: 42,
      });
      assert.equal(status.lastError, null);
    } finally {
      harness?.restore();
      console.warn = prevWarn;
    }
  });

  test("showFailure の await 中にタブが閉じられた場合は終了後に再登録しない", async () => {
    const titleDeferred = createDeferred();
    let harness;
    try {
      harness = await loadBackgroundWithStub({
        setTitle: () => titleDeferred.promise,
      });
      await harness.sendTrustedMessage({
        type: "invoke",
        action: "open",
        url: WATCH,
        tabId: 7,
      });
      await flushMicrotasks();
      // setTitle 完了前にタブ閉鎖イベントが届く競合を再現する
      harness.listeners.onRemoved(7);
      titleDeferred.resolve();
      await flushMicrotasks();
      const status = await harness.sendTrustedMessage({
        type: "get_status",
        tabId: 7,
      });
      assert.equal(status.lastError, null);
    } finally {
      harness?.restore();
    }
  });

  test("全 await 成功かつ閉鎖未発生時は失敗理由を記録する", async () => {
    let harness;
    try {
      harness = await loadBackgroundWithStub();
      await harness.sendTrustedMessage({
        type: "invoke",
        action: "open",
        url: WATCH,
        tabId: 9,
      });
      await flushMicrotasks();
      const status = await harness.sendTrustedMessage({
        type: "get_status",
        tabId: 9,
      });
      assert.equal(status.lastError, "アプリが失敗を返しました（host_failed）");
    } finally {
      harness?.restore();
    }
  });
});

describe("CB-07 shouldApplyActionState / syncActionStates 競合ガード", () => {
  test("未適用・新しい seq のみ受理し、古い seq や不正値を拒否する", () => {
    assert.equal(shouldApplyActionState(undefined, 1), true);
    assert.equal(shouldApplyActionState(null, 1), true);
    assert.equal(shouldApplyActionState(Number.NaN, 1), true);
    assert.equal(shouldApplyActionState(2, 3), true);
    assert.equal(shouldApplyActionState(2, 2), false);
    assert.equal(shouldApplyActionState(2, 1), false);
    assert.equal(shouldApplyActionState(1, Number.NaN), false);
    assert.equal(shouldApplyActionState(1, Number.POSITIVE_INFINITY), false);
    assert.equal(shouldApplyActionState(1, "2"), false);
  });

  test("tabs.query 完了前の onUpdated / onActivated を古いスナップショットが上書きしない", async () => {
    const queryDeferred = createDeferred();
    let harness;
    try {
      harness = await loadBackgroundWithStub({
        query: () => queryDeferred.promise,
        get: async (tabId) => ({
          id: tabId,
          url: tabId === 11 ? "https://example.com/" : WATCH,
        }),
      });
      // syncActionStates が tabs.query 待ちの間に新イベントが適用される
      harness.listeners.onUpdated(
        10,
        { url: "https://example.com/" },
        { id: 10, url: "https://example.com/" },
      );
      await harness.listeners.onActivated({ tabId: 11 });
      await flushMicrotasks();

      queryDeferred.resolve([
        { id: 10, url: WATCH },
        { id: 11, url: WATCH },
        { id: 20, url: WATCH },
      ]);
      await flushMicrotasks();

      const tab10Calls = harness.actionCalls.filter((c) => c.tabId === 10);
      const tab11Calls = harness.actionCalls.filter((c) => c.tabId === 11);
      const tab20Calls = harness.actionCalls.filter((c) => c.tabId === 20);
      assert.deepEqual(tab10Calls, [{ method: "disable", tabId: 10 }]);
      assert.deepEqual(tab11Calls, [{ method: "disable", tabId: 11 }]);
      assert.deepEqual(tab20Calls, [{ method: "enable", tabId: 20 }]);
    } finally {
      harness?.restore();
    }
  });
});

describe("CB-08 resolveTimedOpenUrl", () => {
  const FALLBACK = "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=30";

  test("タブ ID・URL 一致かつ有効な再生位置なら最新秒の URL を返す", () => {
    assert.equal(
      resolveTimedOpenUrl({
        activeTabId: 5,
        activeUrl: WATCH,
        fallbackUrl: FALLBACK,
        latestTab: { id: 5, url: WATCH },
        positionResponse: { position: 95.8 },
        hasError: false,
      }),
      "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=95",
    );
  });

  test("タブ切替・URL 遷移・取得エラー・無効位置では fallbackUrl へ戻る", () => {
    const cases = [
      { latestTab: { id: 6, url: WATCH }, positionResponse: { position: 95 } },
      {
        latestTab: { id: 5, url: "https://www.youtube.com/watch?v=aqz-KE-bpKQ" },
        positionResponse: { position: 95 },
      },
      { latestTab: undefined, positionResponse: { position: 95 } },
      { latestTab: { id: 5, url: null }, positionResponse: { position: 95 } },
      {
        latestTab: { id: 5, url: WATCH },
        positionResponse: { position: 95 },
        hasError: true,
      },
      { latestTab: { id: 5, url: WATCH }, positionResponse: null },
      { latestTab: { id: 5, url: WATCH }, positionResponse: { position: 0.4 } },
      {
        activeTabId: undefined,
        latestTab: { id: undefined, url: WATCH },
        positionResponse: { position: 95 },
      },
      {
        activeUrl: null,
        latestTab: { id: 5, url: null },
        positionResponse: { position: 95 },
      },
    ];
    for (const override of cases) {
      assert.equal(
        resolveTimedOpenUrl({
          activeTabId: 5,
          activeUrl: WATCH,
          fallbackUrl: FALLBACK,
          ...override,
        }),
        FALLBACK,
        JSON.stringify(override),
      );
    }
  });
});

describe("CB-09 Twitch URL 判定・時間引き継ぎ・manifest 整合", () => {
  test("Twitch ライブ・VOD・クリップを video と判定する", () => {
    for (const url of [
      "https://twitch.tv/shroud",
      "https://www.twitch.tv/shroud",
      "https://m.twitch.tv/shroud/",
      "https://www.twitch.tv/foo_bar123?referrer=raid",
      "https://twitch.tv/videos/123456789",
      "https://www.twitch.tv/videos/123456789/",
      "https://m.twitch.tv/videos/987654321?t=0h10m0s",
      "https://www.twitch.tv/shroud/clip/FunSlug-abc123_XYZ",
      "https://clips.twitch.tv/FunSlug-abc123_XYZ",
      "https://www.twitch.tv:443/shroud",
      "http://www.twitch.tv/shroud",
    ]) {
      assert.equal(classifyKind(url), "video", url);
      assert.equal(classify(url), true, url);
    }
  });

  test("Twitch 予約パス・不正形式・制御文字・userinfo・不正ポートを拒否する", () => {
    for (const url of [
      "https://www.twitch.tv/",
      "https://www.twitch.tv/directory",
      "https://www.twitch.tv/settings",
      "https://www.twitch.tv/SETTINGS",
      "https://www.twitch.tv/videos",
      "https://www.twitch.tv/videos/notdigits",
      "https://www.twitch.tv/shroud/videos",
      "https://www.twitch.tv/p/clip/slug",
      "https://clips.twitch.tv/embed",
      "https://clips.twitch.tv/create",
      "https://www.twitch.tv/shroud//",
      "https://www.twitch.tv//shroud",
      "https://evil-twitch.tv/shroud",
      "https://twitch.tv.evil/shroud",
      "https://dashboard.twitch.tv/u/foo",
      "https://user@www.twitch.tv/shroud",
      "https://user:pass@clips.twitch.tv/slug",
      "https://www.twitch.tv:/shroud",
      "https://www.twitch.tv:0/shroud",
      "https://www.twitch.tv:65536/shroud",
      "https://www.twitch.tv/shroud\n",
      "https://www.twitch.tv/shroud\u0085",
      "https://www.twitch.tv/shroud?a=1\tb=2",
      "ftp://www.twitch.tv/shroud",
    ]) {
      assert.equal(classifyKind(url), null, url);
      assert.equal(classify(url), false, url);
    }
  });

  test("Twitch VOD の withTimeParam と manifest.json matches 整合", () => {
    assert.equal(
      withTimeParam("https://www.twitch.tv/videos/123456789?t=1h2m3s", 90),
      "https://www.twitch.tv/videos/123456789?t=90",
    );
    const extDir = dirname(fileURLToPath(import.meta.url));
    const manifest = JSON.parse(
      readFileSync(join(extDir, "manifest.json"), "utf-8"),
    );
    const matches = manifest.content_scripts?.[0]?.matches ?? [];
    assert.deepEqual(matches, [
      "https://*.youtube.com/*",
      "https://twitch.tv/*",
      "https://*.twitch.tv/*",
    ]);
    for (const cs of manifest.content_scripts ?? []) {
      for (const pattern of cs.matches ?? []) {
        assert.ok(
          pattern.startsWith("https://"),
          `content_scripts.matches は https:// 限定である必要があります: ${pattern}`,
        );
      }
    }
  });

  test("content.js は Twitch ライブ・クリップで再生位置を抑止し VOD では返す", () => {
    const extDir = dirname(fileURLToPath(import.meta.url));
    const src = readFileSync(join(extDir, "content.js"), "utf-8");
    const runAt = (hostname, pathname, currentTime) => {
      let listener = null;
      const context = {
        location: { hostname, pathname },
        document: {
          querySelector: (sel) =>
            sel === '[data-a-target="video-player"] video' ||
            sel === "#movie_player video.html5-main-video"
              ? { currentTime }
              : null,
          querySelectorAll: () => [],
        },
        chrome: {
          runtime: {
            onMessage: {
              addListener: (fn) => {
                listener = fn;
              },
            },
          },
        },
      };
      vm.runInNewContext(src, context);
      let resp = null;
      listener({ type: "video_position" }, {}, (r) => {
        resp = r;
      });
      return resp?.position;
    };
    assert.equal(runAt("www.twitch.tv", "/shroud", 42.5), null);
    assert.equal(runAt("clips.twitch.tv", "/FunSlug-1", 12.0), null);
    assert.equal(runAt("www.twitch.tv", "/shroud/clip/FunSlug-1", 12.0), null);
    assert.equal(runAt("www.twitch.tv", "/videos/123456789", 87.3), 87.3);
    assert.equal(runAt("www.twitch.tv", "/videos/123456789/", 87.3), 87.3);
    assert.equal(runAt("www.twitch.tv", "/videos/123456789/extra", 87.3), null);
    assert.equal(runAt("www.twitch.tv", "/videos/123456789/comments", 87.3), null);
    assert.equal(runAt("www.twitch.tv", "/videos/123456789//", 87.3), null);
    assert.equal(runAt("www.youtube.com", "/watch", 19.5), 19.5);
  });

  test("Twitch 識別子の長さ上限境界（login 64 / vod 32 / clip 128）を強制する", () => {
    assert.equal(classifyKind(`https://www.twitch.tv/${"a".repeat(64)}`), "video");
    assert.equal(classifyKind(`https://www.twitch.tv/${"a".repeat(65)}`), null);
    assert.equal(
      classifyKind(`https://www.twitch.tv/videos/${"1".repeat(32)}`),
      "video",
    );
    assert.equal(
      classifyKind(`https://www.twitch.tv/videos/${"1".repeat(33)}`),
      null,
    );
    assert.equal(
      classifyKind(`https://clips.twitch.tv/${"c".repeat(128)}`),
      "video",
    );
    assert.equal(
      classifyKind(`https://clips.twitch.tv/${"c".repeat(129)}`),
      null,
    );
  });
});

let popupImportCounter = 0;

describe("EXT-01 invoke 検証エラー応答", () => {
  test("不正な url / action / 条件不一致では { ok: false, error } を返しネイティブ送信しない", async () => {
    const sent = [];
    const created = [];
    let harness;
    try {
      harness = await loadBackgroundWithStub({
        sendNativeMessage: (cb, msg) => {
          sent.push(msg);
          cb({ ok: true });
        },
        create: (opts, cb) => {
          created.push(opts);
          cb?.({ id: 1 });
        },
      });
      const cases = [
        { msg: { type: "invoke", action: "open" }, error: "invalid_url" },
        {
          msg: { type: "invoke", url: 123, action: "open" },
          error: "invalid_url",
        },
        {
          msg: { type: "invoke", url: WATCH, action: "evil" },
          error: "invalid_action",
        },
        {
          msg: { type: "invoke", url: WATCH, action: "toString" },
          error: "invalid_action",
        },
        {
          msg: { type: "invoke", url: WATCH, action: "__proto__" },
          error: "invalid_action",
        },
        {
          msg: { type: "invoke", url: "https://example.com/", action: "open" },
          error: "unsupported_url",
        },
        {
          msg: {
            type: "invoke",
            url: "https://www.youtube.com/playlist?list=PL12345",
            action: "queue",
          },
          error: "unsupported_url",
        },
        {
          msg: {
            type: "invoke",
            url: "https://www.youtube.com/playlist?list=PL12345",
            action: "playlist_add",
            playlistId: 1,
          },
          error: "unsupported_url",
        },
        {
          msg: {
            type: "invoke",
            url: WATCH,
            action: "playlist_add",
            playlistId: 0,
          },
          error: "invalid_playlist_id",
        },
        {
          msg: {
            type: "invoke",
            url: WATCH,
            action: "playlist_add",
            playlistId: -2,
          },
          error: "invalid_playlist_id",
        },
        {
          msg: {
            type: "invoke",
            url: WATCH,
            action: "playlist_add",
            playlistId: 1.5,
          },
          error: "invalid_playlist_id",
        },
        {
          msg: {
            type: "invoke",
            url: WATCH,
            action: "playlist_add",
            playlistId: "1",
          },
          error: "invalid_playlist_id",
        },
      ];
      for (const { msg, error } of cases) {
        const res = await harness.sendTrustedMessage(msg);
        assert.deepEqual(res, { ok: false, error }, JSON.stringify(msg));
      }
      assert.equal(sent.length, 0);
      assert.equal(created.length, 0);

      // 正常系 3 種は { ok: true } を返し送信される（playlist_id は playlist_add 以外へ載せない）
      assert.deepEqual(
        await harness.sendTrustedMessage({
          type: "invoke",
          url: "https://www.youtube.com/playlist?list=PL12345",
          action: "open",
          playlistId: 9,
        }),
        { ok: true },
      );
      assert.deepEqual(
        await harness.sendTrustedMessage({
          type: "invoke",
          url: WATCH,
          action: "queue",
          playlistId: 9,
        }),
        { ok: true },
      );
      assert.deepEqual(
        await harness.sendTrustedMessage({
          type: "invoke",
          url: WATCH,
          action: "playlist_add",
          playlistId: 7,
        }),
        { ok: true },
      );
      assert.equal(sent.length, 3);
      assert.deepEqual(sent[0], {
        url: "https://www.youtube.com/playlist?list=PL12345",
        action: "open",
      });
      assert.deepEqual(sent[1], {
        url: WATCH,
        action: "queue",
      });
      assert.deepEqual(sent[2], {
        url: WATCH,
        action: "playlist_add",
        playlist_id: 7,
      });
      await flushMicrotasks();
    } finally {
      harness?.restore();
    }
  });
});

describe("EXT-02 popup.js video_position タイムアウトと二重押下抑止", () => {
  const makeElement = (id) => {
    const listeners = new Map();
    return {
      id,
      disabled: true,
      hidden: true,
      title: "",
      textContent: "",
      value: "",
      children: [],
      replaceChildren() {
        this.children = [];
      },
      append(el) {
        this.children.push(el);
      },
      addEventListener(type, fn) {
        listeners.set(type, fn);
      },
      click() {
        listeners.get("click")?.();
      },
    };
  };

  async function mountPopup(onClickPosition) {
    const elements = new Map(
      ["open", "openWithTime", "queue", "plSelect", "plAdd", "statusMsg"].map(
        (id) => [id, makeElement(id)],
      ),
    );
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevChrome = globalThis.chrome;
    const invoked = [];
    let closedCount = 0;
    let sendMsgCount = 0;

    globalThis.document = {
      getElementById: (id) => elements.get(id),
      createElement: (tag) => makeElement(tag),
    };
    globalThis.window = {
      close() {
        closedCount += 1;
      },
    };
    const chromeObj = {
      runtime: {
        lastError: null,
        sendMessage(msg, cb) {
          if (msg.type === "get_status") cb?.({ lastError: null });
          else if (msg.type === "list_playlists") cb?.({ playlists: [] });
          else if (msg.type === "invoke") {
            invoked.push(msg);
            cb?.({ ok: true });
          }
        },
      },
      tabs: {
        query(_opts, cb) {
          cb([{ id: 42, url: WATCH }]);
        },
        sendMessage(_tabId, _msg, cb) {
          sendMsgCount += 1;
          if (sendMsgCount === 1) {
            cb({ position: 30.4 });
            return;
          }
          onClickPosition(cb, chromeObj);
        },
      },
    };
    globalThis.chrome = chromeObj;
    popupImportCounter += 1;
    await import(`./popup.js?case=${popupImportCounter}`);
    return {
      elements,
      invoked,
      getClosedCount: () => closedCount,
      getSendMsgCount: () => sendMsgCount,
      restore() {
        if (prevDoc === undefined) delete globalThis.document;
        else globalThis.document = prevDoc;
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
        if (prevChrome === undefined) delete globalThis.chrome;
        else globalThis.chrome = prevChrome;
      },
    };
  }

  test("無応答タブではタイムアウトで初期 timedUrl へフォールバックし二重押下を抑止する", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    let lateCb = null;
    const popup = await mountPopup((cb) => {
      lateCb = cb;
    });
    try {
      const openTimeBtn = popup.elements.get("openWithTime");
      assert.equal(openTimeBtn.disabled, false);

      openTimeBtn.click();
      assert.equal(openTimeBtn.disabled, true);
      // 応答待ち中の二重押下を無視する
      openTimeBtn.click();
      assert.equal(popup.getSendMsgCount(), 2);
      assert.equal(popup.invoked.length, 0);

      t.mock.timers.tick(1000);
      assert.equal(popup.invoked.length, 1);
      assert.equal(popup.invoked[0].action, "open");
      assert.equal(popup.invoked[0].url, `${WATCH}&t=30`);
      assert.equal(popup.getClosedCount(), 1);

      // タイムアウト後に遅延到着した応答でも再起動しない
      lateCb?.({ position: 99 });
      assert.equal(popup.invoked.length, 1);
      assert.equal(popup.getClosedCount(), 1);
    } finally {
      popup.restore();
    }
  });

  test("同期例外・lastError・無効位置では初期 timedUrl へ、有効最新位置では最新秒へ進む", async () => {
    const cases = [
      {
        name: "sync throw",
        handler: () => {
          throw new Error("tab gone");
        },
        expected: `${WATCH}&t=30`,
      },
      {
        name: "lastError",
        handler: (cb, chromeObj) => {
          chromeObj.runtime.lastError = { message: "disconnected" };
          cb(undefined);
          chromeObj.runtime.lastError = null;
        },
        expected: `${WATCH}&t=30`,
      },
      {
        name: "invalid position",
        handler: (cb) => {
          cb({ position: Number.NaN });
        },
        expected: `${WATCH}&t=30`,
      },
      {
        name: "fresh position",
        handler: (cb) => {
          cb({ position: 45.8 });
        },
        expected: `${WATCH}&t=45`,
      },
    ];
    for (const c of cases) {
      const popup = await mountPopup(c.handler);
      try {
        const openTimeBtn = popup.elements.get("openWithTime");
        openTimeBtn.click();
        assert.equal(popup.invoked.length, 1, c.name);
        assert.equal(popup.invoked[0].url, c.expected, c.name);
        assert.equal(popup.getClosedCount(), 1, c.name);
      } finally {
        popup.restore();
      }
    }
  });
});

describe("EXT-03 openViaScheme 許可アクション検証", () => {
  test("isAllowedInvokeAction は許可 3 種のみを受理する", () => {
    assert.deepEqual([...ALLOWED_INVOKE_ACTIONS], [
      "open",
      "queue",
      "playlist_add",
    ]);
    for (const ok of ["open", "queue", "playlist_add"]) {
      assert.equal(isAllowedInvokeAction(ok), true, ok);
    }
    for (const bad of [
      "",
      "open2",
      "OPEN",
      "toString",
      "__proto__",
      "constructor",
      null,
      undefined,
      123,
    ]) {
      assert.equal(isAllowedInvokeAction(bad), false, String(bad));
    }
  });

  test("openViaScheme は非許可アクションを拒否し playlist_id を playlist_add 正整数のみに限定する", async () => {
    const created = [];
    let harness;
    try {
      harness = await loadBackgroundWithStub({
        create: (opts, cb) => {
          created.push(opts);
          cb?.(undefined);
        },
      });
      const { openViaScheme } = harness.mod;
      for (const bad of ["evil", "toString", "__proto__", "", null, undefined]) {
        assert.equal(openViaScheme(WATCH, bad), false, String(bad));
      }
      assert.equal(created.length, 0);

      assert.equal(openViaScheme(WATCH, "open", { playlistId: 9 }), true);
      assert.equal(
        openViaScheme(WATCH, "playlist_add", { playlistId: 0 }),
        true,
      );
      assert.equal(
        openViaScheme(WATCH, "playlist_add", { playlistId: 12 }),
        true,
      );
      assert.deepEqual(
        created.map((c) => c.url),
        [
          `yt-browser://open?url=${encodeURIComponent(WATCH)}`,
          `yt-browser://playlist_add?url=${encodeURIComponent(WATCH)}`,
          `yt-browser://playlist_add?url=${encodeURIComponent(WATCH)}&playlist_id=12`,
        ],
      );
    } finally {
      harness?.restore();
    }
  });
});

describe("EXT-04 list_playlists 応答型フィルタ・正規化", () => {
  test("normalizePlaylists は不正要素を除外し余分なフィールドを落とす", () => {
    assert.deepEqual(normalizePlaylists(null), []);
    assert.deepEqual(normalizePlaylists({ id: 1, name: "a" }), []);
    assert.deepEqual(
      normalizePlaylists([
        { id: 1, name: "Watch", extra: "dropped" },
        { id: 0, name: "Zero" },
        { id: -3, name: "Neg" },
        { id: 1.5, name: "Float" },
        { id: "2", name: "StrId" },
        { id: 2, name: 999 },
        { id: 3, name: null },
        null,
        undefined,
        "bad",
        { id: 4, name: "Favorites" },
      ]),
      [
        { id: 1, name: "Watch" },
        { id: 4, name: "Favorites" },
      ],
    );
  });

  test("background list_playlists ハンドラが不正要素を除外した配列を返す", async () => {
    let harness;
    try {
      harness = await loadBackgroundWithStub({
        sendNativeMessage: (cb) => {
          cb({
            ok: true,
            playlists: [
              { id: 10, name: "OK", leaked: true },
              { id: 0, name: "BadId" },
              { id: 11, name: 42 },
              null,
            ],
          });
        },
      });
      const res = await harness.sendTrustedMessage({ type: "list_playlists" });
      assert.deepEqual(res, { playlists: [{ id: 10, name: "OK" }] });
    } finally {
      harness?.restore();
    }
  });
});
