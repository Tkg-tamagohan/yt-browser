// FR-17・FR-29・FR-50・FR-51（仕様決定 AC・AX・CA・CB・DN）の拡張側ロジック。
// background.js（type="module"）・popup.js（type="module"）・
// Node テスト（extension/shared.test.js）のすべてから import できるよう、
// DOM・chrome API に触れない純粋関数だけを置く

const VIDEO_ID = /^[A-Za-z0-9_-]{11}$/;

/**
 * アクション別のスキームプレフィックス（native_host.rs の scheme_prefix と揃える）
 */
export function schemePrefix(action) {
  return `yt-browser://${action}?url=`;
}

/**
 * 対象 URL の種別: 動画（watch / youtu.be / shorts / live）は "video"、
 * プレイリスト（/playlist?list=）は "playlist"、対象外は null。
 * watch+list 複合は動画として扱う（アプリ側の classifyTarget と揃える）
 */
export function classifyKind(url) {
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
