// 設定画面（src/routes/settings/+page.svelte）の保存検証・競合検出・読込変換テスト。
// SV-01: validateOptionalRange / validateAutoReadDays / validateWheelDelta の境界・不正入力
// SV-02: saveToggleSetting / saveStringSetting / saveSettingBatch のスナップショット競合検出
// SV-03: saveOptionalRangeSetting の空欄・数値入力・範囲外スキップ・待機中変更検出
// SV-04: saveSettingBatch の途中失敗時に成功済みキーだけ onCommitted が発火する
// SV-05: youtube.api_key の saveStringSetting による onCommitted スナップショット確定
// SV-06: parseSettingsFormState の 37 キー変換・境界値・既定値フォールバック・秘匿値トリム
// SV-07: saveToggleSettings / saveStringSettings / saveOptionalRangeSettings のテーブル駆動保存
// SV-08: saveDirectSetting の DB 成功直後スナップショット確定と保存中競合検出
// SV-09: 設定画面の保存キー順がリファクタ前の SETTING_KEYS 順から変わらない
import { describe, expect, test } from "vitest";
import settingsPageSource from "../routes/settings/+page.svelte?raw";
import { TONE_MAPPING_MPV } from "./i18n";
import { PIP_GEOMETRY_DEFAULT } from "./pip";
import { QUALITY_PRESETS } from "./quality";
import { CUSTOM } from "./settings-consts";
import { defaultSettingsFormState } from "./settings-diff-logic";
import {
  SETTING_KEYS,
  normalizeOptionalRaw,
  parseSettingsFormState,
  saveOptionalRangeSetting,
  saveOptionalRangeSettings,
  saveDirectSetting,
  saveSettingBatch,
  saveStringSetting,
  saveStringSettings,
  saveToggleSetting,
  saveToggleSettings,
  type SettingKey,
  validateAutoReadDays,
  validateOptionalRange,
  validateWheelDelta,
} from "./settings-save-logic";

describe("SV-01: 設定入力値の検証（範囲・自動既読日数・ホイール変化量）", () => {
  test("validateOptionalRange は空欄を受理し、空白トリム後に [min, max] を検証する", () => {
    expect(validateOptionalRange("", 10, 32)).toEqual({ ok: true, value: "" });
    expect(validateOptionalRange("  ", 10, 32)).toEqual({ ok: true, value: "" });
    expect(validateOptionalRange(" 10 ", 10, 32)).toEqual({ ok: true, value: "10" });
    expect(validateOptionalRange("32", 10, 32)).toEqual({ ok: true, value: "32" });
    expect(validateOptionalRange("0.25", 0.25, 4.0)).toEqual({
      ok: true,
      value: "0.25",
    });

    expect(validateOptionalRange("9", 10, 32)).toEqual({ ok: false, raw: "9" });
    expect(validateOptionalRange("33", 10, 32)).toEqual({ ok: false, raw: "33" });
    expect(validateOptionalRange("NaN", 10, 32)).toEqual({ ok: false, raw: "NaN" });
    expect(validateOptionalRange("Infinity", 10, 32)).toEqual({
      ok: false,
      raw: "Infinity",
    });
    expect(validateOptionalRange("abc", 0, 130)).toEqual({ ok: false, raw: "abc" });
  });

  test("validateAutoReadDays は undefined と 0 以上の整数のみ受理する", () => {
    expect(validateAutoReadDays(undefined)).toEqual({ ok: true, value: "0" });
    expect(validateAutoReadDays(0)).toEqual({ ok: true, value: "0" });
    expect(validateAutoReadDays(14)).toEqual({ ok: true, value: "14" });
    expect(validateAutoReadDays(-1)).toEqual({ ok: false, raw: "-1" });
    expect(validateAutoReadDays(1.5)).toEqual({ ok: false, raw: "1.5" });
    expect(validateAutoReadDays(Number.NaN)).toEqual({ ok: false, raw: "NaN" });
  });

  test("validateWheelDelta は undefined をスキップし ±100 以内の有限値のみ受理する", () => {
    expect(validateWheelDelta(undefined)).toEqual({ skip: true });
    expect(validateWheelDelta(-100)).toEqual({ skip: false, ok: true, value: "-100" });
    expect(validateWheelDelta(100)).toEqual({ skip: false, ok: true, value: "100" });
    expect(validateWheelDelta(101)).toEqual({ skip: false, ok: false, raw: "101" });
    expect(validateWheelDelta(Number.POSITIVE_INFINITY)).toEqual({
      skip: false,
      ok: false,
      raw: "Infinity",
    });
  });
});

