<script lang="ts">
  // プレイヤーカード群の描画。
  // webkit2gtk の GPU なし環境では、カードをリマウントすると入力ヒット領域が
  // 描画位置からずれる（実機計測で確認。DOM リレイアウト系のハックでは再同期しない）
  // ため、このコンポーネントは +layout で常時マウントし、表示だけパスで切り替える。
  // カード内のチャット・概要欄・関連動画パネルと PiP 整列バーも同じ方針で
  // 常時マウントし、開閉はラッパの hidden 切替にする（FR-80、仕様決定 DE）。
  // チャットと関連動画のパネルは ChatPanel / RelatedPanel に切り出し、
  // チャットの状態とイベント購読は chat.svelte.ts の共有ストアが持つ。
  import { goto } from "$app/navigation";
  import { page } from "$app/state";
  import { onDestroy, onMount, untrack } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { writeText } from "@tauri-apps/plugin-clipboard-manager";
  import { revealItemInDir } from "@tauri-apps/plugin-opener";
  import { t, type MessageKey } from "$lib/i18n";
  import { fmtDuration } from "$lib/format";
  import { focusDisabledKey } from "$lib/focus-logic";
  import { linkCopyText } from "$lib/copy-link-logic";
  import { resolvePlaybackErrorNotice } from "$lib/playback-error-logic";
  import { subTrackLabel } from "$lib/subtitle-logic";
  import { QUALITY_PRESETS } from "$lib/quality";
  import { sponsorCategoryLabel } from "$lib/settings-consts";
  import {
    pipTileGeometry,
    pipTileGrid,
    pipTileMonitor,
  } from "$lib/pip-tile-logic";
  import type { MonitorInfo } from "$lib/monitors";
  import { notify } from "$lib/notices.svelte";
  import ChatPanel from "$lib/ChatPanel.svelte";
  import DescPanel from "$lib/DescPanel.svelte";
  import RelatedPanel from "$lib/RelatedPanel.svelte";
  import SeekBar from "$lib/SeekBar.svelte";
  import {
    chatPanels,
    cleanupChatPanel,
    initChatEvents,
    toggleChat,
  } from "$lib/chat.svelte";
  import { abLoopState, cycleAbLoop } from "$lib/ab.svelte";
  import type { AbState } from "$lib/ab-logic";
  import { bookmarkAdd } from "$lib/bookmark.svelte";
  import {
    asErrorMessage,
    dropAbLoop,
    formatOverrides,
    initPlayerEvents,
    playbackHooks,
    playerStates,
    type AudioDevice,
    type PlayerAction,
    type PlayerEnded,
    type PlayerRestarted,
    sponsorSegments,
    sponsorShowSegments,
    type PlayerState,
    type SponsorSegment,
    type SponsorSkipped,
  } from "$lib/players.svelte";
  import {
    clearLoop,
    cycleLoop,
    discardQueue,
    initQueue,
    loopMode,
    queueKeyOfInstance,
    queuePanel,
    type LoopMode,
  } from "$lib/queue.svelte";

  // 再生中インスタンスの状態は共有ストア（ページ遷移で消えないようコンポーネント外に置く）
  const players = $derived(playerStates.list);
  // シークバーはドラッグ中に state 更新で暴れないよう、操作中の値を別で持つ
  // （時刻表示だけがこの値を参照する。バー自体のプレビューは SeekBar 内で持つ）
  let seekPreview = $state<Map<number, number>>(new Map());

  // このインスタンスの動画に対する SponsorBlock 区間（FR-36、仕様決定 BI）。
  // 継続遷移直後など、別動画の区間が残っている場合は表示しない
  function segmentsFor(p: PlayerState): SponsorSegment[] {
    const entry = sponsorSegments.list.get(p.instanceId);
    return entry && entry.videoId === p.videoId ? entry.segments : [];
  }
  // 関連動画パネルの開閉（インスタンス ID ごと）。パネルの内容は
  // RelatedPanel が開くたびのマウントで取り直す
  let relatedOpen = $state<Set<number>>(new Set());
  // 概要欄パネルの開閉（FR-33、仕様決定 BB）。内容は DescPanel が
  // 開くたび・動画切替で取り直す
  let descOpen = $state<Set<number>>(new Set());

  // 再生中チャンネルの購読導線（FR-12）。解決結果は videoId ごとに 1 回だけ取る。
  // null は「解決不能」（yt-dlp 失敗・メタ無し）で、ボタンは無効表示のままにする
  type PlayingChannel = {
    input: string | null;
    title: string | null;
    subscribed: boolean;
  };
  let channelInfos = $state<Map<string, PlayingChannel | null>>(new Map());
  let subscribing = $state<Set<string>>(new Set());
  // fetch 要求済み videoId（channelInfos とは別管理: 同じキーの二重起動を防ぐ）。
  // プレイ中は失敗しても再要求しないが、カードが閉じられて同じ動画が
  // 再度再生されたときはエントリを外れているので再解決できる
  const channelReq = new Set<string>();

  $effect(() => {
    const active = new Set([...players.values()].map((p) => p.videoId));
    for (const id of channelReq) {
      if (!active.has(id)) channelReq.delete(id);
    }
    for (const p of players.values()) {
      if (p.videoId && !channelReq.has(p.videoId)) {
        channelReq.add(p.videoId);
        void fetchChannel(p.videoId);
      }
    }
  });

  // 「/」へ戻ったとき購読状態を取り直す（feed 画面等での購読・解除を
  // カード側にも反映させる。players の定期更新に乗らないよう
  // pathname だけを追う別エフェクトに分ける。対象は再生中のカードだけで、
  // 閉じたカードのキャッシュは再解決しない）
  $effect(() => {
    if (page.url.pathname === "/") {
      const active = new Set(
        [...untrack(() => players).values()].map((p) => p.videoId),
      );
      for (const id of active) {
        if (untrack(() => channelInfos).has(id)) void refreshChannel(id);
      }
    }
  });

  async function fetchChannel(videoId: string): Promise<void> {
    let info: PlayingChannel | null = null;
    try {
      info = await invoke<PlayingChannel>("playing_channel", { videoId });
    } catch {
      // 解決失敗は無効ボタンとして表す（トーストは出さない）
    }
    const next = new Map(channelInfos);
    next.set(videoId, info);
    channelInfos = next;
  }

  // 購読状態だけの取り直し。input は既に解決済みの値を優先して残す
  // （再取得で yt-dlp が失敗しても購読ボタンを後退させない）
  async function refreshChannel(videoId: string): Promise<void> {
    try {
      const fresh = await invoke<PlayingChannel>("playing_channel", {
        videoId,
      });
      const prev = channelInfos.get(videoId);
      const next = new Map(channelInfos);
      next.set(videoId, {
        input: fresh.input ?? prev?.input ?? null,
        title: fresh.title ?? prev?.title ?? null,
        subscribed: fresh.subscribed,
      });
      channelInfos = next;
    } catch {
      // 取り直し失敗は既存表示のまま（feed 側の操作には影響しない）
    }
  }

  async function subscribePlaying(videoId: string): Promise<void> {
    const info = channelInfos.get(videoId);
    if (!info?.input || subscribing.has(videoId)) return;
    subscribing = new Set(subscribing).add(videoId);
    try {
      const ch = await invoke<{ channel_id?: string; channelId?: string; title: string }>(
        "subscribe_channel",
        { input: info.input, categoryId: null },
      );
      notify(t("feed.subscribed", { title: ch.title }));
      // 同じ UC を入力に持つ他の再生中カードも購読済みへ
      // （@handle 形で解決中のカードは subscribe_channel 側の解決結果と
      // 突き合わせできないため対象外）
      const uc = ch.channelId ?? ch.channel_id;
      const next = new Map(channelInfos);
      for (const [vid, e] of next) {
        if (e && (vid === videoId || (uc != null && e.input === uc))) {
          next.set(vid, { ...e, subscribed: true });
        }
      }
      channelInfos = next;
    } catch (e) {
      notify(t("feed.subscribeFailed", { message: asErrorMessage(e) }));
    } finally {
      const s = new Set(subscribing);
      s.delete(videoId);
      subscribing = s;
    }
  }

  const SPEED_OPTIONS = [0.5, 0.75, 1, 1.25, 1.5, 2];

  // ループボタンの表示（仕様決定 AA）。ボタンは現在の状態を示し、
  // 押すたび なし → 全体 → 1 項目 の順に回る
  const LOOP_LABEL: Record<LoopMode, MessageKey> = {
    none: "player.loop.none",
    all: "player.loop.all",
    one: "player.loop.one",
  };

  // AB ボタンの表示（FR-37、仕様決定 BM）。ボタンは現在の状態を示し、
  // 押すたび なし → A 点 → ループ中 → 解除 の順に回る
  const AB_LABEL: Record<AbState, MessageKey> = {
    off: "player.ab.off",
    a: "player.ab.a",
    loop: "player.ab.loop",
  };

  // スクリーンショット（FR-38、仕様決定 BN）。保存先はバックエンドが
  // アプリデータ配下 screenshots/ へ決める。成功時はパスの表示と
  // 「フォルダを開く」導線をトーストで出す
  async function takeScreenshot(id: number): Promise<void> {
    try {
      const path = await invoke<string>("player_screenshot", {
        instanceId: id,
      });
      notify(t("player.screenshot.saved", { path }), {
        label: t("player.screenshot.openFolder"),
        run: () => {
          // reveal は失敗しても保存自体は済んでいるため、通知だけ出す
          void revealItemInDir(path).catch((e) =>
            notify(t("player.error", { message: asErrorMessage(e) })),
          );
        },
      });
    } catch (e) {
      notify(t("player.screenshot.failed", { message: asErrorMessage(e) }));
    }
  }

  function runPlaybackHooks(): void {
    for (const f of playbackHooks) f();
  }

  async function control(id: number, action: PlayerAction): Promise<boolean> {
    try {
      await invoke("player_control", { instanceId: id, action });
      return true;
    } catch (e) {
      notify(t("player.error", { message: asErrorMessage(e) }));
      return false;
    }
  }

  // PiP 切り替え中のインスタンス。p.pip は 300ms 間隔の状態イベントでしか
  // 更新されないため、連打されると古い状態から同じ値を二度送ってしまう。
  // 応答後も次の状態イベントが届く猶予を置いてから再有効化する
  let pipBusy = $state<Set<number>>(new Set());

  // mpv 窓の移動・前面化が関わる表示環境の分類（windowing_system、
  // FR-41・FR-42）。整列ボタンと前面化ボタンの有効化判定で共有する。
  // 空文字は未判定（onMount の取得前・取得失敗）で、その間は
  // ボタンを無効側へ倒さない
  let windowing = $state("");

  // PiP 窓の一括整列（FR-41、仕様決定 BQ）。対象ディスプレイは
  // `window.screen` の保存名で解決し、未設定・未接続はプライマリ。
  // 実行時の窓位置変更には mpv 0.38 以降と Win32/X11 の環境が要る
  // （仕様決定 BU）。Wayland は恒久制限のためボタンを無効化する
  let pipTileBusy = $state(false);
  const pipCount = $derived(
    [...players.values()].filter((p) => p.pip).length,
  );

  async function tilePips(): Promise<void> {
    const pips = [...players.values()]
      .filter((p) => p.pip)
      .map((p) => p.instanceId)
      .sort((a, b) => a - b);
    if (pipTileBusy || pips.length === 0) return;
    pipTileBusy = true;
    try {
      const [monitors, saved] = await Promise.all([
        invoke<MonitorInfo[]>("monitor_list"),
        invoke<string | null>("settings_get", { key: "window.screen" }),
      ]);
      const target = pipTileMonitor(monitors, saved);
      if (!target) {
        notify(t("player.pipTile.noMonitor"));
        return;
      }
      const { cols, rows } = pipTileGrid(pips.length);
      let ok = 0;
      let firstErr = "";
      for (let i = 0; i < pips.length; i++) {
        try {
          await invoke("player_control", {
            instanceId: pips[i],
            action: {
              type: "pip_tile",
              geometry: pipTileGeometry(
                i,
                cols,
                rows,
                target.width,
                target.height,
              ),
            },
          });
          ok += 1;
        } catch (e) {
          if (firstErr === "") firstErr = asErrorMessage(e);
        }
      }
      if (firstErr === "") {
        notify(t("player.pipTile.done", { count: ok }));
      } else if (ok > 0) {
        notify(
          t("player.pipTile.partial", {
            ok,
            total: pips.length,
            message: firstErr,
          }),
        );
      } else {
        notify(t("player.pipTile.failed", { message: firstErr }));
      }
    } catch (e) {
      notify(t("player.pipTile.failed", { message: asErrorMessage(e) }));
    } finally {
      pipTileBusy = false;
    }
  }

  // インスタンス別画質の変更中セット。応答までの連続操作を防ぎ、
  // 失敗時は select の表示を現在の適用値へ戻す
  let qualityBusy = $state<Set<number>>(new Set());

  // 音声出力先の列挙結果（FR-32、仕様決定 BA）。mpv が起動時に列挙した
  // 一覧をこのコンポーネントの寿命で 1 回だけ取る。
  // null は未取得（読み込み中）または失敗。失敗・空列は直接入力欄へ縮退する
  let audioDevices = $state<AudioDevice[] | null>(null);
  let audioListFailed = $state(false);
  let audioBusy = $state<Set<number>>(new Set());
  // 音声出力欄の 3 系統（列挙済み select / 直接入力 input / 読込中 …）。
  // hidden 切替のため排他条件をここで解決しておく（FR-80）
  const showAudioSelect = $derived(
    audioDevices !== null && audioDevices.length > 0,
  );
  const showAudioInput = $derived(
    !showAudioSelect && (audioListFailed || audioDevices !== null),
  );

  // 画質・音声出力先・字幕など、送信中に操作を抑止して失敗時は実態値へ
  // 戻す選択コントロールの共通処理
  async function runSelectControl(
    id: number,
    el: HTMLSelectElement | HTMLInputElement,
    getBusy: () => Set<number>,
    setBusy: (next: Set<number>) => void,
    fallbackValue: () => string,
    action: PlayerAction,
    onSuccess?: () => void,
    resetOnBusy = true,
  ): Promise<void> {
    if (getBusy().has(id)) {
      if (resetOnBusy) {
        el.value = fallbackValue();
      }
      return;
    }
    setBusy(new Set(getBusy()).add(id));
    try {
      const ok = await control(id, action);
      if (ok) {
        onSuccess?.();
      } else {
        // control がエラー通知を出す。欄の表示だけ実態へ戻す
        el.value = fallbackValue();
      }
    } finally {
      const s = new Set(getBusy());
      s.delete(id);
      setBusy(s);
    }
  }

  async function setAudioDevice(
    id: number,
    device: string,
    el: HTMLSelectElement | HTMLInputElement,
  ): Promise<void> {
    // 空文字（入力欄を空にした場合）は mpv へ送らず現在値へ戻す
    if (device === "") {
      el.value = playerStates.list.get(id)?.audioDevice ?? "auto";
      return;
    }
    await runSelectControl(
      id,
      el,
      () => audioBusy,
      (next) => {
        audioBusy = next;
      },
      () => playerStates.list.get(id)?.audioDevice ?? "auto",
      { type: "audio_device", device },
    );
  }

  function audioLabel(d: AudioDevice): string {
    return d.description !== "" ? d.description : d.name;
  }

  // 字幕選択の変更中セット（FR-40、仕様決定 BP）。応答までの連続操作を
  // 防ぎ、失敗時は select の表示を現在値へ戻す
  let subBusy = $state<Set<number>>(new Set());

  async function setSubtitle(
    id: number,
    sid: string,
    el: HTMLSelectElement,
  ): Promise<void> {
    await runSelectControl(
      id,
      el,
      () => subBusy,
      (next) => {
        subBusy = next;
      },
      () => playerStates.list.get(id)?.sid ?? "auto",
      { type: "sub_track", sid },
    );
  }

  async function setQuality(
    id: number,
    format: string,
    el: HTMLSelectElement,
  ): Promise<void> {
    await runSelectControl(
      id,
      el,
      () => qualityBusy,
      (next) => {
        qualityBusy = next;
      },
      () => playerStates.list.get(id)?.format ?? "",
      { type: "quality", format },
      () => {
        // 適用成功: このインスタンスの個別指定を記録する（設定画面の全体適用から外す）
        formatOverrides.add(id);
      },
      false,
    );
  }

  const pipTimers = new Set<ReturnType<typeof setTimeout>>();

  async function togglePip(id: number, next: boolean): Promise<void> {
    if (pipBusy.has(id)) return;
    pipBusy = new Set(pipBusy).add(id);
    try {
      await control(id, { type: "pip", enabled: next });
    } finally {
      const tid = setTimeout(() => {
        pipTimers.delete(tid);
        const s = new Set(pipBusy);
        s.delete(id);
        pipBusy = s;
      }, 400);
      pipTimers.add(tid);
    }
  }

  // mpv 窓の前面化（FR-42、仕様決定 BR）。表示環境は上記 windowing で
  // 判定し、Wayland・その他の不明環境ではボタンを無効化する
  const focusKey = $derived(focusDisabledKey(windowing));

  async function focusPlayer(id: number): Promise<void> {
    try {
      await invoke("player_control", {
        instanceId: id,
        action: { type: "focus_window" },
      });
    } catch (e) {
      notify(t("player.focus.failed", { message: asErrorMessage(e) }));
    }
  }

  async function closePlayer(id: number): Promise<void> {
    try {
      const videoId = playerStates.list.get(id)?.videoId;
      await invoke("player_close", { instanceId: id });
      // プレイヤー終了に合わせてチャット取得も止める（同動画の利用者が残る場合は維持）
      if (videoId) cleanupChatPanel(id, videoId);
      // 手動 close では player://ended が来ないため、共有マップをここで外す
      const next = new Map(playerStates.list);
      next.delete(id);
      playerStates.list = next;
      const rel = new Set(relatedOpen);
      rel.delete(id);
      relatedOpen = rel;
      const dsc = new Set(descOpen);
      dsc.delete(id);
      descOpen = dsc;
      formatOverrides.delete(id);
      // 手動 close は player://ended を伴わないため、キューを背負って
      // いたインスタンスならここでキュー側も畳む（FR-26 のインスタンス消失）
      const key = queueKeyOfInstance(id);
      if (key !== undefined) discardQueue(key);
      clearLoop(id);
      dropAbLoop(id);
      // 閉じた時点の位置で履歴が更新されているのでページ側のヒントを取り直させる
      runPlaybackHooks();
    } catch (e) {
      notify(t("player.error", { message: asErrorMessage(e) }));
    }
  }

  function statusLabel(p: PlayerState): string {
    return p.state === "buffering" ? t("player.buffering") : "";
  }

  function chatPanel(id: number) {
    return chatPanels.list.get(id);
  }

  function toggleRelated(id: number): void {
    const next = new Set(relatedOpen);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    relatedOpen = next;
  }

  function toggleDesc(id: number): void {
    const next = new Set(descOpen);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    descOpen = next;
  }

  // タイトル＋視聴ページ URL のコピー（FR-34、仕様決定 BC）。
  // mediaTitle が空または URL 形式の未取得フォールバック値の動画は
  // URL のみを出力し、再生位置 t= は含めない（文面の組み立ては copy-link-logic.ts）
  async function copyLink(p: PlayerState): Promise<void> {
    try {
      await writeText(linkCopyText(p.videoId, p.mediaTitle));
      notify(t("player.linkCopied"));
    } catch (e) {
      notify(t("player.copyLinkFailed", { message: asErrorMessage(e) }));
    }
  }

  let disposed = false;
  let unlistenFns: UnlistenFn[] = [];

  function registerUnlisten(u: UnlistenFn): void {
    if (disposed) {
      u();
    } else {
      unlistenFns.push(u);
    }
  }

  onMount(async () => {
    await initPlayerEvents();
    await initQueue();
    await initChatEvents();
    if (disposed) return;
    // 音声出力デバイス一覧（FR-32）。失敗・空列は直接入力欄へ縮退する
    try {
      const devs = await invoke<AudioDevice[]>("audio_device_list");
      if (!disposed) audioDevices = devs;
    } catch {
      if (!disposed) audioListFailed = true;
    }
    if (disposed) return;
    // mpv 窓の移動・前面化可否（整列・前面化ボタンの有効化判定、
    // FR-41・FR-42）。取得失敗は未判定（空文字）のままにし、
    // 操作時のエラー通知に委ねる
    try {
      const w = await invoke<string>("windowing_system");
      if (!disposed) windowing = w;
    } catch {
      // 判定不能の環境ではボタンを無効側へ倒さない
    }
    if (disposed) return;

    // 状態マップの更新は共有ストア側。ここでは通知とパネルの片付けを購読する
    registerUnlisten(
      await listen<PlayerEnded>("player://ended", (ev) => {
        // ループが継続している間は終了トーストを抑制する（仕様決定 AA。
        // 継続再生による自動遷移ではセッションが終わらないため通知しない。
        // ループなしのキュー進行・末端の終了では従来どおり通知する）
        const looping =
          ev.payload.continued && loopMode(ev.payload.instanceId) !== "none";
        // reason=error はロード失敗（yt-dlp 解決エラーやフォーマット不一致）として
        // 終わった終端なので、ループ抑制より優先して原因別の案内と導線を出す
        // （FR-95、仕様決定 EA。継続先も失敗し続ける場合に原因が不可視になるのを防ぐ）
        if (ev.payload.reason === "error") {
          const resolved = resolvePlaybackErrorNotice(ev.payload, t);
          const action =
            resolved.actionKind && resolved.actionLabelKey
              ? {
                  label: t(resolved.actionLabelKey),
                  run:
                    resolved.actionKind === "open_deps"
                      ? () => void goto("/settings?section=deps")
                      : () =>
                          void invoke("diag_open_log_dir").catch((e) =>
                            notify(
                              t("player.error", { message: asErrorMessage(e) }),
                            ),
                          ),
                }
              : undefined;
          notify(resolved.msg, action, {
            durationMs: 12000,
            dismissible: true,
          });
        } else if (!looping) {
          notify(t("player.ended", { reason: ev.payload.reason }));
        }
        // 再生終了したインスタンスのチャットパネルも片付け、ポーラーを解放する。
        // close_on_eof=off で残された eof 終端のインスタンスは動画も残るため
        // パネル類は畳まない（FR-43、仕様決定 BS）
        if (ev.payload.closed !== false) {
          cleanupChatPanel(ev.payload.instanceId, ev.payload.videoId);
          // 関連・概要欄パネルの開閉エントリも除去する（手動 close と同じ片付け。
          // ended ではカード自体はマップから消えるが、ここに残ると残存になる）
          const rel = new Set(relatedOpen);
          rel.delete(ev.payload.instanceId);
          relatedOpen = rel;
          // 概要欄は連続再生・ループ遷移で開いたまま取り直す仕様（FR-33、
          // 仕様決定 BB）なので、カードが消える非継続の終了時だけ除去する
          if (!ev.payload.continued) {
            const dsc = new Set(descOpen);
            dsc.delete(ev.payload.instanceId);
            descOpen = dsc;
          }
        }
        // 終了時の位置（または完了リセット）が履歴へ保存済みなのでヒントを取り直させる
        runPlaybackHooks();
      }),
    );
    if (disposed) return;
    // ウォッチドッグによる mpv 自動再起動（仕様決定 BE）。インスタンスは
    // 消滅しないためカード・パネル・キューの紐付けはそのまま維持し、
    // トーストだけ出す。最終的な失敗は player://ended の reason=error で届く
    registerUnlisten(
      await listen<PlayerRestarted>("player://restarted", (ev) => {
        // mpv プロセスの差し替えで ab-loop-a/b は消えるため、表示状態も畳む
        dropAbLoop(ev.payload.instanceId);
        notify(t("player.restarted", { attempt: ev.payload.attempt }));
      }),
    );
    if (disposed) return;
    registerUnlisten(
      await listen<SponsorSkipped>("sponsor://skipped", (ev) => {
        const key =
          ev.payload.action === "skip" ? "sponsor.skipped" : "sponsor.notified";
        notify(t(key, { category: sponsorCategoryLabel(ev.payload.category) }));
      }),
    );
  });

  onDestroy(() => {
    disposed = true;
    for (const tid of pipTimers) clearTimeout(tid);
    pipTimers.clear();
    for (const u of unlistenFns) u();
    unlistenFns = [];
  });
