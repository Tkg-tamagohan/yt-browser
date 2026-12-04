<script lang="ts">
  // 動画行の共有骨格（監査「動画行スケルトンの共有化」）。
  // フィード・検索・ライブラリ（履歴/お気に入り/プレイリスト項目）・関連動画の
  // 6 行型を 1 コンポーネントに集約する。
  //
  // 統一方針（計画書 video-row.md の採択オプション）:
  //   VR-1a: タイトルは全行で再生を呼ぶ button（onplay を渡すとボタン化）。
  //   VR-2a: actionsPlacement で below（メタ内下段）/ side（行右端・縦中央）の
  //         2 系統を維持。
  //   VR-3a: 幅は thumbSize の 3 系統（既定 96/120/160px）を維持し、
  //         16:9 cover・角丸・下地色は統一。幅は CSS 変数（--thumb-*）で
  //         持ち、ui.density=compact で縮まる（FR-77、仕様決定 DB）。
  //         サムネイル欠落時は mqdefault で補完し、loading="lazy" を全行に付ける。
  //   VR-4a: 罫線は border-bottom var(--border-row) に統一。関連パネルは dense variant
  //         （小フォント・狭余白・罫線なし）。
  import type { Snippet } from "svelte";
  import { videoContextMenu } from "$lib/video-actions.svelte";

  type Props = {
    /// 動画 ID。サムネイル欠落時の mqdefault 補完に使う。
    videoId: string;
    /// 行タイトル（onplay 指定時は再生ボタンとして描画）。
    title: string;
    /// サムネイル URL。null/省略時は i.ytimg.com/vi/<id>/mqdefault.jpg で補完。
    thumbnailUrl?: string | null;
    /// サムネイル幅: sm=96px, md=120px, lg=160px。
    thumbSize?: "sm" | "md" | "lg";
    /// 既読などの減光表示（フィードの既読行）。行アクションは減光しない（仕様決定 BH）。
    dimmed?: boolean;
    /// 関連パネルの小さめ表示（小フォント・狭余白・罫線なし）。
    dense?: boolean;
    /// アクション群の位置: below=メタ内下段 / side=行右端（縦中央揃え）。
    actionsPlacement?: "below" | "side";
    /// 指定時タイトルを再生ボタンとして描画する。
    /// キーボードショートカット（FR-79）の Enter 再生もこのボタン
    /// （data-act="play"）を押す扱いにする
    onplay?: () => void;
    /// 行の右クリック。VideoActions のコンテキストメニュー（FR-78、
    /// 仕様決定 DC）を開くときに呼び出し側から渡す
    oncontextmenu?: (e: MouseEvent) => void;
    /// 行頭の追加要素（プレイリストの順位番号など）。
    leading?: Snippet;
    /// サブ行（チャンネル名や日時など）。中身は各ページの現行マークアップを受ける。
    sub: Snippet;
    /// アクション群。再生・ブロック・VideoActions など各ページの現行ボタンを受ける。
    actions: Snippet;
    /// 行内またはこの行を対象とするポップアップメニューが開いているか（#238）。
    /// 省略時は共有の `videoContextMenu` から自動判定する。
    menuOpen?: boolean;
    /// ドラッグアンドドロップによる並べ替え（仕様決定 T、プレイリスト項目で使用）。
    /// 行自体をドラッグ可能にし、ハンドラは呼び出し側が全て管理する
    draggable?: boolean;
    /// ドロップ先としての強調表示（呼び出し側が dragover 中に立てる）
    dropTarget?: boolean;
    ondragstart?: (e: DragEvent) => void;
    ondragover?: (e: DragEvent) => void;
    ondragleave?: (e: DragEvent) => void;
    ondrop?: (e: DragEvent) => void;
    ondragend?: (e: DragEvent) => void;
  };
  let {
    videoId,
    title,
    thumbnailUrl = null,
    thumbSize = "md",
    dimmed = false,
    dense = false,
    actionsPlacement = "below",
    onplay,
    oncontextmenu,
    leading,
    sub,
    actions,
    menuOpen = false,
    draggable = false,
    dropTarget = false,
    ondragstart,
    ondragover,
    ondragleave,
    ondrop,
    ondragend,
  }: Props = $props();

  // この行を対象にポップアップメニュー（＋ボタン・右クリック）が開いている間は
  // content-visibility / contain を解除してクリッピングや重なり順の崩れを防ぐ（#238）
  let isMenuOpen = $derived(
    menuOpen || videoContextMenu.current?.video.videoId === videoId,
  );

  // サムネイル取得に失敗した場合に試すフォールバック URL。
  // RSS が保存する hqdefault.jpg は無い動画があると i.ytimg が 404 を返し
  // 「割れたアイコン」になるため、mqdefault（必ず代替画像が返る）へ再試行する。
  let FALLBACK = $derived(`https://i.ytimg.com/vi/${videoId}/mqdefault.jpg`);
  let thumbSrc = $state("");
  let thumbFailed = $state(false);
  $effect(() => {
    thumbSrc = thumbnailUrl ?? FALLBACK;
    thumbFailed = false;
  });

  function onThumbError() {
    if (thumbSrc !== FALLBACK) {
      thumbSrc = FALLBACK;
    } else {
      // mqdefault も取れない場合はアイコンを出さず下地色だけ表示する
      thumbFailed = true;
    }
  }