describe("SV-02: 保存待ち中のスナップショット競合検出", () => {
  test("saveToggleSetting は変化無ければ true、保存中に値が変われば未保存通知と false、onCommitted は DB 成功時のみ発火", async () => {
    const writes: [string, string][] = [];
    let current = true;
    const unsaved: string[] = [];
    const committed: boolean[] = [];

    const okSame = await saveToggleSetting(
      async (k, v) => {
        writes.push([k, v]);
      },
      "pip.default",
      current,
      () => current,
      () => unsaved.push("unsaved"),
      () => committed.push(true),
    );
    expect(okSame).toBe(true);
    expect(writes).toEqual([["pip.default", "on"]]);
    expect(unsaved).toEqual([]);
    expect(committed).toEqual([true]);

    const okChanged = await saveToggleSetting(
      async (k, v) => {
        writes.push([k, v]);
        current = false;
      },
      "pip.default",
      current,
      () => current,
      () => unsaved.push("unsaved"),
      () => committed.push(true),
    );
    expect(okChanged).toBe(false);
    expect(writes).toEqual([
      ["pip.default", "on"],
      ["pip.default", "on"],
    ]);
    expect(unsaved).toEqual(["unsaved"]);
    // DB 書込は成功しているため保存中競合でも onCommitted が発火する
    expect(committed).toEqual([true, true]);

    await expect(
      saveToggleSetting(
        async () => {
          throw new Error("db error");
        },
        "pip.default",
        current,
        () => current,
        () => unsaved.push("unsaved"),
        () => committed.push(false),
      ),
    ).rejects.toThrow("db error");
    expect(committed).toEqual([true, true]);
  });

  test("saveStringSetting / saveSettingBatch は writeValue 分離と競合検出・onCommitted 発火を行う", async () => {
    const writes: [string, string][] = [];
    let screen = "DISPLAY1";
    const unsaved: string[] = [];
    const stringCommitted: string[] = [];

    expect(
      await saveStringSetting(
        async (k, v) => {
          writes.push([k, v]);
        },
        "window.screen",
        screen,
        () => screen,
        () => unsaved.push("screen"),
        () => stringCommitted.push(screen),
      ),
    ).toBe(true);
    expect(writes).toEqual([["window.screen", "DISPLAY1"]]);
    expect(stringCommitted).toEqual(["DISPLAY1"]);

    await expect(
      saveStringSetting(
        async () => {
          throw new Error("db error");
        },
        "window.screen",
        screen,
        () => screen,
        () => unsaved.push("screen"),
        () => stringCommitted.push("should-not-run"),
      ),
    ).rejects.toThrow("db error");
    expect(stringCommitted).toEqual(["DISPLAY1"]);

    let tm = "bt2390";
    let cp = "auto";
    const batchCommitted: string[] = [];
    expect(
      await saveSettingBatch(
        async (k, v) => {
          writes.push([k, v]);
          if (k === "hdr.compute_peak") {
            tm = "clip";
          }
        },
        [
          {
            key: "hdr.tone_mapping",
            snapshot: tm,
            writeValue: TONE_MAPPING_MPV[tm],
            getCurrent: () => tm,
            onCommitted: () => batchCommitted.push("hdr.tone_mapping"),
          },
          {
            key: "hdr.compute_peak",
            snapshot: cp,
            getCurrent: () => cp,
            onCommitted: () => batchCommitted.push("hdr.compute_peak"),
          },
        ],
        () => unsaved.push("hdr"),
      ),
    ).toBe(false);
    expect(writes.slice(1)).toEqual([
      ["hdr.tone_mapping", TONE_MAPPING_MPV.bt2390],
      ["hdr.compute_peak", "auto"],
    ]);
    expect(unsaved).toEqual(["hdr"]);
    expect(batchCommitted).toEqual(["hdr.tone_mapping", "hdr.compute_peak"]);
  });
});

