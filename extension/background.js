// yt-browser opener — YouTube の動画・プレイリストを yt-browser で開く／
// 動画を一時キューやプレイリストへ追加する（yt-browser Phase 19・23・38・60・81、
// 仕様決定 AC・AH・AX・CA・CB・DN）
//
// - アクション（ツールバーボタン）: 動画画面・プレイリスト画面で有効。
//   ポップアップで「yt-browser で開く」「再生位置を引き継いで開く」
//   「キューに追加」「プレイリストへ追加」を選ぶ。
//   対象外ページでは無効化して押せないようにする（既定は無効とし、
//   ワーカー起動・インストール・ブラウザ起動時に既存タブを同期する）
// - 右クリックメニュー: 「yt-browser で開く」は動画・プレイリストへの
//   リンク上で、「yt-browser のキューに追加」は動画リンク上でのみ表示
// - 起動は Native Messaging で yt-browser 本体のホストモードへ URL と
//   action（open / queue / playlist_add）を渡す。playlist_add は
//   playlist_id も渡す。ホストが OS 経由で
//   yt-browser://<action>?url=<encoded> を開くので、Chrome の外部アプリ
//   確認も新規タブも出ない（起動中なら起動中インスタンスへ URL が渡る）
// - ポップアップのプレイリスト選択肢はホストへの `list_playlists`
//   要求で取得する（応答は { ok: true, playlists: [{id,name}] }。
//   取れないときは選択肢を「取得できません」にして追加ボタンを無効にする）
// - ホストが使えない（アプリ未起動で未登録など）か失敗を返したときは、
//   同じ action のスキーム方式でタブをアクティブで開き、バッジ「!」と
//   ツールチップで理由を示す

import {
  classify,
  classifyKind,
  formatNativeErrorReason,
  isAllowedInvokeAction,
  isTrustedExtensionSender,
  normalizePlaylists,
  runWithTimeout,
  schemePrefix,
  shouldApplyActionState,
} from "./shared.js";

const HOST_NAME = "io.github.tkg_tamagohan.yt_browser";
const NATIVE_TIMEOUT_MS = 5000;

const DEFAULT_TITLE = "yt-browser で開く";

function sendNativeWithTimeout(message, callback) {
  runWithTimeout(
    (done) => {
      chrome.runtime.sendNativeMessage(HOST_NAME, message, (response) => {
        const err = chrome.runtime.lastError;
        done(response, err ? new Error(err.message) : null);
      });
    },
    NATIVE_TIMEOUT_MS,
    (err, response) => callback(response, err),
  );
}

// Native Messaging で本体のホストへ URL と action を渡す。応答が ok
// でなければ同じ action のスキーム方式へフォールバックする。
// `extra.playlistId` は playlist_add のときだけ要求へ載せる。
// `extra.tabId` があれば失敗バッジをそのタブ単位で表示する
function sendToApp(targetUrl, action, extra = {}) {
  const message = { url: targetUrl, action };
  if (
    action === "playlist_add" &&
    Number.isInteger(extra.playlistId) &&
    extra.playlistId > 0
  ) {
    message.playlist_id = extra.playlistId;
  }
  sendNativeWithTimeout(message, (response, err) => {
    if (!err && response && response.ok === true) {
      void setIndicator(null, extra.tabId);
      return;
    }
    const reason = formatNativeErrorReason(err, response);
    void setIndicator(reason, extra.tabId);
    openViaScheme(targetUrl, action, extra);
  });
}

// 従来方式: スキームを踏ませて OS 経由でアプリを起動する。フォールバック
// でも要求された action をそのまま使う（キュー追加が開く動作に化けない）。
// playlist_add のスキームは playlist_id をクエリへ付ける（FR-50、仕様決定 CA）
// 現タブを書き換えるとページが失われるので専用タブをアクティブで開き、
// Chrome の確認ダイアログをその場で承認できるようにする。
// 承認後に残るタブは少し待って閉じる（承認/拒否どちらでも閉じてよい）
export function openViaScheme(targetUrl, action, extra = {}) {
  if (!isAllowedInvokeAction(action)) {
    console.warn("yt-browser opener: 許可されていないアクションです", action);
    return false;
  }
  let scheme = schemePrefix(action) + encodeURIComponent(targetUrl);
  if (
    action === "playlist_add" &&
    Number.isInteger(extra.playlistId) &&
    extra.playlistId > 0
  ) {
    scheme += `&playlist_id=${extra.playlistId}`;
  }
  chrome.tabs.create({ url: scheme, active: true }, (tab) => {
    if (tab?.id !== undefined) {
      setTimeout(() => {
        chrome.tabs.remove(tab.id, () => {
          void chrome.runtime.lastError;
        });
      }, 5000);
    }
  });
  return true;
}

// --- 失敗表示（バッジとツールチップ）。成功時は何も表示しない ---

