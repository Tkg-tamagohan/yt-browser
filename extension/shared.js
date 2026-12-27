// FR-17・FR-29・FR-50・FR-51（仕様決定 AC・AX・CA・CB・DN）の拡張側ロジック。
// background.js（type="module"）・popup.js（type="module"）・
// Node テスト（extension/shared.test.js）のすべてから import できるよう、
// DOM・chrome API に触れない純粋関数だけを置く

const VIDEO_ID = /^[A-Za-z0-9_-]{11}$/;
// ytb-core/src/model/service.rs（MAX_TWITCH_*）と同期（CWE-20 / CWE-400 対策）
const TWITCH_LOGIN_RE = /^[A-Za-z0-9_]{1,64}$/;
const TWITCH_VOD_RE = /^[0-9]{1,32}$/;
const TWITCH_CLIP_RE = /^[A-Za-z0-9_-]{1,128}$/;
// ytb-core/src/model/service.rs・ytb-player/src/session/media_load.rs と同期
const TWITCH_RESERVED_PATHS = new Set([
  "directory",
  "downloads",
  "settings",
  "search",
  "subscriptions",
  "inventory",
  "wallet",
  "drops",
  "p",
  "u",
  "popout",
  "videos",
  "clip",
  "clips",
  "embed",
  "following",
  "browse",
  "dashboard",
  "moderator",
  "login",
  "signup",
  "logout",
  "activate",
  "payments",
  "friends",
  "messages",
  "turbo",
  "prime",
  "jobs",
  "store",
  "team",
  "collections",
  "subs",
  "security",
]);
const CLIPS_RESERVED_PATHS = new Set([
  "embed",
  "create",
  "directory",
  "settings",
  "search",
  "login",
  "signup",
  "logout",
]);

