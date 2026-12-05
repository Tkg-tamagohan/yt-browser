// 設定画面（src/routes/settings/+page.svelte）の保存検証・競合検出・読込変換ヘルパー。
// チェックボックスの on/off、任意入力＋範囲チェック、文字列設定の保存中に
// ユーザーが画面を再操作した場合の未保存検出と、DB 値のデシリアライズを共通化する。

import {
  popupCloseOnEndEnabled,
  popupShowAuthorEnabled,
} from "$lib/chat-popup-logic";
import { closeOnEofEnabled } from "$lib/eof-logic";
import {
  feedAutoReadDays as parseFeedAutoReadDays,
  feedAutoReadPlayedEnabled,
  feedNotifyNewEnabled,
  feedShowShortsEnabled,
} from "$lib/feed-settings";
import {
  isValidPipGeometry,
  pipDefaultEnabled,
  pipFitAspectEnabled,
} from "$lib/pip";
import {
  CUSTOM,
  DEMUXER_MAX_BACK_BYTES_OPTIONS,
  DEMUXER_MAX_BYTES_OPTIONS,
  HWDEC_MODES,
  SPONSOR_CATEGORIES,
  TONE_MAPPINGS,
} from "$lib/settings-consts";
import {
  defaultSettingsFormState,
  type SettingsFormState,
} from "$lib/settings-diff-logic";
import { shortcutsEnabled as parseShortcutsEnabled } from "$lib/shortcuts-logic";
import {
  playerNavigateOnPlay as parseNavigateOnPlay,
  uiConfirmUnsaved as parseConfirmUnsaved,
  uiDensity as parseUiDensity,
  uiLanguage as parseUiLanguage,
  uiTheme as parseUiTheme,
} from "$lib/ui-logic";

export const SETTING_KEYS = [
  "quality.format",
  "sponsor.categories",
  "sponsor.show_segments",
  "wheel.volume_delta",
  "pip.default",
  "pip.fit_aspect",
  "pip.geometry",
  "pip.quality.format",
  "feed.show_shorts",
  "feed.notify_new",
  "feed.auto_read_played",
  "feed.auto_read_days",
  "live_wait.action",
  "ui.shortcuts",
  "chat.popup_show_author",
  "chat.popup_font_size",
  "chat.popup_opacity",
  "chat.popup_close_on_end",
  "player.initial_speed",
  "player.initial_volume",
  "player.navigate_on_play",
  "window.screen",
  "player.close_on_eof",
  "ui.theme",
  "ui.density",
  "ui.language",
  "ui.confirm_unsaved",
  "hdr.tone_mapping",
  "hdr.compute_peak",
  "mpv.extra_args",
  "mpv.network_timeout_ms",
  "mpv.hwdec",
  "mpv.demuxer_max_bytes",
  "mpv.demuxer_max_back_bytes",
  "ytdlp.path",
  "ytdlp.po_token",
  "youtube.api_key",
] as const;

export type SettingKey = (typeof SETTING_KEYS)[number];

export type SettingPreset = { format: string };

export type SettingValuesSource =
  | ReadonlyMap<SettingKey, string | null>
  | Readonly<Partial<Record<SettingKey, string | null>>>;

function parseOptNum(s: string | null): number | undefined {
  if (s === null) return undefined;
  const trimmed = s.trim();
  if (trimmed === "") return undefined;
  const n = Number(trimmed);
  return Number.isFinite(n) ? n : undefined;
}

function isValuesMap(
  src: SettingValuesSource,
): src is ReadonlyMap<SettingKey, string | null> {
  return (
    typeof (src as ReadonlyMap<SettingKey, string | null>).get === "function"
  );
}

