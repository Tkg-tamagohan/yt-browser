<script lang="ts">
  import { page } from "$app/state";
  import "../app.css";
  import { t } from "$lib/i18n";
  import {
    appNotices,
    dismissNotice,
    runNoticeAction,
  } from "$lib/notices.svelte";
  import { initDeepLinks } from "$lib/deeplink.svelte";
  import { preventFileDrop } from "$lib/file-drop-logic";
  import { initBookmarks } from "$lib/bookmark.svelte";
  import { initLiveWaits } from "$lib/livewait.svelte";
  import PlayerCards from "$lib/PlayerCards.svelte";
  import QueuePanel from "$lib/QueuePanel.svelte";
  import SetupWizard from "$lib/SetupWizard.svelte";
  import VideoContextMenu from "$lib/VideoContextMenu.svelte";
  import { initShortcuts } from "$lib/shortcuts.svelte";
  import { initAppResync } from "$lib/resync.svelte";
  import { queuePanel, tempQueue } from "$lib/queue.svelte";
  import {
    appUpdate,
    applyUpdate,
    checkForUpdateAtStartup,
    dismissUpdate,
  } from "$lib/updater.svelte";
  import { initUiPrefs } from "$lib/ui-prefs";
  import { markDomContentLoaded } from "$lib/perf";
  import playerIcon from "$lib/icons/player.svg?raw";
  import playerFilledIcon from "$lib/icons/player-filled.svg?raw";
  import feedIcon from "$lib/icons/feed.svg?raw";
  import feedFilledIcon from "$lib/icons/feed-filled.svg?raw";
  import searchIcon from "$lib/icons/search.svg?raw";
  import searchFilledIcon from "$lib/icons/search-filled.svg?raw";
  import libraryIcon from "$lib/icons/library.svg?raw";
  import libraryFilledIcon from "$lib/icons/library-filled.svg?raw";
  import settingsIcon from "$lib/icons/settings.svg?raw";
  import settingsFilledIcon from "$lib/icons/settings-filled.svg?raw";
  import queueIcon from "$lib/icons/queue.svg?raw";
  import queueFilledIcon from "$lib/icons/queue-filled.svg?raw";

  let { children } = $props();

  // /chat はチャットポップアップ窓（FR-27）専用の画面で、ナビ・
  // プレイヤーカード・deep link・更新確認を持たない
  const isChatPopup = $derived(page.url.pathname === "/chat");

  // ファイルを窓へドロップしたときのページ遷移を抑止する（仕様決定 BG）。
  // アプリ内のドラッグ並べ替えは妨げない
  $effect(() => preventFileDrop());

  // 表示設定（ui.theme / ui.density、FR-76・FR-77）を <html> の
  // data 属性へ反映する。チャットポップアップ窓でも適用するため
  // isChatPopup のガードは掛けない
  $effect(() => initUiPrefs());

  // 起動計測フック（M3、Issue #236）および起動時の自動更新確認（FR-15、仕様決定 AB）。
  // YB_PERF_LOG=1 計測時は自動更新チェックによる外部通信の混入を抑止し、
  // 通常起動時は perf_mark 応答直後に checkForUpdateAtStartup() を実行する
  $effect(() => {
    if (isChatPopup) return;
    markDomContentLoaded((perfEnabled) => {
      if (!perfEnabled) {
        checkForUpdateAtStartup();
      }
    });
  });

  // 追従ヘッダーの実測高さを CSS 変数へ反映し、QueuePanel や設定画面の
  // 追従右ペインがフォント変更時にもヘッダー裏へ潜り込まないようにする（FR-89）
  let navHeight = $state(48);
  $effect(() => {
    if (isChatPopup) return;
    if (navHeight > 0) {
      document.documentElement.style.setProperty(
        "--app-nav-height",
        `${navHeight}px`,
      );
    }
  });

  // deep link（yt-browser://open?url=...）の受信を開始する
  // （FR-17、仕様決定 AC）。リスナー登録と保留分ドレインを行い、
  // アンマウント時に解除する
  $effect(() => {
    if (isChatPopup) return;
    return initDeepLinks();
  });

  // ライブ待機（FR-44、仕様決定 BT）。一覧の初期取得と
  // livewait://changed・livewait://status の購読を始める。
  // チャットポップアップ窓では購読しない（待機の登録・解除は
  // コマンド経由のため本体窓だけで足りる）
  $effect(() => {
    if (isChatPopup) return;
    void initLiveWaits();
  });

  // 動画内ブックマーク（FR-49、仕様決定 BZ）。一覧の初期取得だけを行う
  // （専用イベントは持たず、変更はコマンド呼び出し側が取り直す）
  $effect(() => {
    if (isChatPopup) return;
    void initBookmarks();
  });

  // キーボードショートカット（FR-79、仕様決定 DD）。ui.shortcuts が
  // 有効なときだけ一覧行の j/k・Enter・a・q を拾う。有効化設定の
  // 読み込み・変更追従とキーハンドラの張り外しは initShortcuts に集約
  $effect(() => {
    if (isChatPopup) return;
    return initShortcuts();
  });

  // WebView2 サスペンド復帰時の差分再同期（Phase 3C / Issue #243・決定 D）。
  // Rust 側が dirty flag（feed / live / player）を集約して送る app://resync を受ける
  $effect(() => {
    if (isChatPopup) return;
    return initAppResync();
  });
</script>

