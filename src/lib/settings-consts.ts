// 設定画面（src/routes/settings/+page.svelte）の定数群。
// check_consistency の DOMAIN_CONSTANTS がこのファイルの
// SPONSOR_CATEGORIES / FILTER_TARGETS / FILTER_KINDS を参照する。
import { t, type MessageKey } from "$lib/i18n";

export const CUSTOM = "custom";

// SponsorBlock のカテゴリ一覧（src-tauri/src/sponsor/mod.rs の設定キーに対応）
export const SPONSOR_CATEGORIES = [
  "sponsor",
  "selfpromo",
  "interaction",
  "intro",
  "outro",
  "preview",
  "poi_highlight",
  "music_offtopic",
  "filler",
] as const;
export type SponsorCategory = (typeof SPONSOR_CATEGORIES)[number];

// HDR 関連（仕様決定 Y）。auto は「mpv 既定に任せる」＝未設定。
// 次回の再生開始から有効（起動時引数なので稼働中インスタンスには即時適用しない）
// bt.2390 / bt.2446a のようなドット入り mpv 値は check_consistency の
// i18n 参照検査（ドット区切りリテラルを i18n キーとして拾う）に引っかかる
// ため、選択肢 ID はドット無しにし、mpv 値への対応は i18n.ts 側の
// TONE_MAPPING_MPV（同検査の対象外ファイル）に置く
export const TONE_MAPPINGS = [
  "auto",
  "clip",
  "hable",
  "mobius",
  "reinhard",
  "gamma",
  "linear",
  "spline",
  "bt2390",
  "bt2446a",
];

// mpv --hwdec の選択肢（仕様決定 BE、設定キー mpv.hwdec）。
// 既定の auto-safe は mpv 側既定と同じ。no は HW デコードを無効化し、
// d3d11va がドライバ内で応答停止する環境（BG-5）への回避策になる。
// バックエンド側の受理集合は src-tauri/src/mpv/mod.rs の is_valid_hwdec
export const HWDEC_MODES = [
  "auto-safe",
  "auto",
  "auto-copy",
  "d3d11va",
  "d3d11va-copy",
  "dxva2",
  "dxva2-copy",
  "nvdec",
  "nvdec-copy",
  "vulkan",
  "no",
] as const;

// mpv --demuxer-max-bytes / --demuxer-max-back-bytes の選択肢（Issue #241・仕様決定 C）。
// "mpv" は引数省略（mpv 既定値へ任せる）。
// バックエンド側の受理集合は src-tauri/src/mpv/mod.rs の
// is_valid_demuxer_max_bytes / is_valid_demuxer_max_back_bytes と一致させる。
export const DEMUXER_MAX_BYTES_OPTIONS = [
  "16MiB",
  "32MiB",
  "48MiB",
  "64MiB",
  "128MiB",
  "256MiB",
  "mpv",
] as const;

export const DEMUXER_MAX_BACK_BYTES_OPTIONS = [
  "8MiB",
  "16MiB",
  "32MiB",
  "64MiB",
  "128MiB",
  "mpv",
] as const;

// NG フィルタ（FR-9・FR-69）。対象・種別は DDL の CHECK と同じ値集合。
// highlight はチャット発言を除去せず強調表示する種別（仕様決定 CT）
export const FILTER_TARGETS = [
  "video_title",
  "video_desc",
  "channel_title",
  "channel_id",
  "chat_text",
  "chat_author",
] as const;
export const FILTER_KINDS = ["literal", "regex", "highlight"] as const;

/// フィルタ対象・種別の表示ラベル。未定義の値は生値をそのまま返す
/// （メッセージキー欠落時のフォールバック）
export function filterTargetLabel(target: string): string {
  const key = `filter.target.${target}` as MessageKey;
  const s = t(key);
  return s === key ? target : s;
}

export function filterKindLabel(kind: string): string {
  const key = `filter.kind.${kind}` as MessageKey;
  const s = t(key);
  return s === key ? kind : s;
}

/// SponsorBlock カテゴリの表示ラベル。未定義カテゴリは API の生値をそのまま返す
export function sponsorCategoryLabel(category: string): string {
  const key = `sponsor.cat.${category}` as MessageKey;
  const s = t(key);
  return s === key ? category : s;
}