/// DB から読み込んだキー別の生文字列群を SettingsFormState へ変換する。
export function parseSettingsFormState(
  values: SettingValuesSource,
  presets: readonly SettingPreset[],
  toneMappingMpv: Record<string, string>,
): SettingsFormState {
  const raw = (key: SettingKey): string | null =>
    isValuesMap(values) ? (values.get(key) ?? null) : (values[key] ?? null);

  const next = defaultSettingsFormState();

  const stored = raw("quality.format");
  if (stored) {
    if (presets.some((p) => p.format === stored)) {
      next.selected = stored;
    } else {
      next.selected = CUSTOM;
      next.customFormat = stored;
    }
  }
  const sponsorRaw = raw("sponsor.categories");
  const sponsorShowRaw = raw("sponsor.show_segments");
  const wheelRaw = raw("wheel.volume_delta");
  next.pipDefault = pipDefaultEnabled(raw("pip.default"));
  next.pipFitAspect = pipFitAspectEnabled(raw("pip.fit_aspect"));
  const pipGeoRaw = raw("pip.geometry");
  if (pipGeoRaw !== null && isValidPipGeometry(pipGeoRaw.trim())) {
    next.pipGeometry = pipGeoRaw.trim();
  }
  const pipQualityRaw = raw("pip.quality.format");
  if (pipQualityRaw !== null) {
    next.pipQuality = pipQualityRaw.trim();
  }
  next.feedShowShorts = feedShowShortsEnabled(raw("feed.show_shorts"));
  // feed.notify_new / feed.auto_read_*（FR-58・FR-64、仕様決定 CI・CO）。
  // 解釈は Rust 側と同じで、未設定・その他の値は既定（off / 0=無効）
  next.feedNotifyNew = feedNotifyNewEnabled(raw("feed.notify_new"));
  next.feedAutoReadPlayed = feedAutoReadPlayedEnabled(
    raw("feed.auto_read_played"),
  );
  next.feedAutoReadDays = parseFeedAutoReadDays(raw("feed.auto_read_days"));
  const liveWaitRaw = raw("live_wait.action");
  // 未設定・その他の値は play（仕様決定 BT(3) の既定）
  next.liveWaitAction = liveWaitRaw?.trim() === "notify" ? "notify" : "play";
  // ui.shortcuts（FR-79、仕様決定 DD）。解釈は feed.* 系の on/off と同じ
  next.shortcutsOn = parseShortcutsEnabled(raw("ui.shortcuts"));
  // chat.popup_*（FR-68、仕様決定 CS）。投稿者名は on 系のみ表示、
  // 文字サイズ・不透明度は保存文字列をそのまま欄に戻す
  next.chatShowAuthor = popupShowAuthorEnabled(raw("chat.popup_show_author"));
  const chatFontRaw = raw("chat.popup_font_size");
  if (chatFontRaw !== null) {
    next.chatFontSize = chatFontRaw.trim();
  }
  const chatOpacityRaw = raw("chat.popup_opacity");
  if (chatOpacityRaw !== null) {
    next.chatOpacity = chatOpacityRaw.trim();
  }
  next.chatCloseOnEnd = popupCloseOnEndEnabled(
    raw("chat.popup_close_on_end"),
  );
  next.initialSpeed = parseOptNum(raw("player.initial_speed"));
  next.initialVolume = parseOptNum(raw("player.initial_volume"));
  next.navigateOnPlay = parseNavigateOnPlay(raw("player.navigate_on_play"));
  const screenRaw = raw("window.screen");
  if (screenRaw !== null) {
    next.windowScreen = screenRaw.trim();
  }
  // player.close_on_eof（FR-43、仕様決定 BS）。解釈は Rust 側と同じ
  // 明示的な on 系値のみで、未設定・その他は off（既定）
  next.closeOnEof = closeOnEofEnabled(raw("player.close_on_eof"));
  // ui.theme / ui.density / ui.language / ui.confirm_unsaved
  // （FR-76・FR-77・FR-81・FR-91、仕様決定 DA・DB・DF・DT）
  next.uiTheme = parseUiTheme(raw("ui.theme"));
  next.uiDensity = parseUiDensity(raw("ui.density"));
  next.uiLanguage = parseUiLanguage(raw("ui.language"));
  next.confirmUnsaved = parseConfirmUnsaved(raw("ui.confirm_unsaved"));
  const toneRaw = raw("hdr.tone_mapping");
  if (toneRaw !== null) {
    const v = toneRaw.trim();
    // DB には mpv の値（bt.2390 等）が入るので、選択肢 ID へ逆引きする
    const id = Object.entries(toneMappingMpv).find(
      ([, mpv]) => mpv === v,
    )?.[0];
    if (TONE_MAPPINGS.includes(v)) {
      next.toneMapping = v;
    } else if (id) {
      next.toneMapping = id;
    }
  }
  const peakRaw = raw("hdr.compute_peak");
  if (peakRaw !== null && ["auto", "yes", "no"].includes(peakRaw.trim())) {
    next.computePeak = peakRaw.trim();
  }
  const extraRaw = raw("mpv.extra_args");
  if (extraRaw !== null) {
    next.mpvExtraArgs = extraRaw;
  }
  next.mpvNetworkTimeout = parseOptNum(raw("mpv.network_timeout_ms"));
  const hwRaw = raw("mpv.hwdec");
  if (
    hwRaw !== null &&
    (HWDEC_MODES as readonly string[]).includes(hwRaw.trim())
  ) {
    next.mpvHwdec = hwRaw.trim();
  }
  const demuxMaxRaw = raw("mpv.demuxer_max_bytes");
  if (
    demuxMaxRaw !== null &&
    (DEMUXER_MAX_BYTES_OPTIONS as readonly string[]).includes(
      demuxMaxRaw.trim(),
    )
  ) {
    next.mpvDemuxerMaxBytes = demuxMaxRaw.trim();
  }
  const demuxBackRaw = raw("mpv.demuxer_max_back_bytes");
  if (
    demuxBackRaw !== null &&
    (DEMUXER_MAX_BACK_BYTES_OPTIONS as readonly string[]).includes(
      demuxBackRaw.trim(),
    )
  ) {
    next.mpvDemuxerMaxBackBytes = demuxBackRaw.trim();
  }
  // ytdlp.path（FR-72、仕様決定 CW）。空・未設定は自動検出
  const ytdlpPathRaw = raw("ytdlp.path");
  if (ytdlpPathRaw !== null) {
    next.ytdlpPath = ytdlpPathRaw.trim();
  }
  // ytdlp.po_token（FR-86、仕様決定 DK）。空・未設定は未設定
  const poTokenRaw = raw("ytdlp.po_token");
  if (poTokenRaw !== null) {
    next.poToken = poTokenRaw.trim();
  }
  // youtube.api_key（FR-97、仕様決定 EC）。空・未設定は未設定
  const ytApiKeyRaw = raw("youtube.api_key");
  if (ytApiKeyRaw !== null) {
    next.youtubeApiKey = ytApiKeyRaw.trim();
  }
  if (wheelRaw !== null) {
    const n = Number(wheelRaw);
    if (Number.isFinite(n)) next.wheelDelta = n;
  }
  // 未設定・その他の値は on（仕様決定 BI）
  next.sponsorShowSegments = sponsorShowRaw !== "off";
  if (sponsorRaw) {
    try {
      const parsed = JSON.parse(sponsorRaw) as Record<string, string>;
      next.sponsorActions = {
        ...next.sponsorActions,
        ...Object.fromEntries(
          SPONSOR_CATEGORIES.filter((c) => c in parsed).map((c) => [
            c,
            parsed[c],
          ]),
        ),
      };
    } catch {
      // JSON 壊れは既定のままにする
    }
  }

  return next;
}