describe("SV-03: saveOptionalRangeSetting の空欄・範囲外・競合動作", () => {
  test("空欄と範囲内は書き込み、範囲外や DB 例外時は書き込まず onCommitted を呼ばない", async () => {
    const writes: [string, string][] = [];
    const failed: string[] = [];
    const unsaved: string[] = [];
    const committed: string[] = [];

    let font = "  ";
    expect(
      await saveOptionalRangeSetting(
        async (k, v) => {
          writes.push([k, v]);
        },
        "chat.popup_font_size",
        font,
        () => font,
        10,
        32,
        (raw) => failed.push(raw),
        () => unsaved.push("font"),
        () => committed.push("empty"),
      ),
    ).toBe(true);
    expect(writes).toEqual([["chat.popup_font_size", ""]]);
    expect(committed).toEqual(["empty"]);

    font = "99";
    expect(
      await saveOptionalRangeSetting(
        async (k, v) => {
          writes.push([k, v]);
        },
        "chat.popup_font_size",
        font,
        () => font,
        10,
        32,
        (raw) => failed.push(raw),
        () => unsaved.push("font"),
        () => committed.push("out-of-range"),
      ),
    ).toBe(false);
    expect(writes).toHaveLength(1);
    expect(failed).toEqual(["99"]);
    expect(unsaved).toEqual([]);
    expect(committed).toEqual(["empty"]);

    font = "18";
    expect(
      await saveOptionalRangeSetting(
        async (k, v) => {
          writes.push([k, v]);
          font = "20";
        },
        "chat.popup_font_size",
        font,
        () => font,
        10,
        32,
        (raw) => failed.push(raw),
        () => unsaved.push("font"),
        () => committed.push("race"),
      ),
    ).toBe(false);
    expect(writes).toEqual([
      ["chat.popup_font_size", ""],
      ["chat.popup_font_size", "18"],
    ]);
    expect(unsaved).toEqual(["font"]);
    expect(committed).toEqual(["empty", "race"]);

    await expect(
      saveOptionalRangeSetting(
        async () => {
          throw new Error("db error");
        },
        "chat.popup_font_size",
        "16",
        () => "16",
        10,
        32,
        (raw) => failed.push(raw),
        () => unsaved.push("font"),
        () => committed.push("db-error"),
      ),
    ).rejects.toThrow("db error");
    expect(committed).toEqual(["empty", "race"]);

    // number / undefined（<input type="number"> バインド値）をそのまま保存・検証できる
    let speed: number | undefined = 1.5;
    const speedCommitted: Array<number | undefined> = [];
    expect(normalizeOptionalRaw(speed)).toBe("1.5");
    expect(normalizeOptionalRaw(undefined)).toBe("");
    expect(
      await saveOptionalRangeSetting(
        async (k, v) => {
          writes.push([k, v]);
        },
        "player.initial_speed",
        speed,
        () => speed,
        0.25,
        4.0,
        (raw) => failed.push(raw),
        () => unsaved.push("speed"),
        () => speedCommitted.push(speed),
      ),
    ).toBe(true);
    expect(writes.at(-1)).toEqual(["player.initial_speed", "1.5"]);
    expect(speedCommitted).toEqual([1.5]);

    speed = undefined;
    expect(
      await saveOptionalRangeSetting(
        async (k, v) => {
          writes.push([k, v]);
        },
        "player.initial_speed",
        speed,
        () => speed,
        0.25,
        4.0,
        (raw) => failed.push(raw),
        () => unsaved.push("speed"),
        () => speedCommitted.push(speed),
      ),
    ).toBe(true);
    expect(writes.at(-1)).toEqual(["player.initial_speed", ""]);
    expect(speedCommitted).toEqual([1.5, undefined]);
  });
});