// 応答が重なっても表示が最後の結果に収束するよう、更新を 1 本の
// Promise 連鎖で直列化する（途中で別の更新が割り込まない）
let indicatorChain = Promise.resolve();
// タブ単位およびタブ非特定の直近エラー（成功・タブ閉鎖でクリア）
const failureReasonsByTab = new Map();
let globalFailureReason = null;
// タブ単位の閉鎖世代（処理中のみ保持し、閉鎖後の再登録を抑止する）
const tabLifecycle = new Map();

function beginTabLifecycleOp(tabId) {
  let entry = tabLifecycle.get(tabId);
  if (!entry) {
    entry = { gen: 0, pending: 0 };
    tabLifecycle.set(tabId, entry);
  }
  entry.pending += 1;
  return entry.gen;
}

function endTabLifecycleOp(tabId) {
  const entry = tabLifecycle.get(tabId);
  if (!entry) return;
  entry.pending -= 1;
  if (entry.pending <= 0) {
    tabLifecycle.delete(tabId);
  }
}

function isTabLifecycleCurrent(tabId, startGen) {
  const entry = tabLifecycle.get(tabId);
  return Boolean(entry) && entry.gen === startGen;
}

// reason が null なら失敗表示を消し、文字列なら失敗表示にする
function setIndicator(reason, tabId) {
  indicatorChain = indicatorChain
    .then(() => (reason === null ? clearFailure(tabId) : showFailure(reason, tabId)))
    .catch((e) => console.warn("yt-browser opener: 表示を更新できません", e));
  return indicatorChain;
}

async function showFailure(reason, tabId) {
  if (typeof tabId === "number") {
    const startGen = beginTabLifecycleOp(tabId);
    try {
      await chrome.action.setBadgeText({ text: "!", tabId });
      await chrome.action.setBadgeBackgroundColor({ color: "#d93025", tabId });
      await chrome.action.setTitle({
        title: `${DEFAULT_TITLE}\n前回の失敗: ${reason}`,
        tabId,
      });
      if (isTabLifecycleCurrent(tabId, startGen)) {
        failureReasonsByTab.set(tabId, reason);
      }
    } catch (err) {
      failureReasonsByTab.delete(tabId);
      throw err;
    } finally {
      endTabLifecycleOp(tabId);
    }
  } else {
    globalFailureReason = reason;
    await chrome.action.setBadgeText({ text: "!" });
    await chrome.action.setBadgeBackgroundColor({ color: "#d93025" });
    await chrome.action.setTitle({ title: `${DEFAULT_TITLE}\n前回の失敗: ${reason}` });
  }
}

async function clearFailure(tabId) {
  if (typeof tabId === "number") {
    failureReasonsByTab.delete(tabId);
    await chrome.action.setBadgeText({ text: "", tabId });
    await chrome.action.setTitle({ title: DEFAULT_TITLE, tabId });
  } else {
    globalFailureReason = null;
    await chrome.action.setBadgeText({ text: "" });
    await chrome.action.setTitle({ title: DEFAULT_TITLE });
    for (const id of failureReasonsByTab.keys()) {
      try {
        await chrome.action.setBadgeText({ text: "", tabId: id });
        await chrome.action.setTitle({ title: DEFAULT_TITLE, tabId: id });
      } catch {
        // すでに閉じられたタブは無視する
      }
    }
    failureReasonsByTab.clear();
  }
}

// --- アクション（対象ページでのみ有効。本体の起動はポップアップが担う） ---

// 非同期 tabs.query / tabs.get の古い応答が新しい更新を上書きしないための世代管理
let actionStateSeq = 0;
const lastActionSeqByTab = new Map();

async function updateActionState(tabId, url, seq = ++actionStateSeq) {
  if (!shouldApplyActionState(lastActionSeqByTab.get(tabId), seq)) {
    return;
  }
  lastActionSeqByTab.set(tabId, seq);
  const ok = typeof url === "string" && classify(url);
  try {
    if (ok) {
      await chrome.action.enable(tabId);
    } else {
      await chrome.action.disable(tabId);
    }
  } catch {
    if (lastActionSeqByTab.get(tabId) === seq) {
      lastActionSeqByTab.delete(tabId);
    }
    // 判定中にタブが閉じられた場合は無視する
  }
}

// 全タブ既定のアクションを無効化した上で、既存タブの有効状態を同期する
async function syncActionStates() {
  try {
    const snapshotSeq = ++actionStateSeq;
    await chrome.action.disable();
    const tabs = await chrome.tabs.query({});
    await Promise.all(
      tabs
        .filter((tab) => tab.id !== undefined)
        .map((tab) => updateActionState(tab.id, tab.url, snapshotSeq)),
    );
  } catch {
    // 起動直後等でタブ取得できない場合は無視する
  }
}

chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  // タイトルやアイコン等の無関係な更新ではアクション状態を書き直さない
  if (changeInfo.url === undefined && changeInfo.status !== "complete") return;
  const seq = ++actionStateSeq;
  void updateActionState(tabId, changeInfo.url ?? tab.url, seq);
});

