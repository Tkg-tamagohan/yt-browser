// WebView2 復帰時の `app://resync` ペイロード正規化とプレイヤー差分同期の純粋ロジック
// （Phase 3C / Issue #243・決定 D）。

export type ResyncDomain = "feed" | "live" | "player";

export interface AppResyncPayload {
  domains: string[];
}

const VALID_DOMAINS: ReadonlySet<string> = new Set<ResyncDomain>([
  "feed",
  "live",
  "player",
]);

/// `app://resync` の `domains` 配列を未知要素除去・重複排除して正規化する。
export function normalizeResyncDomains(
  payload: AppResyncPayload | null | undefined,
): ResyncDomain[] {
  if (!payload || !Array.isArray(payload.domains)) return [];
  const seen = new Set<ResyncDomain>();
  const out: ResyncDomain[] = [];
  for (const raw of payload.domains) {
    if (VALID_DOMAINS.has(raw)) {
      const domain = raw as ResyncDomain;
      if (!seen.has(domain)) {
        seen.add(domain);
        out.push(domain);
      }
    }
  }
  return out;
}

export interface PlayerSnapshotLike {
  instanceId: number;
  videoId: string;
}

export interface ReconcilePlayersResult<T extends PlayerSnapshotLike> {
  next: Map<number, T>;
  removedIds: number[];
  switchedVideos: Array<{
    instanceId: number;
    prevVideoId: string;
    nextVideoId: string;
  }>;
}

/// サスペンド復帰時の `player_list` スナップショットを現在の共有マップへ差分反映する。
/// - `inFlight` に含まれるインスタンスは取得中に最新イベントが届いているため、現在マップ側を優先する。
/// - スナップショットに無く `inFlight` にも含まれない既存インスタンスは、サスペンド中に終了したため除去する。
/// - 同一インスタンスで `videoId` が変化していた場合は `switchedVideos` として通知対象を返す。
export function reconcilePlayerSnapshot<T extends PlayerSnapshotLike>(
  current: ReadonlyMap<number, T>,
  snapshot: readonly T[],
  inFlight: ReadonlySet<number>,
): ReconcilePlayersResult<T> {
  const next = new Map<number, T>();
  const snapById = new Map<number, T>();
  for (const item of snapshot) {
    snapById.set(item.instanceId, item);
  }

  const switchedVideos: Array<{
    instanceId: number;
    prevVideoId: string;
    nextVideoId: string;
  }> = [];

  for (const [id, snap] of snapById) {
    if (inFlight.has(id)) {
      const cur = current.get(id);
      if (cur) next.set(id, cur);
      continue;
    }
    const prev = current.get(id);
    if (prev && prev.videoId !== snap.videoId) {
      switchedVideos.push({
        instanceId: id,
        prevVideoId: prev.videoId,
        nextVideoId: snap.videoId,
      });
    }
    next.set(id, snap);
  }

  const removedIds: number[] = [];
  for (const [id, cur] of current) {
    if (snapById.has(id)) continue;
    if (inFlight.has(id)) {
      // 取得中に新規出現・更新されたインスタンスは保持する
      next.set(id, cur);
    } else {
      removedIds.push(id);
    }
  }

  return { next, removedIds, switchedVideos };
}

export interface ResyncExecutors {
  feed: () => void | Promise<void>;
  live: () => void | Promise<void>;
  player: () => void | Promise<void>;
}

/// 正規化済みドメインに応じて各ドメインの再同期ハンドラを呼び分ける。
export async function dispatchResyncDomains(
  payload: AppResyncPayload | null | undefined,
  executors: ResyncExecutors,
): Promise<ResyncDomain[]> {
  const domains = normalizeResyncDomains(payload);
  await Promise.all(
    domains.map(async (domain) => {
      if (domain === "feed") {
        await executors.feed();
      } else if (domain === "live") {
        await executors.live();
      } else if (domain === "player") {
        await executors.player();
      }
    }),
  );
  return domains;
}
