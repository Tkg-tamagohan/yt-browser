// i18n 基盤（要件定義 §5、FR-81、仕様決定 DF、Issue #240）。
// UI 文字列をメッセージキーで管理し、ja / en の各辞書を独立チャンクとして
// 動的 import で遅延ロードする。直近選択言語を localStorage にキャッシュし、
// ルートマウント前（+layout.ts の load）に 1 言語だけ先読みすることで
// 初回バンドル負荷を抑えつつ英語ユーザーの日本語フラッシュを防ぐ。
// 言語切替は単調増加の localeReqSeq で古い非同期応答を破棄し、
// ロード失敗時は現在ロード済み辞書を維持して通知する。

import { i18nLocale, LOCALE_LOAD_FAILED_KEY } from "./i18n-locale.svelte";
import { notify } from "./notices.svelte";
import type { MessageKey } from "./i18n-ja";

export type { MessageKey };

export const LOCALES = ["ja", "en"] as const;
export type Locale = (typeof LOCALES)[number];

export type MessageDict = Partial<Record<MessageKey, string>>;
export type LocaleLoader = (locale: Locale) => Promise<MessageDict>;
export type LocaleErrorNotifier = (msg: string, locale: Locale) => void;

const LOCALE_CACHE_KEY = "yb_ui_language";

const loadedMessages: Partial<Record<Locale, MessageDict>> = {};

const defaultLocaleLoader: LocaleLoader = async (locale) => {
  if (locale === "ja") {
    const mod = await import("./i18n-ja");
    return mod.ja;
  }
  const mod = await import("./i18n-en");
  return mod.en;
};

const defaultErrorNotifier: LocaleErrorNotifier = (msg) => {
  notify(msg);
};

let localeLoader: LocaleLoader = defaultLocaleLoader;
let errorNotifier: LocaleErrorNotifier = defaultErrorNotifier;
let localeReqSeq = 0;

function isLocale(value: string | null | undefined): value is Locale {
  return value === "ja" || value === "en";
}

/// localStorage にキャッシュされた直近選択言語を返す。未保存や不正値・
/// ストレージ利用不可時は既定の ja を返す。
export function readCachedLocale(): Locale {
  try {
    if (typeof localStorage === "undefined") return "ja";
    const raw = localStorage.getItem(LOCALE_CACHE_KEY);
    return isLocale(raw) ? raw : "ja";
  } catch {
    return "ja";
  }
}

function writeCachedLocale(locale: Locale): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(LOCALE_CACHE_KEY, locale);
  } catch {
    // プライベートモード等で書き込み不可でも動作は継続する
  }
}

/// ルートマウント前に直近選択言語の 1 チャンクだけを先読みする（Issue #240）。
/// +layout.ts の load() から呼ばれ、初回描画前に現行辞書を確定させる。
export async function preloadInitialLocale(): Promise<Locale> {
  const initial = readCachedLocale();
  await setLocale(initial);
  if (typeof document !== "undefined") {
    document.documentElement.lang = i18nLocale.current;
  }
  return i18nLocale.current;
}

/// 指定ロケールの辞書チャンクだけをメモリへ先読みする（現行ロケールは変えない）。
/// 複数言語を突き合わせるテスト（LN-01 等）で利用する。
export async function loadLocale(locale: Locale): Promise<void> {
  if (loadedMessages[locale]) return;
  loadedMessages[locale] = await localeLoader(locale);
  i18nLocale.version += 1;
}