describe("SV-04: saveSettingBatch の途中失敗時の部分コミット確定", () => {
  test("後続キーが例外終了しても先行して保存成功したキーのみ onCommitted が呼ばれる", async () => {
    const committed: string[] = [];
    const writes: string[] = [];
    let theme = "light";
    let lang = "en";

    await expect(
      saveSettingBatch(
        async (key) => {
          writes.push(key);
          if (key === "ui.language") {
            throw new Error("db busy");
          }
        },
        [
          {
            key: "ui.theme",
            snapshot: theme,
            getCurrent: () => theme,
            onCommitted: () => committed.push("ui.theme"),
          },
          {
            key: "ui.language",
            snapshot: lang,
            getCurrent: () => lang,
            onCommitted: () => committed.push("ui.language"),
          },
        ],
        () => {},
      ),
    ).rejects.toThrow("db busy");

    expect(writes).toEqual(["ui.theme", "ui.language"]);
    expect(committed).toEqual(["ui.theme"]);
  });

  test("先行する書き込みが完了するまで次の書き込みを開始しない", async () => {
    const writes: string[] = [];
    let releaseFirst: (() => void) | undefined;
    let firstCompleted = false;
    const entries = ["ui.theme", "ui.language"].map((key) => ({
      key,
      snapshot: key,
      getCurrent: () => key,
      onCommitted: () => {},
    }));

    const pending = saveSettingBatch(
      async (key) => {
        writes.push(key);
        if (key === "ui.theme") {
          await new Promise<void>((resolve) => {
            releaseFirst = resolve;
          });
          firstCompleted = true;
        }
        if (key === "ui.language") {
          expect(firstCompleted).toBe(true);
        }
      },
      entries,
      () => {},
    );

    expect(writes).toEqual(["ui.theme"]);
    await Promise.resolve();
    expect(writes).toEqual(["ui.theme"]);
    releaseFirst?.();
    await expect(pending).resolves.toBe(true);
    expect(writes).toEqual(["ui.theme", "ui.language"]);
  });
});

describe("SV-05: youtube.api_key の onCommitted スナップショット更新", () => {
  test("保存中に別値へ書き換わっても DB 成功直後の onCommitted で確定値へ更新される", async () => {
    const writes: [string, string][] = [];
    const unsaved: string[] = [];
    const savedSnapshot = { youtubeApiKey: "" };
    const form = { youtubeApiKey: "  AIzaSyTEST_KEY_ABC  " };

    const snap = form.youtubeApiKey.trim();
    const okConflict = await saveStringSetting(
      async (k, v) => {
        writes.push([k, v]);
        // 保存待ち中にユーザーが別のキーへ書き換えた場合を再現
        form.youtubeApiKey = "AIzaSyTEST_KEY_XYZ";
      },
      "youtube.api_key",
      snap,
      () => form.youtubeApiKey.trim(),
      () => unsaved.push("deps"),
      () => {
        savedSnapshot.youtubeApiKey = snap;
      },
    );

    expect(okConflict).toBe(false);
    expect(writes).toEqual([["youtube.api_key", "AIzaSyTEST_KEY_ABC"]]);
    expect(unsaved).toEqual(["deps"]);
    expect(savedSnapshot.youtubeApiKey).toBe("AIzaSyTEST_KEY_ABC");

    // DB 書込が失敗した場合は onCommitted が呼ばれずスナップショットを据え置く
    await expect(
      saveStringSetting(
        async () => {
          throw new Error("db error");
        },
        "youtube.api_key",
        "AIzaSyTEST_KEY_XYZ",
        () => form.youtubeApiKey.trim(),
        () => unsaved.push("deps"),
        () => {
          savedSnapshot.youtubeApiKey = "AIzaSyTEST_KEY_XYZ";
        },
      ),
    ).rejects.toThrow("db error");
    expect(savedSnapshot.youtubeApiKey).toBe("AIzaSyTEST_KEY_ABC");
  });
});