function parseHttpUrlHostAndPath(rawUrl) {
  if (typeof rawUrl !== "string" || /[\x00-\x1f\x7f-\x9f]/.test(rawUrl)) {
    return null;
  }
  const lower = rawUrl.toLowerCase();
  let rest;
  if (lower.startsWith("https://")) {
    rest = rawUrl.slice(8);
  } else if (lower.startsWith("http://")) {
    rest = rawUrl.slice(7);
  } else {
    return null;
  }
  const endMatch = rest.search(/[\/\\?#]/);
  const end = endMatch === -1 ? rest.length : endMatch;
  const authority = rest.slice(0, end);
  if (!authority || authority.includes("@")) {
    return null;
  }
  const colonIdx = authority.indexOf(":");
  const hostRaw = colonIdx === -1 ? authority : authority.slice(0, colonIdx);
  if (colonIdx !== -1) {
    const portStr = authority.slice(colonIdx + 1);
    if (!/^[0-9]+$/.test(portStr)) return null;
    const portNum = Number(portStr);
    if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      return null;
    }
  }
  const host = hostRaw.replace(/\.+$/, "").toLowerCase();
  if (!host || !/^[a-z0-9.-]+$/.test(host)) {
    return null;
  }
  const path = rest.slice(end).split(/[?#]/, 1)[0] ?? "";
  return { host, path };
}

function isValidTwitchLogin(login) {
  return (
    TWITCH_LOGIN_RE.test(login) &&
    !TWITCH_RESERVED_PATHS.has(login.toLowerCase())
  );
}

function isTwitchVideoUrl(rawUrl) {
  const parsed = parseHttpUrlHostAndPath(rawUrl);
  if (!parsed) return false;
  const { host, path } = parsed;
  const pathNoTrailing = path.endsWith("/") ? path.slice(0, -1) : path;
  if (!pathNoTrailing.startsWith("/")) return false;
  const segments = pathNoTrailing.slice(1).split("/");
  if (segments.some((s) => s.length === 0)) return false;

  if (
    host === "twitch.tv" ||
    host === "www.twitch.tv" ||
    host === "m.twitch.tv"
  ) {
    if (segments.length === 1) {
      return isValidTwitchLogin(segments[0]);
    }
    if (segments.length === 2 && segments[0] === "videos") {
      return TWITCH_VOD_RE.test(segments[1]);
    }
    if (segments.length === 3 && segments[1] === "clip") {
      return isValidTwitchLogin(segments[0]) && TWITCH_CLIP_RE.test(segments[2]);
    }
    return false;
  }
  if (host === "clips.twitch.tv") {
    return (
      segments.length === 1 &&
      TWITCH_CLIP_RE.test(segments[0]) &&
      !CLIPS_RESERVED_PATHS.has(segments[0].toLowerCase())
    );
  }
  return false;
}

export const ALLOWED_INVOKE_ACTIONS = Object.freeze([
  "open",
  "queue",
  "playlist_add",
]);
const ALLOWED_INVOKE_ACTION_SET = new Set(ALLOWED_INVOKE_ACTIONS);

/**
 * 許可された起動アクション（open / queue / playlist_add）かを検証する。
 * プロトタイプチェーン上のキー（toString / __proto__ 等）を拒否するため Set で判定する
 */
export function isAllowedInvokeAction(action) {
  return typeof action === "string" && ALLOWED_INVOKE_ACTION_SET.has(action);
}

/**
 * Native Host の list_playlists 応答配列を検証・正規化する。
 * 正の整数 id と文字列 name を持つ要素だけを残し、余計なフィールドを落とす
 */
export function normalizePlaylists(raw) {
  if (!Array.isArray(raw)) return [];
  return raw
    .filter(
      (p) =>
        Boolean(p) &&
        typeof p === "object" &&
        Number.isInteger(p.id) &&
        p.id > 0 &&
        typeof p.name === "string",
    )
    .map((p) => ({ id: p.id, name: p.name }));
}

/**
 * アクション別のスキームプレフィックス（native_host.rs の scheme_prefix と揃える）
 */
export function schemePrefix(action) {
  return `yt-browser://${action}?url=`;
}

/**
 * 対象 URL の種別: 動画（YouTube watch / youtu.be / shorts / live、
 * Twitch ライブ / VOD / クリップ）は "video"、
 * プレイリスト（YouTube /playlist?list=）は "playlist"、対象外は null。
 * watch+list 複合は動画として扱う（アプリ側の classifyTarget と揃える）
 */
export function classifyKind(url) {
  if (isTwitchVideoUrl(url)) {
    return "video";
  }
  let u;
  try {
    u = new URL(url);
  } catch {
    return null;
  }
  if (u.protocol !== "https:" && u.protocol !== "http:") return null;
  const host = u.hostname.replace(/^www\./, "");
  if (host === "youtu.be") {
    return VIDEO_ID.test(u.pathname.split("/")[1] ?? "") ? "video" : null;
  }
  if (
    host !== "youtube.com" &&
    host !== "music.youtube.com" &&
    host !== "m.youtube.com"
  ) {
    return null;
  }
  const path = u.pathname;
  if (path === "/playlist") return u.searchParams.get("list") ? "playlist" : null;
  if (path === "/watch") {
    return VIDEO_ID.test(u.searchParams.get("v") ?? "") ? "video" : null;
  }
  return /^\/(shorts|live)\/[A-Za-z0-9_-]{11}(?:\/|$)/.test(path)
    ? "video"
    : null;
}

/**
 * 「yt-browser で開く」の対象は動画・プレイリスト両方
 */
export function classify(url) {
  return classifyKind(url) !== null;
}

/**
 * 動画の再生位置（秒）として URL へ `t=` を付ける意味があるか。
 * 冒頭（1 秒未満）・非数は通常の「開く」と同じ挙動にするため付けない
 */
export function hasUsablePosition(pos) {
  return typeof pos === "number" && Number.isFinite(pos) && pos >= 1;
}

/**
 * URL の `t=` を秒へ付け替える。既存の `t=` は上書きし、
 * 他のクエリは温存する（アプリ側の t= 解釈は ytb-core の
 * parse_start_seconds が担うので、ここでは整数秒を書くだけにする）
 */
export function withTimeParam(url, seconds) {
  const u = new URL(url);
  u.searchParams.set("t", String(Math.floor(seconds)));
  return u.toString();
}

/**
 * 再生位置（秒）をボタン表示用の `M:SS` / `H:MM:SS` 形式へ整形する。
 * 引き継ぎ対象外の再生位置（1 秒未満・非数等）は null を返す
 */
export function formatPositionPreview(seconds) {
  if (!hasUsablePosition(seconds)) return null;
  const total = Math.floor(seconds);
  const hours = Math.floor(total / 3600);
  const mins = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
  }
  return `${mins}:${String(secs).padStart(2, "0")}`;
}

/**
 * Native Messaging 呼び出し失敗時のエラー文言を種別ごとに整形する。
 * タイムアウト・ホスト未登録・その他の通信切断・アプリ応答エラーを分岐する
 */
export function formatNativeErrorReason(err, response) {
  if (err) {
    const rawMsg = typeof err.message === "string" ? err.message.trim() : "";
    const detail =
      rawMsg ||
      (typeof err === "string" ? err.trim() : "") ||
      err.name ||
      "unknown";
    if (err.name === "NativeTimeoutError") {
      return `本体アプリの応答がタイムアウトしました（${detail}）。yt-browser が応答できる状態か確認してください`;
    }
    if (
      /native messaging host not found|no such native application/i.test(detail)
    ) {
      return `アプリが未登録か見つかりません（${detail}）。yt-browser を一度起動すると登録されます`;
    }
    return `アプリとの通信が切断されました（${detail}）。yt-browser が起動できるか確認してください`;
  }
  const appError =
    typeof response?.error === "string" && response.error.trim().length > 0
      ? response.error.trim()
      : "unknown";
  return `アプリが失敗を返しました（${appError}）`;
}

/**
 * 非同期コールバック呼び出しへタイムアウトと二重確定防止（settled ガード）を付ける。
 * 期限までに完了しなければタイムアウトエラーで 1 回だけ onDone を呼び、
 * その後遅れて到着した応答は無視する
 */
export function runWithTimeout(invokeFn, timeoutMs, onDone) {
  let settled = false;
  const finish = (err, response) => {
    if (settled) return;
    settled = true;
    clearTimeout(timer);
    onDone(err, response);
  };
  const timer = setTimeout(() => {
    const err = new Error(
      `Native Messaging ホストの応答がタイムアウトしました（${timeoutMs}ms）`,
    );
    err.name = "NativeTimeoutError";
    finish(err, null);
  }, timeoutMs);
  invokeFn((response, err) => {
    finish(err ?? null, response);
  });
}

/**
 * 拡張内（ポップアップ等）からのメッセージ送信元かを検証する。
 * 同一拡張 ID かつタブ経由（content script 等）でないことを要求する
 */
export function isTrustedExtensionSender(sender, runtimeId) {
  return (
    Boolean(sender) &&
    typeof runtimeId === "string" &&
    runtimeId.length > 0 &&
    sender.id === runtimeId &&
    !sender.tab
  );
}

/**
 * タブのアクション状態更新候補 seq が既適用 appliedSeq より新しいかを判定する。
 * 古い tabs.query スナップショットが新しい onUpdated / onActivated を
 * 上書きすることを防ぐ
 */
export function shouldApplyActionState(appliedSeq, candidateSeq) {
  if (typeof candidateSeq !== "number" || !Number.isFinite(candidateSeq)) {
    return false;
  }
  if (typeof appliedSeq !== "number" || !Number.isFinite(appliedSeq)) {
    return true;
  }
  return candidateSeq > appliedSeq;
}

/**
 * クリック時再取得の再生位置と最新アクティブタブから開く URL を決定する。
 * 通信失敗・無効値・タブ ID または URL の不一致時は開口時の fallbackUrl を返す
 */
export function resolveTimedOpenUrl({
  activeTabId,
  activeUrl,
  fallbackUrl,
  latestTab,
  positionResponse,
  hasError = false,
}) {
  if (
    activeTabId === undefined ||
    typeof activeUrl !== "string" ||
    hasError ||
    !positionResponse ||
    !hasUsablePosition(positionResponse.position)
  ) {
    return fallbackUrl;
  }
  if (
    !latestTab ||
    latestTab.id !== activeTabId ||
    typeof latestTab.url !== "string" ||
    latestTab.url !== activeUrl
  ) {
    return fallbackUrl;
  }
  return withTimeParam(activeUrl, positionResponse.position);
}