</script>

<!-- リマウントを避けるため、非「/」では hidden で隠すだけ（アンマウントしない） -->
<div
  class="player-cards container"
  class:hidden={page.url.pathname !== "/"}
>
  <!-- PiP 窓の一括整列（FR-41、仕様決定 BQ）。全 PiP インスタンスの
       窓を window.screen の対象ディスプレイへ格子状に並べる。
       カードの有無で出入りするため、リマウントを避ける hidden 切替
       （ヒットずれ対策、FR-80） -->
  <div class="pip-tile-bar" class:hidden={players.size === 0}>
    <button
      title={windowing === "wayland"
        ? t("player.pipTile.wayland")
        : t("player.pipTile.hint")}
      disabled={pipTileBusy || pipCount === 0 || windowing === "wayland"}
      onclick={() => void tilePips()}
    >
      {t("player.pipTile")}
    </button>
    <span class="subtle">{t("player.pipTile.count", { count: pipCount })}</span>
  </div>
  {#each [...players.values()] as p (p.instanceId)}
    {@const info = channelInfos.get(p.videoId)}
    <section class="player panel panel--filled">
      <div class="player-title">
        {p.mediaTitle || p.videoId}
        <span class="badge">#{p.instanceId}</span>
      </div>

      <SeekBar
        position={p.position}
        duration={p.duration}
        disabled={p.duration <= 0}
        segments={segmentsFor(p)}
        showSegments={sponsorShowSegments.enabled}
        onseek={(seconds) => {
          control(p.instanceId, { type: "seek", seconds });
        }}
        onpreview={(seconds) => {
          const next = new Map(seekPreview);
          if (seconds === null) next.delete(p.instanceId);
          else next.set(p.instanceId, seconds);
          seekPreview = next;
        }}
      />
      <div class="times">
        <span>{fmtDuration(seekPreview.get(p.instanceId) ?? p.position)} / {p.duration > 0 ? fmtDuration(p.duration) : t("player.noDuration")}</span>
        <span class="subtle" class:hidden={p.fps <= 0}
          >{t("player.fps", { fps: p.fps.toFixed(2) })}</span
        >
        <span class="buffering" class:hidden={statusLabel(p) === ""}
          >{statusLabel(p)}</span
        >
      </div>

      <div class="controls">
        <button onclick={() => control(p.instanceId, { type: "pause", value: !p.pause })}>
          {p.pause ? t("player.resume") : t("player.pause")}
        </button>
        <button
          title={t("player.frameBackStep")}
          onclick={() => control(p.instanceId, { type: "frame_back_step" })}
        >
          ◀ 1f
        </button>
        <button
          title={t("player.frameStep")}
          onclick={() => control(p.instanceId, { type: "frame_step" })}
        >
          1f ▶
        </button>
        <label>
          {t("player.volume")}
          <input
            type="range"
            min="0"
            max="130"
            step="1"
            value={p.volume}
            onchange={(e) =>
              control(p.instanceId, {
                type: "volume",
                value: Number(e.currentTarget.value),
              })}
          />
          <span class="subtle">{Math.round(p.volume)}%</span>
        </label>
        <label>
          {t("player.speed")}
          <select
            value={p.speed}
            onchange={(e) =>
              control(p.instanceId, {
                type: "speed",
                value: Number(e.currentTarget.value),
              })}
          >
            {#each SPEED_OPTIONS as s}
              <option value={s} selected={s === p.speed}>{s}x</option>
            {/each}
          </select>
        </label>
        <label>
          {t("player.quality")}
          <select
            value={p.format}
            title={t("player.quality.hint")}
            disabled={qualityBusy.has(p.instanceId)}
            onchange={(e) =>
              setQuality(p.instanceId, e.currentTarget.value, e.currentTarget)}
          >
            {#each QUALITY_PRESETS as q}
              <option value={q.format} selected={q.format === p.format}>
                {t(q.key)}
              </option>
            {/each}
            {#if !QUALITY_PRESETS.some((q) => q.format === p.format)}
              <option value={p.format} selected>{p.format}</option>
            {/if}
          </select>
        </label>
        <label>
          {t("player.audio")}
          <!-- 一覧読込中・列挙済み・列挙失敗の 3 系統はリマウントを避ける
               ため hidden 切替とする（ヒットずれ対策、FR-80） -->
          <select
            class:hidden={!showAudioSelect}
            value={p.audioDevice}
            title={t("player.audio.hint")}
            disabled={audioBusy.has(p.instanceId)}
            onchange={(e) =>
              setAudioDevice(
                p.instanceId,
                e.currentTarget.value,
                e.currentTarget,
              )}
          >
            {#each audioDevices ?? [] as d}
              <option value={d.name} selected={d.name === p.audioDevice}>
                {audioLabel(d)}
              </option>
            {/each}
            <!-- 一覧に無い現在値（接続後に外れたデバイス等）も残す -->
            {#if !(audioDevices ?? []).some((d) => d.name === p.audioDevice)}
              <option value={p.audioDevice} selected>{p.audioDevice}</option>
            {/if}
          </select>
          <input
            type="text"
            class="audio-input"
            class:hidden={!showAudioInput}
            title={t("player.audio.hint")}
            placeholder={t("player.audio.placeholder")}
            value={p.audioDevice}
            disabled={audioBusy.has(p.instanceId)}
            onchange={(e) =>
              setAudioDevice(
                p.instanceId,
                e.currentTarget.value.trim(),
                e.currentTarget,
              )}
          />
          <span class="subtle" class:hidden={showAudioSelect || showAudioInput}
            >…</span
          >
        </label>
        <label>
          {t("player.subtitle")}
          <select
            value={p.sid}
            title={t("player.subtitle.hint")}
            disabled={subBusy.has(p.instanceId)}
            onchange={(e) =>
              setSubtitle(p.instanceId, e.currentTarget.value, e.currentTarget)}
          >
            <option value="no" selected={p.sid === "no"}>
              {t("player.subtitle.none")}
            </option>
            <option value="auto" selected={p.sid === "auto"}>
              {t("player.subtitle.auto")}
            </option>
            {#each p.subTracks as tr}
              <option value={String(tr.id)} selected={String(tr.id) === p.sid}>
                {subTrackLabel(tr)}
              </option>
            {/each}
            <!-- 選択肢に無い現在値（track-list 更新直後の切替等）も残す -->
            {#if p.sid !== "no" && p.sid !== "auto" && !p.subTracks.some((tr) => String(tr.id) === p.sid)}
              <option value={p.sid} selected>{p.sid}</option>
            {/if}
          </select>
        </label>
        <button
          onclick={() => void cycleLoop(p.instanceId)}
        >
          {t(LOOP_LABEL[loopMode(p.instanceId)])}
        </button>
        <button
          onclick={() => void cycleAbLoop(p.instanceId, p.videoId)}
        >
          {t(AB_LABEL[abLoopState(p.instanceId, p.videoId)])}
        </button>
        <button
          title={t("player.screenshot.hint")}
          onclick={() => void takeScreenshot(p.instanceId)}
        >
          {t("player.screenshot")}
        </button>
        <!-- 動画内ブックマーク（FR-49、仕様決定 BZ）。現在位置を保存する -->
        <button
          title={t("bookmark.add.hint")}
          onclick={() => void bookmarkAdd(p.videoId, p.position)}
        >
          {t("bookmark.add")}
        </button>
        <button
          title={p.pip ? undefined : t("player.pip.hint")}
          disabled={pipBusy.has(p.instanceId)}
          onclick={() => togglePip(p.instanceId, !p.pip)}
        >
          {p.pip ? t("player.unpip") : t("player.pip")}
        </button>
        <button
          title={focusKey ? t(focusKey) : undefined}
          disabled={focusKey !== null}
          onclick={() => void focusPlayer(p.instanceId)}
        >
          {t("player.focus")}
        </button>
        <button class="danger" onclick={() => closePlayer(p.instanceId)}>
          {t("player.close")}
        </button>
        <button class="link" onclick={() => toggleDesc(p.instanceId)}>
          {descOpen.has(p.instanceId) ? t("desc.hide") : t("desc.show")}
        </button>
        <button class="link" onclick={() => toggleRelated(p.instanceId)}>
          {relatedOpen.has(p.instanceId) ? t("related.hide") : t("related.show")}
        </button>
        <button class="link" onclick={() => toggleChat(p.instanceId, p.videoId)}>
          {chatPanel(p.instanceId)?.open ? t("chat.hide") : t("chat.show")}
        </button>
        <button
          class="link"
          title={t("player.copyLink.hint")}
          onclick={() => void copyLink(p)}
        >
          {t("player.copyLink")}
        </button>
        <!-- キューを背負うカードから自分のキューを選択状態でパネルを開く
             （FR-20・FR-26、仕様決定 AM・AS）。キュー紐付けの着脱で
             出入りするためリマウントを避ける hidden 切替（FR-80） -->
        <button
          class="link"
          class:hidden={queueKeyOfInstance(p.instanceId) === undefined}
          onclick={() => {
            queuePanel.selected = queueKeyOfInstance(p.instanceId) ?? null;
            queuePanel.sideTab = null;
            queuePanel.open = true;
          }}
        >
          {t("queue.show")}
        </button>
        <!-- 購読状態でのボタン出し分けもリマウントを避ける hidden 切替
             （ヒットずれ対策、FR-80） -->
        <button class="link" class:hidden={info?.subscribed !== true} disabled>
          {t("player.subscribed")}
        </button>
        <button
          class="link"
          class:hidden={info?.subscribed === true}
          title={info?.title ?? undefined}
          disabled={!info?.input || subscribing.has(p.videoId)}
          onclick={() => subscribePlaying(p.videoId)}
        >
          {t("player.subscribe")}
        </button>
      </div>

      <!-- カード内の 3 パネルはリマウントを避けるため常時マウントし、
           開閉はラッパの hidden 切替とする（ヒットずれ対策、FR-80・
           仕様決定 DE）。DescPanel / RelatedPanel は open で「開くたびの
           取り直し」を駆動する -->
      <div class:hidden={!chatPanel(p.instanceId)?.open}>
        <ChatPanel instanceId={p.instanceId} videoId={p.videoId} />
      </div>

      <div class:hidden={!descOpen.has(p.instanceId)}>
        <DescPanel
          instanceId={p.instanceId}
          videoId={p.videoId}
          open={descOpen.has(p.instanceId)}
        />
      </div>

      <div class:hidden={!relatedOpen.has(p.instanceId)}>
        <RelatedPanel
          instanceId={p.instanceId}
          videoId={p.videoId}
          open={relatedOpen.has(p.instanceId)}
        />
      </div>
    </section>
  {/each}
</div>

<style>
  .pip-tile-bar {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-top: 16px;
  }

  /* カード骨格はグローバル .panel + .panel--filled。ここでは間隔だけ */
  .player {
    margin-top: 16px;
  }

  .player-title {
    font-weight: 600;
    margin-bottom: 8px;
    overflow-wrap: anywhere;
  }

  .badge {
    color: var(--fg-muted);
    font-weight: 400;
    font-size: 0.85rem;
    margin-left: 8px;
  }

  .times {
    display: flex;
    gap: 12px;
    font-family: monospace;
    font-size: 0.95rem;
    align-items: baseline;
  }

  .buffering {
    color: var(--warn);
  }

  .controls {
    display: flex;
    gap: 12px;
    align-items: center;
    margin-top: 8px;
    flex-wrap: wrap;
  }

  .controls label {
    display: flex;
    gap: 8px;
    align-items: center;
    font-size: 0.9rem;
    color: var(--fg-dim);
  }

  .controls select {
    padding: 4px;
    border-radius: 6px;
  }

  .controls select option {
    max-width: 40ch;
  }

  .audio-input {
    width: 14em;
    font-family: monospace;
  }

  .subtle {
    font-size: 0.85rem;
  }
</style>