describe("SV-06: parseSettingsFormState の 37 キー変換・境界値・秘匿値トリム", () => {
  test("SETTING_KEYS は 37 キーすべて重複なく定義され、空マップでは既定値へフォールバックする", () => {
    expect(SETTING_KEYS).toHaveLength(37);
    expect(new Set(SETTING_KEYS).size).toBe(37);

    const parsed = parseSettingsFormState(
      new Map<SettingKey, string | null>(),
      QUALITY_PRESETS,
      TONE_MAPPING_MPV,
    );
    expect(parsed).toEqual(defaultSettingsFormState());
  });

  test("全 37 キーの有効値・秘匿値トリム・mpv トーンマッピング逆引きを正しく変換する", () => {
    const presetFormat = QUALITY_PRESETS[1].format;
    const values = new Map<SettingKey, string | null>([
      ["quality.format", presetFormat],
      ["sponsor.categories", JSON.stringify({ sponsor: "notify", intro: "skip" })],
      ["sponsor.show_segments", "off"],
      ["wheel.volume_delta", "-5"],
      ["pip.default", "off"],
      ["pip.fit_aspect", "off"],
      ["pip.geometry", " 640x360-16-16 "],
      ["pip.quality.format", " bestvideo[height<=720] "],
      ["feed.show_shorts", "on"],
      ["feed.notify_new", "on"],
      ["feed.auto_read_played", "on"],
      ["feed.auto_read_days", "14"],
      ["live_wait.action", " notify "],
      ["ui.shortcuts", "on"],
      ["chat.popup_show_author", "on"],
      ["chat.popup_font_size", " 18 "],
      ["chat.popup_opacity", " 0.85 "],
      ["chat.popup_close_on_end", "off"],
      ["player.initial_speed", " 1.5 "],
      ["player.initial_volume", " 80 "],
      ["player.navigate_on_play", "off"],
      ["window.screen", " DISPLAY2 "],
      ["player.close_on_eof", "on"],
      ["ui.theme", "light"],
      ["ui.density", "compact"],
      ["ui.language", "en"],
      ["ui.confirm_unsaved", "off"],
      ["hdr.tone_mapping", ` ${TONE_MAPPING_MPV.bt2390} `],
      ["hdr.compute_peak", " yes "],
      ["mpv.extra_args", "  --demuxer-max-bytes=64M  "],
      ["mpv.network_timeout_ms", " 15000 "],
      ["mpv.hwdec", " d3d11va "],
      ["mpv.demuxer_max_bytes", " 128MiB "],
      ["mpv.demuxer_max_back_bytes", " mpv "],
      ["ytdlp.path", "  C:\\tools\\yt-dlp  "],
      ["ytdlp.po_token", "  secret-po-token  "],
      ["youtube.api_key", "  AIzaSySECRET_KEY  "],
    ]);

    const parsed = parseSettingsFormState(
      values,
      QUALITY_PRESETS,
      TONE_MAPPING_MPV,
    );

    expect(parsed.selected).toBe(presetFormat);
    expect(parsed.customFormat).toBe("");
    expect(parsed.sponsorActions.sponsor).toBe("notify");
    expect(parsed.sponsorActions.intro).toBe("skip");
    expect(parsed.sponsorActions.outro).toBe("off");
    expect(parsed.sponsorShowSegments).toBe(false);
    expect(parsed.wheelDelta).toBe(-5);
    expect(parsed.pipDefault).toBe(false);
    expect(parsed.pipFitAspect).toBe(false);
    expect(parsed.pipGeometry).toBe("640x360-16-16");
    expect(parsed.pipQuality).toBe("bestvideo[height<=720]");
    expect(parsed.feedShowShorts).toBe(true);
    expect(parsed.feedNotifyNew).toBe(true);
    expect(parsed.feedAutoReadPlayed).toBe(true);
    expect(parsed.feedAutoReadDays).toBe(14);
    expect(parsed.liveWaitAction).toBe("notify");
    expect(parsed.shortcutsOn).toBe(true);
    expect(parsed.chatShowAuthor).toBe(true);
    expect(parsed.chatFontSize).toBe("18");
    expect(parsed.chatOpacity).toBe("0.85");
    expect(parsed.chatCloseOnEnd).toBe(false);
    expect(parsed.initialSpeed).toBe(1.5);
    expect(parsed.initialVolume).toBe(80);
    expect(parsed.navigateOnPlay).toBe(false);
    expect(parsed.windowScreen).toBe("DISPLAY2");
    expect(parsed.closeOnEof).toBe(true);
    expect(parsed.uiTheme).toBe("light");
    expect(parsed.uiDensity).toBe("compact");
    expect(parsed.uiLanguage).toBe("en");
    expect(parsed.confirmUnsaved).toBe(false);
    expect(parsed.toneMapping).toBe("bt2390");
    expect(parsed.computePeak).toBe("yes");
    // mpv.extra_args は読込時に前後の空白を維持する
    expect(parsed.mpvExtraArgs).toBe("  --demuxer-max-bytes=64M  ");
    expect(parsed.mpvNetworkTimeout).toBe(15000);
    expect(parsed.mpvHwdec).toBe("d3d11va");
    expect(parsed.mpvDemuxerMaxBytes).toBe("128MiB");
    expect(parsed.mpvDemuxerMaxBackBytes).toBe("mpv");
    expect(parsed.ytdlpPath).toBe("C:\\tools\\yt-dlp");
    expect(parsed.poToken).toBe("secret-po-token");
    expect(parsed.youtubeApiKey).toBe("AIzaSySECRET_KEY");
  });

  test("不正値・カスタム画質式・境界外入力は安全にフォールバックする", () => {
    const defaults = defaultSettingsFormState();
    const values = new Map<SettingKey, string | null>([
      ["quality.format", "bestvideo[fps>=60]+bestaudio"],
      ["sponsor.categories", "{invalid-json"],
      ["wheel.volume_delta", "not-a-number"],
      ["pip.geometry", "invalid-geometry"],
      ["feed.auto_read_days", "-10"],
      ["live_wait.action", "unknown"],
      ["player.initial_speed", ""],
      ["player.initial_volume", "Infinity"],
      ["hdr.tone_mapping", "unknown-tone"],
      ["hdr.compute_peak", "invalid"],
      ["mpv.network_timeout_ms", "   "],
      ["mpv.hwdec", "unsupported-hwdec"],
      ["mpv.demuxer_max_bytes", "512MiB"],
      ["mpv.demuxer_max_back_bytes", "48MiB"],
    ]);

    const parsed = parseSettingsFormState(
      values,
      QUALITY_PRESETS,
      TONE_MAPPING_MPV,
    );

    expect(parsed.selected).toBe(CUSTOM);
    expect(parsed.customFormat).toBe("bestvideo[fps>=60]+bestaudio");
    expect(parsed.sponsorActions).toEqual(defaults.sponsorActions);
    expect(parsed.wheelDelta).toBe(defaults.wheelDelta);
    expect(parsed.pipGeometry).toBe(PIP_GEOMETRY_DEFAULT);
    expect(parsed.feedAutoReadDays).toBe(0);
    expect(parsed.liveWaitAction).toBe("play");
    expect(parsed.initialSpeed).toBeUndefined();
    expect(parsed.initialVolume).toBeUndefined();
    expect(parsed.toneMapping).toBe(defaults.toneMapping);
    expect(parsed.computePeak).toBe(defaults.computePeak);
    expect(parsed.mpvNetworkTimeout).toBeUndefined();
    expect(parsed.mpvHwdec).toBe(defaults.mpvHwdec);
    expect(parsed.mpvDemuxerMaxBytes).toBe("48MiB");
    expect(parsed.mpvDemuxerMaxBackBytes).toBe("16MiB");
  });
});