chrome.tabs.onRemoved.addListener((tabId) => {
  const entry = tabLifecycle.get(tabId);
  if (entry) {
    entry.gen += 1;
  }
  failureReasonsByTab.delete(tabId);
  lastActionSeqByTab.delete(tabId);
});

chrome.tabs.onActivated.addListener(async ({ tabId }) => {
  const seq = ++actionStateSeq;
  try {
    const tab = await chrome.tabs.get(tabId);
    await updateActionState(tabId, tab.url, seq);
  } catch {
    // タブがすでに閉じられている場合は無視する
  }
});

// --- ポップアップからの要求。プレイリスト一覧の中継・直近状態・起動委譲を返す ---
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!isTrustedExtensionSender(sender, chrome.runtime.id)) {
    return;
  }
  if (msg?.type === "classify" && typeof msg.url === "string") {
    sendResponse({ kind: classifyKind(msg.url) });
    return;
  }
  if (msg?.type === "get_status") {
    const lastError =
      typeof msg.tabId === "number"
        ? (failureReasonsByTab.get(msg.tabId) ?? globalFailureReason)
        : globalFailureReason;
    sendResponse({ lastError });
    return;
  }
  // ポップアップのプレイリスト選択肢。ホストへそのまま中継し、
  // 応答の { playlists: [{id,name}] } を返す。失敗は null を返して
  // ポップアップ側で選択肢を無効化する（FR-50、仕様決定 CA）
  if (msg?.type === "list_playlists") {
    sendNativeWithTimeout({ action: "list_playlists" }, (response, err) => {
      if (!err && response && response.ok === true) {
        sendResponse({
          playlists: normalizePlaylists(response.playlists),
        });
      } else {
        const reason = formatNativeErrorReason(err, response);
        sendResponse({ playlists: null, error: reason });
      }
    });
    // 非同期応答を使うので true を返してポートを開いたままにする
    return true;
  }
  if (msg?.type === "invoke") {
    if (typeof msg.url !== "string") {
      sendResponse({ ok: false, error: "invalid_url" });
      return;
    }
    if (!isAllowedInvokeAction(msg.action)) {
      sendResponse({ ok: false, error: "invalid_action" });
      return;
    }
    const tabId =
      Number.isInteger(msg.tabId) && msg.tabId >= 0 ? msg.tabId : undefined;
    if (msg.action === "open") {
      if (!classify(msg.url)) {
        sendResponse({ ok: false, error: "unsupported_url" });
        return;
      }
      sendToApp(msg.url, "open", { tabId });
      sendResponse({ ok: true });
      return;
    }
    if (classifyKind(msg.url) !== "video") {
      sendResponse({ ok: false, error: "unsupported_url" });
      return;
    }
    if (msg.action === "queue") {
      sendToApp(msg.url, "queue", { tabId });
      sendResponse({ ok: true });
      return;
    }
    if (!Number.isInteger(msg.playlistId) || msg.playlistId <= 0) {
      sendResponse({ ok: false, error: "invalid_playlist_id" });
      return;
    }
    sendToApp(msg.url, "playlist_add", { playlistId: msg.playlistId, tabId });
    sendResponse({ ok: true });
    return;
  }
});

// --- 右クリックメニュー（YouTube / Twitch リンク上のみ） ---

chrome.runtime.onInstalled.addListener(() => {
  void syncActionStates();
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "open-in-yt-browser",
      title: "yt-browser で開く",
      contexts: ["link"],
      targetUrlPatterns: [
        "*://*.youtube.com/watch*",
        "*://*.youtube.com/playlist*",
        "*://*.youtube.com/shorts/*",
        "*://*.youtube.com/live/*",
        "*://youtu.be/*",
        "*://twitch.tv/*",
        "*://www.twitch.tv/*",
        "*://m.twitch.tv/*",
        "*://clips.twitch.tv/*",
      ],
    });
    // キュー追加は動画リンクのみ（プレイリスト単体は対象外、仕様決定 AX）
    chrome.contextMenus.create({
      id: "queue-in-yt-browser",
      title: "yt-browser のキューに追加",
      contexts: ["link"],
      targetUrlPatterns: [
        "*://*.youtube.com/watch*",
        "*://*.youtube.com/shorts/*",
        "*://*.youtube.com/live/*",
        "*://youtu.be/*",
        "*://twitch.tv/*",
        "*://www.twitch.tv/*",
        "*://m.twitch.tv/*",
        "*://clips.twitch.tv/*",
      ],
    });
  });
});

chrome.runtime.onStartup.addListener(() => {
  void syncActionStates();
});

void syncActionStates();

chrome.contextMenus.onClicked.addListener((info, tab) => {
  const extra = typeof tab?.id === "number" ? { tabId: tab.id } : {};
  if (info.menuItemId === "open-in-yt-browser" && info.linkUrl) {
    if (classify(info.linkUrl)) sendToApp(info.linkUrl, "open", extra);
  } else if (info.menuItemId === "queue-in-yt-browser" && info.linkUrl) {
    if (classifyKind(info.linkUrl) === "video") sendToApp(info.linkUrl, "queue", extra);
  }
});
