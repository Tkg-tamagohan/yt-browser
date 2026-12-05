// Tauri には SSR を担う Node.js サーバーがないため、
// adapter-static のフォールバックで SPA モードにする
// 参照: https://svelte.dev/docs/kit/single-page-apps
// 参照: https://v2.tauri.app/start/frontend/sveltekit/
import { preloadInitialLocale } from "$lib/i18n";

export const ssr = false;

// ルートマウント前に直近選択言語の 1 チャンクだけを先読みし、
// 英語ユーザーの日本語一時フラッシュを防ぐ（Issue #240）
export async function load(): Promise<void> {
  await preloadInitialLocale();
}