describe("SV-07: テーブル駆動保存ランナーと onCommitted 即時発火", () => {
  test("saveToggleSettings は変更項目のみ書き込み、保存中競合時も DB 成功直後に onCommitted を呼ぶ", async () => {
    const writes: [string, string][] = [];
    const unsaved: string[] = [];
    const form = { pipDefault: false, pipFitAspect: true };
    const saved = { pipDefault: true, pipFitAspect: true };

    const ok = await saveToggleSettings(
      async (k, v) => {
        writes.push([k, v]);
        // 保存待ち中にユーザーが戻した競合を再現
        form.pipDefault = true;
      },
      [
        {
          key: "pip.default",
          getCurrent: () => form.pipDefault,
          getSaved: () => saved.pipDefault,
          onUnsaved: () => unsaved.push("pip.default"),
          onCommitted: (v) => {
            saved.pipDefault = v;
          },
        },
        {
          key: "pip.fit_aspect",
          getCurrent: () => form.pipFitAspect,
          getSaved: () => saved.pipFitAspect,
          onUnsaved: () => unsaved.push("pip.fit_aspect"),
          onCommitted: (v) => {
            saved.pipFitAspect = v;
          },
        },
      ],
    );

    expect(ok).toBe(false);
    expect(writes).toEqual([["pip.default", "off"]]);
    expect(unsaved).toEqual(["pip.default"]);
    expect(saved.pipDefault).toBe(false);
    expect(saved.pipFitAspect).toBe(true);
  });

  test("saveStringSettings は trim オプションと onCommitted 即時確定を両立する", async () => {
    const writes: [string, string][] = [];
    const unsaved: string[] = [];
    const form = {
      ytdlpPath: "  /usr/bin/yt-dlp  ",
      windowScreen: "DISPLAY1",
      mpvHwdec: "no",
    };
    const saved = {
      ytdlpPath: "/usr/bin/yt-dlp",
      windowScreen: "DISPLAY1",
      mpvHwdec: "auto-safe",
    };

    const ok = await saveStringSettings(
      async (k, v) => {
        writes.push([k, v]);
        if (k === "mpv.hwdec") {
          form.mpvHwdec = "vulkan";
        }
      },
      [
        {
          key: "ytdlp.path",
          trim: true,
          getCurrent: () => form.ytdlpPath,
          getSaved: () => saved.ytdlpPath,
          onUnsaved: () => unsaved.push("ytdlp.path"),
          onCommitted: (v) => {
            saved.ytdlpPath = v;
          },
        },
        {
          key: "window.screen",
          getCurrent: () => form.windowScreen,
          getSaved: () => saved.windowScreen,
          onUnsaved: () => unsaved.push("window.screen"),
          onCommitted: (v) => {
            saved.windowScreen = v;
          },
        },
        {
          key: "mpv.hwdec",
          getCurrent: () => form.mpvHwdec,
          getSaved: () => saved.mpvHwdec,
          onUnsaved: () => unsaved.push("mpv.hwdec"),
          onCommitted: (v) => {
            saved.mpvHwdec = v;
          },
        },
      ],
    );

    expect(ok).toBe(false);
    expect(writes).toEqual([["mpv.hwdec", "no"]]);
    expect(unsaved).toEqual(["mpv.hwdec"]);
    expect(saved.mpvHwdec).toBe("no");
  });

  test("mpv.demuxer_max_bytes / mpv.demuxer_max_back_bytes の saveStringSettings は競合時も onCommitted で即時確定する", async () => {
    const writes: [string, string][] = [];
    const unsaved: string[] = [];
    const form = {
      mpvDemuxerMaxBytes: "128MiB",
      mpvDemuxerMaxBackBytes: "mpv",
    };
    const saved = {
      mpvDemuxerMaxBytes: "48MiB",
      mpvDemuxerMaxBackBytes: "16MiB",
    };

    const ok = await saveStringSettings(
      async (k, v) => {
        writes.push([k, v]);
        if (k === "mpv.demuxer_max_bytes") {
          // DB 書込完了前にユーザーが画面を変更した競合を再現
          form.mpvDemuxerMaxBytes = "256MiB";
        }
      },
      [
        {
          key: "mpv.demuxer_max_bytes",
          getCurrent: () => form.mpvDemuxerMaxBytes,
          getSaved: () => saved.mpvDemuxerMaxBytes,
          onUnsaved: () => unsaved.push("mpv.demuxer_max_bytes"),
          onCommitted: (v) => {
            saved.mpvDemuxerMaxBytes = v;
          },
        },
        {
          key: "mpv.demuxer_max_back_bytes",
          getCurrent: () => form.mpvDemuxerMaxBackBytes,
          getSaved: () => saved.mpvDemuxerMaxBackBytes,
          onUnsaved: () => unsaved.push("mpv.demuxer_max_back_bytes"),
          onCommitted: (v) => {
            saved.mpvDemuxerMaxBackBytes = v;
          },
        },
      ],
    );

    expect(ok).toBe(false);
    expect(writes).toEqual([
      ["mpv.demuxer_max_bytes", "128MiB"],
      ["mpv.demuxer_max_back_bytes", "mpv"],
    ]);
    expect(unsaved).toEqual(["mpv.demuxer_max_bytes"]);
    // 競合したキーも DB に書かれたスナップショット値で即時確定される
    expect(saved.mpvDemuxerMaxBytes).toBe("128MiB");
    expect(saved.mpvDemuxerMaxBackBytes).toBe("mpv");
  });

  test("saveOptionalRangeSettings は範囲外を拒否し、有効値では競合時も onCommitted を発火する", async () => {
    const writes: [string, string][] = [];
    const failed: string[] = [];
    const unsaved: string[] = [];
    const form: { chatFontSize: string; initialSpeed: number | undefined } = {
      chatFontSize: "99",
      initialSpeed: 1.25,
    };
    const saved: { chatFontSize: string; initialSpeed: number | undefined } = {
      chatFontSize: "14",
      initialSpeed: undefined,
    };

    const ok = await saveOptionalRangeSettings(
      async (k, v) => {
        writes.push([k, v]);
        form.initialSpeed = 2.0;
      },
      [
        {
          key: "chat.popup_font_size",
          getCurrentRaw: () => form.chatFontSize,
          getSavedRaw: () => saved.chatFontSize,
          min: 10,
          max: 32,
          onFailed: (raw) => failed.push(raw),
          onUnsaved: () => unsaved.push("chat.popup_font_size"),
          onCommitted: (v) => {
            saved.chatFontSize = v;
          },
        },
        {
          key: "player.initial_speed",
          getCurrentRaw: () => form.initialSpeed,
          getSavedRaw: () => saved.initialSpeed,
          min: 0.25,
          max: 4.0,
          onFailed: (raw) => failed.push(raw),
          onUnsaved: () => unsaved.push("player.initial_speed"),
          onCommitted: (v) => {
            saved.initialSpeed = v === "" ? undefined : Number(v);
          },
        },
      ],
    );

    expect(ok).toBe(false);
    expect(failed).toEqual(["99"]);
    expect(writes).toEqual([["player.initial_speed", "1.25"]]);
    expect(unsaved).toEqual(["player.initial_speed"]);
    expect(saved.chatFontSize).toBe("14");
    expect(saved.initialSpeed).toBe(1.25);
  });
});