</script>

<li
  class="vr"
  class:side={actionsPlacement === "side"}
  class:dense
  class:dimmed
  class:drop-target={dropTarget}
  class:menu-open={isMenuOpen}
  data-video-id={videoId}
  {draggable}
  {oncontextmenu}
  {ondragstart}
  {ondragover}
  {ondragleave}
  {ondrop}
  {ondragend}
>
  {@render leading?.()}
  {#if thumbFailed}
    <div class="thumb {thumbSize}" aria-hidden="true"></div>
  {:else}
    <img
      class="thumb {thumbSize}"
      src={thumbSrc}
      alt=""
      loading="lazy"
      decoding="async"
      onerror={onThumbError}
    />
  {/if}
  <div class="meta">
    {#if onplay}
      <button class="title" data-act="play" title={title} onclick={onplay}>{title}</button>
    {:else}
      <div class="title" title={title}>{title}</div>
    {/if}
    <div class="sub">{@render sub()}</div>
    {#if actionsPlacement === "below"}
      <div class="actions">{@render actions()}</div>
    {/if}
  </div>
  {#if actionsPlacement === "side"}
    {@render actions()}
  {/if}
</li>

<style>
  .vr {
    display: flex;
    gap: var(--row-gap);
    align-items: flex-start;
    padding: var(--row-pad-y) 0;
    border-bottom: 1px solid var(--border-row);
    content-visibility: auto;
    contain-intrinsic-size: auto 92px;
    contain: layout style;
  }

  /* ポップアップメニュー展開中の行は描画スキップ・封じ込めを解除し、
     行内ポップアップのクリッピングやスタッキングコンテキスト干渉を防ぐ（#238） */
  .vr.menu-open {
    content-visibility: visible;
    contain: none;
  }

  .vr.side {
    align-items: center;
  }

  /* 既読行の淡色化はサムネイル・タイトル・補足行だけに掛ける（仕様決定 BH）。
     行全体へ opacity を掛けると行内のポップアップメニューが半透明になり、
     重なり順の階層ができて後続行の下に隠れる */
  .vr.dimmed .thumb,
  .vr.dimmed .title,
  .vr.dimmed .sub {
    opacity: 0.55;
  }

  .vr.dense {
    gap: 10px;
    padding: 6px 0;
    border-bottom: none;
    contain-intrinsic-size: auto 64px;
  }

  .vr.drop-target {
    border-top: 2px solid var(--accent);
  }

  .vr[draggable="true"] {
    cursor: grab;
  }

  .thumb {
    aspect-ratio: 16 / 9;
    object-fit: cover;
    border-radius: 6px;
    background: var(--bg-inset);
    flex-shrink: 0;
  }

  .thumb.sm {
    width: var(--thumb-sm);
  }

  .thumb.md {
    width: var(--thumb-md);
  }

  .thumb.lg {
    width: var(--thumb-lg);
  }

  .meta {
    flex: 1;
    min-width: 0;
  }

  .title {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 3;
    line-clamp: 3;
    overflow: hidden;
    font-weight: 600;
    overflow-wrap: anywhere;
  }

  button.title {
    display: -webkit-box;
    width: 100%;
    padding: 0;
    border: none;
    background: none;
    color: var(--fg);
    font-family: inherit;
    font-size: inherit;
    text-align: left;
    cursor: pointer;
  }

  button.title:hover {
    text-decoration: underline;
  }

  .dense .title {
    font-size: 0.9rem;
    font-weight: 400;
  }

  .sub {
    color: var(--fg-muted);
    font-size: 0.85rem;
    margin: var(--row-sub-margin);
  }

  .side .sub {
    margin: 0;
  }

  .dense .sub {
    font-size: 0.8rem;
    margin: 2px 0 6px;
  }

  .actions {
    display: flex;
    gap: 10px;
    align-items: center;
    flex-wrap: wrap;
  }

  .dense .actions {
    gap: 8px;
    font-size: 0.85rem;
  }
</style>