export type SetterFn = (key: string, value: string) => Promise<void>;

export type RangeResult =
  | { ok: true; value: string }
  | { ok: false; raw: string };

export type WheelDeltaResult =
  | { skip: true }
  | { skip: false; ok: true; value: string }
  | { skip: false; ok: false; raw: string };

/// 空欄は既定値リセット（""）として受理し、非空は有限数値 [min, max] を検証する
export function validateOptionalRange(
  raw: string,
  min: number,
  max: number,
): RangeResult {
  const trimmed = raw.trim();
  if (trimmed === "") {
    return { ok: true, value: "" };
  }
  const n = Number(trimmed);
  if (Number.isFinite(n) && n >= min && n <= max) {
    return { ok: true, value: trimmed };
  }
  return { ok: false, raw: trimmed };
}

/// feed.auto_read_days の入力検証（未定義または 0 以上の整数を受理）
export function validateAutoReadDays(ad: number | undefined): RangeResult {
  if (ad === undefined || (Number.isInteger(ad) && ad >= 0)) {
    return { ok: true, value: String(ad ?? 0) };
  }
  return { ok: false, raw: String(ad) };
}

/// wheel.volume_delta の入力検証（未定義は保存スキップ、有限数値かつ ±100 以内）
export function validateWheelDelta(
  delta: number | undefined,
): WheelDeltaResult {
  if (delta === undefined) {
    return { skip: true };
  }
  if (!Number.isFinite(delta) || Math.abs(delta) > 100) {
    return { skip: false, ok: false, raw: String(delta) };
  }
  return { skip: false, ok: true, value: String(delta) };
}