describe("SV-08: 直接保存のスナップショット確定と競合検出", () => {
  test("saveDirectSetting は DB 成功直後に確定し、保存中の再編集を未保存として残す", async () => {
    const writes: [string, string][] = [];
    const unsaved: string[] = [];
    let current = "10";
    let committed = "0";

    const okConflict = await saveDirectSetting(
      async (k, v) => {
        writes.push([k, v]);
        current = "20";
      },
      "feed.auto_read_days",
      "10",
      () => {
        committed = "10";
      },
      () => current === "10",
      () => unsaved.push("feed"),
    );

    expect(okConflict).toBe(false);
    expect(writes).toEqual([["feed.auto_read_days", "10"]]);
    expect(committed).toBe("10");
    expect(unsaved).toEqual(["feed"]);

    current = "10";
    const okSame = await saveDirectSetting(
      async (k, v) => {
        writes.push([k, v]);
      },
      "feed.auto_read_days",
      "10",
      () => {
        committed = "10";
      },
      () => current === "10",
      () => unsaved.push("feed-again"),
    );
    expect(okSame).toBe(true);
    expect(unsaved).toEqual(["feed"]);

    committed = "0";
    await expect(
      saveDirectSetting(
        async () => {
          throw new Error("db error");
        },
        "feed.auto_read_days",
        "10",
        () => {
          committed = "10";
        },
        () => true,
        () => unsaved.push("feed-error"),
      ),
    ).rejects.toThrow("db error");
    expect(committed).toBe("0");
    expect(unsaved).toEqual(["feed"]);
  });
});


