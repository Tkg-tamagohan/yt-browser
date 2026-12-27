// yt-browser opener ポップアップ（Phase 38・60・81、仕様決定 AX・CA・CB・DN）。
// 現在タブの URL を shared.js の classifyKind で判定し、
// 動画なら全ボタン、プレイリストなら「yt-browser で開く」のみ、
// 対象外ではすべて無効にする。「再生位置を引き継いで開く」は
// コンテントスクリプト（content.js）へ問い合わせた再生位置が
// 使えるときだけ有効にし、クリック時にも最新位置を再取得する（FR-51）。
// プレイリストの選択肢は background 経由でホストの list_playlists から
// 取り、選んだプレイリストへ現在の動画を追加する（FR-50）。
// 起動と失敗表示は background 側に委譲する
// （ボタンを押しても popup は閉じるだけで、結果の表示はバッジが担う）

import {
  classifyKind,
  formatPositionPreview,
  hasUsablePosition,
  resolveTimedOpenUrl,
  runWithTimeout,
  withTimeParam,
} from "./shared.js";

const openBtn = document.getElementById("open");
const openTimeBtn = document.getElementById("openWithTime");
const queueBtn = document.getElementById("queue");
const plSelect = document.getElementById("plSelect");
const plAddBtn = document.getElementById("plAdd");
const statusMsg = document.getElementById("statusMsg");

const OPEN_TIME_DEFAULT_LABEL = "再生位置を引き継いで開く";
const VIDEO_POSITION_TIMEOUT_MS = 1000;
const statusMessages = [];
let openTimeSubmitting = false;

function showStatus(text) {
  const normalized = typeof text === "string" ? text.trim() : "";
  if (!normalized || statusMessages.includes(normalized)) return;
  statusMessages.push(normalized);
  statusMsg.textContent = statusMessages.join("\n");
  statusMsg.hidden = false;
}

function setPlaylistPlaceholder(text) {
  plSelect.replaceChildren();
  const opt = document.createElement("option");
  opt.value = "";
  opt.textContent = text;
  plSelect.append(opt);
  plSelect.disabled = true;
  plAddBtn.disabled = true;
}

function requestStatus(tabId) {
  const msg =
    typeof tabId === "number"
      ? { type: "get_status", tabId }
      : { type: "get_status" };
  chrome.runtime.sendMessage(msg, (st) => {
    if (!chrome.runtime.lastError && st?.lastError) {
      showStatus(st.lastError);
    }
  });
}

// 位置引き継ぎ用の状態。「再生位置を引き継いで開く」が有効な間だけ timedUrl が値を持つ
let activeTabId;
let activeUrl = null;
let timedUrl = null;

function invoke(action, extra = {}) {
  chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
    // 位置引き継ぎでは t= 付きの URL を使い、それ以外は現在タブの URL
    const url = extra.url ?? tabs[0]?.url;
    const tabId = tabs[0]?.id ?? activeTabId;
    if (typeof url !== "string") {
      window.close();
      return;
    }
    // sendMessage の送出を待たずに popup が閉じるとメッセージが
    // 落ちうるため、コールバックで閉じる
    chrome.runtime.sendMessage(
      { type: "invoke", url, action, tabId, ...extra },
      () => window.close(),
    );
  });
}

chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
  const queryError = chrome.runtime.lastError;
  const tab = tabs?.[0];
  const url = tab?.url;
  const tabId = queryError ? undefined : tab?.id;
  requestStatus(tabId);
  if (queryError || typeof url !== "string") {
    setPlaylistPlaceholder("タブ URL を取得できません");
    openTimeBtn.title = "タブ URL を取得できません";
    return;
  }
  activeTabId = tabId;
  activeUrl = url;
  const kind = classifyKind(url);
  if (kind === "video" || kind === "playlist") {
    openBtn.disabled = false;
  }
  // キュー追加・プレイリスト追加は動画のみ（プレイリスト単体は対象外）
  if (kind !== "video") {
    setPlaylistPlaceholder("動画ページでのみ利用できます");
    openTimeBtn.title = "動画ページでのみ利用できます";
    return;
  }
  queueBtn.disabled = false;
  // 再生位置を引き継いで開く: 動画要素の現在位置が取れたときだけ有効。
  // コンテントスクリプトが無い・位置が取れない場合は無効のまま原因を title へ示す
  if (tabId !== undefined) {
    openTimeBtn.title = "再生位置を取得中です";
    chrome.tabs.sendMessage(tabId, { type: "video_position" }, (pos) => {
      if (chrome.runtime.lastError) {
        openTimeBtn.title =
          "動画ページから再生位置を取得できません（ページを再読み込みしてください）";
        return;
      }
      if (!pos) {
        openTimeBtn.title =
          "再生位置の応答がありません（ページを再読み込みしてください）";
        return;
      }
      if (typeof pos.position !== "number" || !Number.isFinite(pos.position)) {
        openTimeBtn.title = "広告再生中または再生可能な動画が見つかりません";
        return;
      }
      if (!hasUsablePosition(pos.position)) {
        openTimeBtn.title = "再生位置が 1 秒未満のため引き継げません";
        return;
      }
      timedUrl = withTimeParam(url, pos.position);
      const preview = formatPositionPreview(pos.position);
      openTimeBtn.textContent = preview
        ? `${OPEN_TIME_DEFAULT_LABEL}（${preview}）`
        : OPEN_TIME_DEFAULT_LABEL;
      openTimeBtn.title = preview
        ? `${preview} から yt-browser で開きます`
        : OPEN_TIME_DEFAULT_LABEL;
      openTimeBtn.disabled = false;
    });
  } else {
    openTimeBtn.title = "タブ情報を取得できないため再生位置を参照できません";
  }
  // プレイリスト一覧の取得。取れない・0 件のときは追加不可の確定状態へ遷移する
  chrome.runtime.sendMessage({ type: "list_playlists" }, (pl) => {
    if (chrome.runtime.lastError || !pl) {
      setPlaylistPlaceholder("プレイリストを取得できません");
      showStatus(
        chrome.runtime.lastError?.message
          ? `プレイリスト取得の通信に失敗しました（${chrome.runtime.lastError.message}）`
          : "プレイリストを取得できませんでした",
      );
      return;
    }
    const list = pl.playlists;
    if (!Array.isArray(list)) {
      setPlaylistPlaceholder("プレイリストを取得できません");
      showStatus(
        pl.error ??
          "本体アプリに接続できません。yt-browser を一度起動してください",
      );
      return;
    }
    if (list.length === 0) {
      setPlaylistPlaceholder("プレイリストがありません");
      return;
    }
    plSelect.replaceChildren();
    for (const p of list) {
      const opt = document.createElement("option");
      opt.value = String(p.id);
      opt.textContent = p.name;
      plSelect.append(opt);
    }
    plSelect.disabled = false;
    plAddBtn.disabled = false;
  });
});

openBtn.addEventListener("click", () => invoke("open"));
openTimeBtn.addEventListener("click", () => {
  if (timedUrl === null || openTimeSubmitting) return;
  openTimeSubmitting = true;
  openTimeBtn.disabled = true;
  if (activeTabId === undefined || activeUrl === null) {
    invoke("open", { url: timedUrl });
    return;
  }
  // 開口後も動画が進んでいるため、クリック時にも最新位置を再取得し、
  // 応答後にアクティブタブの ID・URL が一致するときだけ最新位置を反映する。
  // タイムアウト・失敗・無効値・タブ切替・遷移発生時は開口時の取得値へフォールバックする
  runWithTimeout(
    (done) => {
      try {
        chrome.tabs.sendMessage(
          activeTabId,
          { type: "video_position" },
          (pos) => {
            const err = chrome.runtime.lastError;
            done(pos, err ? new Error(err.message) : null);
          },
        );
      } catch (syncErr) {
        done(null, syncErr instanceof Error ? syncErr : new Error(String(syncErr)));
      }
    },
    VIDEO_POSITION_TIMEOUT_MS,
    (err, pos) => {
      if (err || !pos || !hasUsablePosition(pos.position)) {
        invoke("open", { url: timedUrl });
        return;
      }
      chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
        const freshUrl = resolveTimedOpenUrl({
          activeTabId,
          activeUrl,
          fallbackUrl: timedUrl,
          latestTab: tabs?.[0],
          positionResponse: pos,
          hasError: Boolean(chrome.runtime.lastError),
        });
        invoke("open", { url: freshUrl });
      });
    },
  );
});
queueBtn.addEventListener("click", () => invoke("queue"));
plAddBtn.addEventListener("click", () => {
  const id = Number(plSelect.value);
  if (Number.isInteger(id) && id > 0) {
    invoke("playlist_add", { playlistId: id });
  }
});