/// 現行ロケールを切り替える。辞書が未ロードの場合は該当 1 言語のチャンクを
/// 動的 import する。連続切替（en → ja → en 等）で古い非同期応答が後から
/// 到着した場合は localeReqSeq の不一致で破棄する。
/// ロード失敗時は現在ロード済みのロケール・辞書を維持したまま通知する。
export async function setLocale(locale: Locale): Promise<boolean> {
  const req = ++localeReqSeq;
  const cached = loadedMessages[locale];
  if (cached) {
    i18nLocale.current = locale;
    i18nLocale.version += 1;
    writeCachedLocale(locale);
    return true;
  }
  try {
    const dict = await localeLoader(locale);
    // ロード待ち中に新しい切替要求が発行されていたら古い応答を破棄する
    if (req !== localeReqSeq) {
      return false;
    }
    loadedMessages[locale] = dict;
    i18nLocale.current = locale;
    i18nLocale.version += 1;
    writeCachedLocale(locale);
    return true;
  } catch {
    if (req === localeReqSeq) {
      const resolved = resolveMessage(
        i18nLocale.current,
        LOCALE_LOAD_FAILED_KEY,
      );
      const msg =
        resolved === LOCALE_LOAD_FAILED_KEY
          ? `Failed to load language resources (${locale})`
          : resolved.replace(/\{locale\}/g, locale);
      errorNotifier(msg, locale);
    }
    return false;
  }
}

/// 現行ロケール。フォーマッタなど表示系の言語分岐に使う
export function currentLocale(): Locale {
  return i18nLocale.current;
}

/// 指定ロケールの辞書がロード済みかを返す（テスト・診断用）
export function isLocaleLoaded(locale: Locale): boolean {
  return loadedMessages[locale] !== undefined;
}

type Params = Record<string, string | number>;

/// 指定ロケールでメッセージキーを解決する純粋関数（t() の解決実体）。
/// locale に無いキーはロード済み ja へフォールバックし、それでも無ければキー名を返す。
/// 網羅・フォールバックの検証（LN-NN 系テスト）から直接使える
export function resolveMessage(locale: Locale, key: MessageKey): string {
  return loadedMessages[locale]?.[key] ?? loadedMessages.ja?.[key] ?? key;
}

/// メッセージキーから表示文字列を得る。`{name}` 形式のプレースホルダーを params で埋める。
/// 現行ロケールに無いキーはロード済み ja へフォールバックし、それでも無ければキー名を返す。
/// i18nLocale.current / version は $state のため、テンプレート内の呼び出しは
/// ロケール変更や辞書ロード完了で即時に再評価される
export function t(key: MessageKey, params?: Params): string {
  void i18nLocale.version;
  const template = resolveMessage(i18nLocale.current, key);
  if (!params) return template;
  return template.replace(/\{(\w+)\}/g, (_, name: string) =>
    String(params[name] ?? `{${name}}`),
  );
}

/// 登録されている全メッセージキー（ロード済み ja が正）。
/// リソース網羅の検証（LN-NN 系テスト）に使う
export function messageKeys(): MessageKey[] {
  return Object.keys(loadedMessages.ja ?? {}) as MessageKey[];
}

/// 指定ロケールで未登録（ja へフォールバックする）キーの一覧。
/// リソース網羅の検証（LN-NN 系テスト）に使う
export function fallbackKeys(locale: Locale): MessageKey[] {
  return messageKeys().filter((k) => loadedMessages[locale]?.[k] === undefined);
}

/// テスト専用: ローダ・エラー通知を差し替え、キャッシュ済み辞書と世代カウンタを初期化する。
export function resetI18nForTest(options?: {
  loader?: LocaleLoader;
  onError?: LocaleErrorNotifier;
  initialLocale?: Locale;
}): void {
  delete loadedMessages.ja;
  delete loadedMessages.en;
  localeReqSeq = 0;
  localeLoader = options?.loader ?? defaultLocaleLoader;
  errorNotifier = options?.onError ?? defaultErrorNotifier;
  i18nLocale.current = options?.initialLocale ?? "ja";
  i18nLocale.version += 1;
}

// トーンマッピング選択肢 ID → mpv の --tone-mapping 値。
// ドット入り値（bt.2390 / bt.2446a）を持つエントリだけを置く。
// check_consistency の i18n 参照検査はこのファイルを対象外とするため、
// ドット入りリテラルはここに置き、選択肢側はドット無し ID を使う
// （src/lib/settings-consts.ts の TONE_MAPPINGS を参照）
export const TONE_MAPPING_MPV: Record<string, string> = {
  bt2390: "bt.2390",
  bt2446a: "bt.2446a",
};
