// 拡張側の URL・位置ロジックの回帰テスト（FR-17・FR-51、仕様決定 AC・CB・DN）
// CB-01: withTimeParam — t= の付与・既存 t= の上書き・他クエリの温存
// CB-02: hasUsablePosition — t= を付ける意味がある再生位置の判定
// CB-03: classifyKind / classify / schemePrefix — URL 種別判定と末尾境界
// CB-04: manifest.json・popup.html/js・shared.js 間の構文・DOM ID・export 整合
// CB-05: formatPositionPreview — 再生位置プレビュー文字列（M:SS / H:MM:SS / 無効値）
// CB-06: runWithTimeout / formatNativeErrorReason — タイムアウト識別とエラー文言分岐
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import * as sharedExports from "./shared.js";
import {
  classify,
  classifyKind,
  formatNativeErrorReason,
  formatPositionPreview,
  hasUsablePosition,
  isTrustedExtensionSender,
  runWithTimeout,
  schemePrefix,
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