/// 数値・文字列フォーム値の比較・検証用に前後の空白を取り除いた文字列へ揃える
export function normalizeOptionalRaw(
  raw: string | number | null | undefined,
): string {
  if (typeof raw === "number") {
    return Number.isFinite(raw) ? String(raw) : "";
  }
  return typeof raw === "string" ? raw.trim() : "";
}

/// 真偽値設定を on/off で保存し、保存待ち中の画面変更を検知する
export async function saveToggleSetting(
  setSetting: SetterFn,
  key: string,
  snapshot: boolean,
  getCurrent: () => boolean,
  onUnsaved: () => void,
  onCommitted: () => void,
): Promise<boolean> {
  await setSetting(key, snapshot ? "on" : "off");
  onCommitted();
  if (getCurrent() !== snapshot) {
    onUnsaved();
    return false;
  }
  return true;
}

/// 文字列設定を保存し、保存待ち中の画面変更を検知する
export async function saveStringSetting(
  setSetting: SetterFn,
  key: string,
  snapshot: string,
  getCurrent: () => string,
  onUnsaved: () => void,
  onCommitted: () => void,
): Promise<boolean> {
  await setSetting(key, snapshot);
  onCommitted();
  if (getCurrent() !== snapshot) {
    onUnsaved();
    return false;
  }
  return true;
}

/// ヘルパー化しにくい直接保存について、DB 書込成功直後のスナップショット確定と
/// 保存待ち中の画面変更検知だけを共通化する
export async function saveDirectSetting(
  setSetting: SetterFn,
  key: string,
  writeValue: string,
  onCommitted: () => void,
  isUnchanged: () => boolean,
  onUnsaved: () => void,
): Promise<boolean> {
  await setSetting(key, writeValue);
  onCommitted();
  if (!isUnchanged()) {
    onUnsaved();
    return false;
  }
  return true;
}

/// 任意入力・範囲付き設定を検証して保存し、不正時や待機中の画面変更を通知する
export async function saveOptionalRangeSetting(
  setSetting: SetterFn,
  key: string,
  snapshotRaw: string | number | null | undefined,
  getCurrentRaw: () => string | number | null | undefined,
  min: number,
  max: number,
  onFailed: (raw: string) => void,
  onUnsaved: () => void,
  onCommitted: () => void,
): Promise<boolean> {
  const snapshot = normalizeOptionalRaw(snapshotRaw);
  const res = validateOptionalRange(snapshot, min, max);
  let ok = true;
  if (res.ok) {
    await setSetting(key, res.value);
    onCommitted();
  } else {
    ok = false;
    onFailed(res.raw);
  }
  if (normalizeOptionalRaw(getCurrentRaw()) !== snapshot) {
    ok = false;
    onUnsaved();
  }
  return ok;
}