describe("SV-09: 設定画面の保存順序", () => {
  test("save 内のキー出現順は SETTING_KEYS の従来順と一致する", () => {
    const source = settingsPageSource;
    const start = source.indexOf("async function save");
    const end = source.indexOf("async function refreshYtApiStatus", start);
    expect(start).toBeGreaterThanOrEqual(0);
    expect(end).toBeGreaterThan(start);
    const saveBody = source.slice(start, end);

    const positions = SETTING_KEYS.map((key) => {
      const pos = saveBody.indexOf(`"${key}"`);
      expect(pos, `${key} が save 内に無い`).toBeGreaterThanOrEqual(0);
      return pos;
    });
    expect(positions).toEqual([...positions].sort((a, b) => a - b));

    // 書き込み開始順は save 内の呼び出し順に依存する。呼び出しが await 無しで
    // 後回しにされると SV-04 のバッチ内順序検証だけでは全体順を保証できない。
    for (const name of ["saveDirectSetting", "saveSettingBatch"] as const) {
      for (const m of saveBody.matchAll(new RegExp(`${name}\\s*\\(`, "g"))) {
        const prefix = saveBody.slice(Math.max(0, m.index - 30), m.index);
        expect(prefix, `${name} は await して呼ぶ`).toMatch(/await\s*$/);
      }
    }
  });
});