{#if isChatPopup}
  {@render children()}
{:else}
<nav class="app-nav" bind:clientHeight={navHeight}>
  <a href="/" class:active={page.url.pathname === "/"}><span class="nav-icon" aria-hidden="true">{@html page.url.pathname === "/" ? playerFilledIcon : playerIcon}</span>{t("nav.player")}</a>
  <a href="/feed" class:active={page.url.pathname === "/feed"}><span class="nav-icon" aria-hidden="true">{@html page.url.pathname === "/feed" ? feedFilledIcon : feedIcon}</span>{t("nav.feed")}</a>
  <a href="/search" class:active={page.url.pathname === "/search"}><span class="nav-icon" aria-hidden="true">{@html page.url.pathname === "/search" ? searchFilledIcon : searchIcon}</span>{t("nav.search")}</a>
  <a href="/library" class:active={page.url.pathname === "/library"}><span class="nav-icon" aria-hidden="true">{@html page.url.pathname === "/library" ? libraryFilledIcon : libraryIcon}</span>{t("nav.library")}</a>
  <a href="/settings" class:active={page.url.pathname === "/settings"}><span class="nav-icon" aria-hidden="true">{@html page.url.pathname === "/settings" ? settingsFilledIcon : settingsIcon}</span>{t("nav.settings")}</a>
  <!-- キュー入口（FR-20・FR-26、仕様決定 AM・AS）。
       件数は一時キューのもの。パネル側で全キューを切り替えて見られる -->
  <button
    class="nav-queue"
    class:active={queuePanel.open}
    onclick={() => (queuePanel.open = !queuePanel.open)}
  >
    <span class="nav-icon" aria-hidden="true">{@html queuePanel.open ? queueFilledIcon : queueIcon}</span>{t("nav.queue")}{#if tempQueue().items.length > 0}（{tempQueue().items.length}）{/if}
  </button>
</nav>
<!-- キューパネルは常時マウントし hidden で切り替える（PlayerCards と同じ方針） -->
<div class:hidden={!queuePanel.open}>
  <QueuePanel />
</div>
{@render children()}
<!-- プレイヤーカードは常時マウント（webkit2gtk のヒットずれ対策。
     中身の表示は PlayerCards 側でパス判定して hidden にする） -->
<PlayerCards />
<!-- 初回起動の依存検出画面（FR-75、仕様決定 CZ）。表示済みフラグが
     無い起動時だけ SetupWizard 側でオーバーレイを出す -->
<SetupWizard />
<!-- 動画行のコンテキストメニュー（FR-78、仕様決定 DC）。
     右クリックされた行のアクション状態を共有状態から読んで出す -->
<VideoContextMenu />

<div class="toasts" aria-live="polite">
  {#each appNotices as n (n.id)}
    <div class="notice">
      <div class="notice-body">
        <span class="notice-msg">{n.msg}</span>
        {#if n.action}
          <button class="notice-action" onclick={() => runNoticeAction(n)}>
            {n.action.label}
          </button>
        {/if}
      </div>
      {#if n.dismissible}
        <button
          class="notice-close"
          type="button"
          aria-label={t("notice.close")}
          onclick={() => dismissNotice(n.id)}
        >
          ×
        </button>
      {/if}
    </div>
  {/each}
</div>

<!-- 更新確認ダイアログ（仕様決定 AB: 検知時は確認→承認で DL/適用/再起動）。
     リマウントを避けるため常時マウントし hidden で切り替える
     （webkit2gtk のヒットずれ対策、FR-80・仕様決定 DE） -->
<div
  class="modal-overlay update-overlay"
  class:hidden={!(appUpdate.pending && !appUpdate.dismissed)}
>
  <div
    class="modal-dialog update-dialog"
    role="dialog"
    aria-label={t("update.title")}
  >
    <h2>{t("update.title")}</h2>
    <p>
      {t("update.body", { version: appUpdate.pending?.version ?? "" })}
    </p>
    <div class="modal-actions">
      <p class="subtle" class:hidden={!appUpdate.installing}>
        {t("update.installing")}
      </p>
      <button
        class:hidden={appUpdate.installing}
        onclick={() => void dismissUpdate()}
      >
        {t("update.later")}
      </button>
      <button
        class="primary"
        class:hidden={appUpdate.installing}
        onclick={() => void applyUpdate()}
      >
        {t("update.apply")}
      </button>
    </div>
  </div>
</div>
{/if}

<style>
  .nav-queue {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    margin-left: auto;
    padding: 0;
    border: none;
    background: none;
    color: var(--fg-muted);
    font: inherit;
    cursor: pointer;
  }

  .nav-queue:hover:not(.active) {
    color: var(--fg);
  }

  .nav-queue.active,
  .nav-queue.active:hover {
    color: var(--nav-active-fg);
    font-weight: 600;
  }

  .toasts {
    position: fixed;
    right: 16px;
    bottom: 16px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    max-width: 360px;
    z-index: 50;
  }
  .toasts .notice {
    margin-top: 0;
    display: flex;
    align-items: flex-start;
    gap: 8px;
  }
  .toasts .notice-body {
    flex: 1;
    min-width: 0;
  }
  .toasts .notice-msg {
    white-space: pre-line;
    word-break: break-word;
  }
  .toasts .notice-action {
    margin-left: 8px;
    padding: 1px 8px;
    font-size: 0.85rem;
  }
  .toasts .notice-close {
    flex: none;
    padding: 0 4px;
    border: none;
    background: none;
    color: var(--fg-muted);
    font-size: 1rem;
    line-height: 1;
    cursor: pointer;
  }
  .toasts .notice-close:hover {
    color: var(--fg);
  }
  .update-overlay {
    z-index: 60;
  }
  .update-dialog {
    max-width: 420px;
  }
</style>