export type BatchEntry = {
  key: string;
  snapshot: string;
  writeValue?: string;
  getCurrent: () => string;
  onCommitted: () => void;
};

/// 先に全スナップショットを確定した複数キーを順次保存し、コミット済みキーから確定する
export async function saveSettingBatch(
  setSetting: SetterFn,
  entries: BatchEntry[],
  onUnsaved: () => void,
): Promise<boolean> {
  for (const e of entries) {
    await setSetting(e.key, e.writeValue ?? e.snapshot);
    e.onCommitted();
  }
  if (entries.some((e) => e.getCurrent() !== e.snapshot)) {
    onUnsaved();
    return false;
  }
  return true;
}

export type ToggleSettingDescriptor = {
  key: SettingKey;
  getCurrent: () => boolean;
  getSaved: () => boolean;
  onUnsaved: () => void;
  onCommitted: (value: boolean) => void;
};

export type StringSettingDescriptor = {
  key: SettingKey;
  trim?: boolean;
  getCurrent: () => string;
  getSaved: () => string;
  onUnsaved: () => void;
  onCommitted: (value: string) => void;
};

export type OptionalRangeSettingDescriptor = {
  key: SettingKey;
  getCurrentRaw: () => string | number | null | undefined;
  getSavedRaw: () => string | number | null | undefined;
  min: number;
  max: number;
  onFailed: (raw: string) => void;
  onUnsaved: () => void;
  onCommitted: (normalized: string) => void;
};

/// 記述子配列に従い、変更のある真偽値設定を保存する。
/// DB 書込成功直後に saveToggleSetting 内の onCommitted 経由で各記述子の onCommitted を即座に発火する。
export async function saveToggleSettings(
  setSetting: SetterFn,
  descriptors: readonly ToggleSettingDescriptor[],
): Promise<boolean> {
  let allValid = true;
  for (const d of descriptors) {
    const snap = d.getCurrent();
    if (snap === d.getSaved()) continue;
    const ok = await saveToggleSetting(
      setSetting,
      d.key,
      snap,
      d.getCurrent,
      d.onUnsaved,
      () => d.onCommitted(snap),
    );
    if (!ok) allValid = false;
  }
  return allValid;
}

/// 記述子配列に従い、変更のある文字列設定を保存する。
/// DB 書込成功直後に saveStringSetting 内の onCommitted 経由で各記述子の onCommitted を即座に発火する。
export async function saveStringSettings(
  setSetting: SetterFn,
  descriptors: readonly StringSettingDescriptor[],
): Promise<boolean> {
  let allValid = true;
  for (const d of descriptors) {
    const read = () => {
      const v = d.getCurrent();
      return d.trim ? v.trim() : v;
    };
    const saved = d.trim ? d.getSaved().trim() : d.getSaved();
    const snap = read();
    if (snap === saved) continue;
    const ok = await saveStringSetting(
      setSetting,
      d.key,
      snap,
      read,
      d.onUnsaved,
      () => d.onCommitted(snap),
    );
    if (!ok) allValid = false;
  }
  return allValid;
}

/// 記述子配列に従い、変更のある任意入力・範囲付き設定を検証・保存する。
/// DB 書込成功直後に saveOptionalRangeSetting 内の onCommitted 経由で各記述子の onCommitted を即座に発火する。
export async function saveOptionalRangeSettings(
  setSetting: SetterFn,
  descriptors: readonly OptionalRangeSettingDescriptor[],
): Promise<boolean> {
  let allValid = true;
  for (const d of descriptors) {
    const snap = normalizeOptionalRaw(d.getCurrentRaw());
    if (snap === normalizeOptionalRaw(d.getSavedRaw())) continue;
    const ok = await saveOptionalRangeSetting(
      setSetting,
      d.key,
      snap,
      d.getCurrentRaw,
      d.min,
      d.max,
      d.onFailed,
      d.onUnsaved,
      () => d.onCommitted(snap),
    );
    if (!ok) allValid = false;
  }
  return allValid;
}
