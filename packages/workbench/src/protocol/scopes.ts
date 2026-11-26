import type { BlobPayload, BlobRef, CatalogSessionRow, RoundLayer, RoundSummary, RoundTrunk, SessionPageRequest, SessionPageResult, SessionSummary, TrunkLocator } from "@genehub/proto";
import type { RegisteredRawScope, RegisteredViews } from "@genehub/proto/sync-types";
import type { MachineSummary } from "../workspace/directory";
import { useCallback, useMemo, useSyncExternalStore } from "react";
import { readBlobs, type ActionArgs, type Client, type RegisteredAction } from "./client";
import { reconcileScopeObject, sourceRecords, type ScopeCache } from "./scope-cache";

type Scope = keyof RegisteredViews | RegisteredRawScope;
type ScopeQuery<Name extends Scope> = Name extends keyof RegisteredViews ? RegisteredViews[Name]["query"] : unknown;

const subscribeVisibility = (change: () => void) => {
  document.addEventListener("visibilitychange", change);
  return () => document.removeEventListener("visibilitychange", change);
};
const pageVisible = () => document.visibilityState !== "hidden";

export function usePageVisible() {
  return useSyncExternalStore(subscribeVisibility, pageVisible, () => false);
}

const absent = {
  snapshot: () => undefined,
  subscribe: () => () => {},
};

export function useScope<Name extends Scope>(
  client: Client | null, name: Name, query?: ScopeQuery<Name>, onError?: (message: string) => void,
) {
  const key = JSON.stringify(query ?? null);
  const subscription = useMemo(() => client?.watchScope(name, { query: JSON.parse(key), onError }) ?? absent, [client, name, key, onError]);
  return useSyncExternalStore(subscription.subscribe, subscription.snapshot, absent.snapshot);
}

export async function act<Name extends RegisteredAction>(client: Client | null, name: Name, args: ActionArgs<Name>) {
  if (!client) throw new Error("the workbench is not connected yet");
  return client.act(name, args);
}

export function useAction<Name extends RegisteredAction>(client: Client | null, name: Name) {
  return useCallback((args: ActionArgs<Name>) => act(client, name, args), [client, name]);
}

type HistoryObjects = {
  rounds: RoundSummary[];
  layers: Record<string, Pick<RoundLayer, "trunks" | "nextCursor">>;
  trunks: Record<string, RoundTrunk>;
  blobs: Record<string, BlobPayload>;
};
const emptyHistory: HistoryObjects = { rounds: [], layers: {}, trunks: {}, blobs: {} };
export const historyRecords = sourceRecords<Record<string, HistoryObjects>>({});
export const historyFor = (client: Client | null, id: string) => historyRecords(client).getState()[id] ?? emptyHistory;

export function publishHistory<K extends Exclude<keyof HistoryObjects, "rounds">>(
  client: Client, id: string, kind: K, objects: HistoryObjects[K],
) {
  const current = historyFor(client, id);
  historyRecords(client).setState({ [id]: { ...current, [kind]: { ...current[kind], ...objects } } });
}

function mergeRounds(left: RoundSummary[], right: RoundSummary[], replace = false) {
  const known = new Map(left.map(round => [round.roundId, round]));
  const next = replace ? new Map<string, RoundSummary>() : known;
  for (const round of right) {
    const prior = known.get(round.roundId);
    next.set(round.roundId, prior && prior.endedAtMs > round.endedAtMs ? prior : round);
  }
  return [...next.values()].sort((a, b) => a.startedAtMs - b.startedAtMs);
}

export function confirmHistoryRounds(
  client: Client, id: string, observed: RoundSummary[], mode: "update" | "earlier" | "replace",
) {
  const current = historyFor(client, id);
  if (observed.length || mode === "replace") historyRecords(client).setState({ [id]: {
    ...current, rounds: mode === "earlier"
      ? mergeRounds(observed, current.rounds)
      : mergeRounds(current.rounds, observed, mode === "replace"),
  } });
}

// Limit history exchange pressure independently for each authenticated source.
const sourceReads = new WeakMap<Client, Promise<unknown>>();
function readSourceObjects<T>(client: Client, read: () => Promise<T>): Promise<T> {
  const pending = (sourceReads.get(client) ?? Promise.resolve()).then(read, read);
  sourceReads.set(client, pending.catch(() => undefined));
  return pending;
}

export function confirmRoundPage(client: Client, sessionId: string, page: RoundLayer, cursor?: string) {
  const id = page.round.roundId;
  const current = historyFor(client, sessionId);
  const previous = current.layers[id];
  if (cursor !== undefined && previous?.nextCursor !== cursor) return;
  const prior = previous?.trunks ?? [];
  const ordered = cursor === undefined ? [...prior, ...page.trunks] : [...page.trunks, ...prior];
  const trunks = new Map(ordered.map(trunk => [trunk.index, trunk]));
  const retainCursor = cursor === undefined && prior[0] && prior[0].index < (page.trunks[0]?.index ?? 0);
  const body = cursor === undefined && page.expandedTrunk;
  historyRecords(client).setState({ [sessionId]: {
    ...current,
    rounds: cursor === undefined ? mergeRounds(current.rounds, [page.round]) : current.rounds,
    layers: { ...current.layers, [id]: {
      trunks: [...trunks.values()].sort((a, b) => a.index - b.index),
      nextCursor: retainCursor ? previous?.nextCursor : page.nextCursor,
    } },
    trunks: body ? { ...current.trunks, [`${id}:${body.summary.index}`]: body } : current.trunks,
  } });
}

export function readRoundPage(client: Client, sessionId: string, roundId: string, current: () => boolean, cursor?: string, limit = 20) {
  return readSourceObjects(client, async () => {
    if (!current()) return;
    const before = historyFor(client, sessionId).layers;
    if (cursor !== undefined && before[roundId]?.nextCursor !== cursor) return;
    const page = await client.readScope<RoundLayer>("round.trunk.list", { sessionId, roundId, cursor, limit });
    const id = page.round.roundId;
    if (current() && (roundId === "latest" || id === roundId) &&
        (cursor !== undefined || historyFor(client, sessionId).layers[id] === before[id])) {
      confirmRoundPage(client, sessionId, page, cursor);
    }
  });
}

export function readTrunkObjects(client: Client, id: string, refs: TrunkLocator[], current: () => boolean, missingOnly = false) {
  return readSourceObjects(client, async () => {
    if (!current()) return null;
    const before = historyFor(client, id).trunks;
    if (missingOnly) refs = refs.filter(ref => !before[`${ref.roundId}:${ref.trunkIndex}`]);
    if (!refs.length) return [];
    const read = await client.readScope<RoundTrunk[]>("round.trunk.read", { sessionId: id, refs });
    if (!current()) return null;
    if (!Array.isArray(read) || read.length !== refs.length || read.some((trunk, index) => trunk.summary.index !== refs[index]?.trunkIndex)) {
      throw new Error("设备未返回完整的轮次记录");
    }
    const latest = historyFor(client, id).trunks;
    const entries = read.map((trunk, index) => {
      const key = `${refs[index]!.roundId}:${trunk.summary.index}`;
      return [key, latest[key] !== before[key] ? latest[key] ?? trunk : trunk] as const;
    });
    publishHistory(client, id, "trunks", Object.fromEntries(entries));
    return entries.map(([, trunk]) => trunk);
  });
}

export async function readBlobObjects(client: Client, id: string, refs: BlobRef[], current: () => boolean) {
  const read = await readBlobs(client, id, refs);
  if (!current()) return null;
  publishHistory(client, id, "blobs", Object.fromEntries(read.map(blob => [blob.id, blob])));
  return read;
}

/** Advance opaque continuations without permitting a cycle. */
export async function* readPages<Page extends { nextCursor?: string | null }>(read: (cursor: string | null) => Promise<Page>, stopAtRepeated = false) {
  const visited = new Set<string>();
  let cursor: string | null = null;
  do {
    const page = await read(cursor);
    yield page;
    cursor = page.nextCursor ?? null;
    if (cursor && visited.has(cursor)) {
      if (stopAtRepeated) return;
      throw new Error("会话分页游标未推进。");
    }
    if (cursor) visited.add(cursor);
  } while (cursor);
}

export const sessionObject = (workspace: string, session: string) => JSON.stringify(["session", workspace, session]);

type PageSource = { cache: ScopeCache; fence(): symbol | false | undefined; accepted(): void };
/** A lease exposes directory observation and finite pages from one source. */
export interface CatalogSource {
  current?: MachineSummary;
  confirm?(summary: SessionSummary, revision: number, version: string): boolean;
  includeArchived?: boolean;
  pages?: PageSource;
}
export const catalogSources = new WeakMap<Client, CatalogSource>();

/** Read bounded pages and publish their members through the source's object cache. */
export async function readSessionPages(
  client: Client, requests: SessionPageRequest[], includeArchived: boolean, wanted = () => true,
) {
  const binding = catalogSources.get(client), source = binding?.pages, cache = source?.cache;
  for (let attempt = 0; attempt < 3; attempt++) {
    const generation = source?.fence(), version = cache?.version;
    if (binding?.current?.state === "denied" || generation === false || !wanted()) throw new DOMException("Cancelled", "AbortError");
    const views = requests.map(request => {
      const key = JSON.stringify([request.workspaceId, request.cursor, request.limit, includeArchived, request.activeOnly ?? false]);
      const cached = cache?.confirmedReads?.[key];
      const known = cached?.keys.every(key => cache?.objects.has(key) &&
        (cache.observed?.get(key)?.revision ?? 0) <= cached.revision) ? cached : undefined;
      return { key, known, query: known ? { ...request, ifNoneMatch: known.version } : request };
    });
    const pages = await client.readScope<SessionPageResult[]>("session.page",
      { requests: views.map(view => view.query), includeArchived }, { timeoutMs: 30_000 });
    if (!Array.isArray(pages) || pages.length !== requests.length || pages.some((page, index) =>
      page.workspaceId !== requests[index]!.workspaceId || !Array.isArray(page.rows) ||
      page.workspaceId != null && page.rows.some(row => row.summary.workspaceId !== page.workspaceId)
    )) {
      throw new Error("目标机器没有返回所需的会话页。");
    }
    const current = catalogSources.get(client) === binding ? source?.fence() : false;
    if (current === false || !wanted()) throw new DOMException("Cancelled", "AbortError");
    if (!cache || !source) return pages;
    if (generation !== current || version !== cache.version ||
        pages.some(page => !page.error && (page.catalogRevision ?? -1) < Number(version ?? 0))) continue;
    if (pages.some((page, index) => page.notModified && !views[index]?.known)) {
      throw new Error("会话页缺少已确认的缓存。");
    }

    const objects = new Map(cache.objects), reads = cache.confirmedReads ??= {};
    for (const [index, page] of pages.entries()) {
      if (page.error) continue;
      const revision = page.catalogRevision ?? 0, { key, known } = views[index]!;
      const keys = page.notModified ? known!.keys : page.rows.map(item => {
        const key = sessionObject(item.summary.workspaceId, item.summary.id);
        const value = reconcileScopeObject(cache, key, revision, item, "page") as CatalogSessionRow;
        objects.set(key, value);
        return key;
      });
      page.rows = keys.map(key => objects.get(key) as CatalogSessionRow);
      if (page.etag) reads[key] = { version: page.etag, revision, keys };
    }
    cache.objects = objects;
    source.accepted();
    return pages;
  }
  throw new Error("目录正在变化，请重试此页。");
}

export async function readSessionPage(client: Client, request: SessionPageRequest, archived: boolean, wanted?: () => boolean) {
  const [page] = await readSessionPages(client, [request], archived, wanted);
  if (!page || page.error) throw new Error(page?.error ?? "目标机器没有返回会话页。");
  return page;
}

/** Used by the Forward target picker; its 500-row budget is explicit. */
export function readRecentSessions(client: Client, limit = 500): Promise<SessionSummary[]> {
  return scanPages(client, null, limit, false);
}

/** All current work, independent of how much history the reader has opened. */
export async function readActivitySessions(client: Client, workspaceId: string | null = null, signal?: AbortSignal): Promise<SessionSummary[]> {
  for (let attempt = 0; ; attempt++) {
    try { return await scanPages(client, workspaceId, 10000, true, signal); }
    catch (error) {
      if (signal?.aborted || attempt >= 2 || !String(error).includes("activity changed")) throw error;
    }
  }
}
async function scanPages(client: Client, workspaceId: string | null, limit: number, active: boolean, signal?: AbortSignal): Promise<SessionSummary[]> {
  const history: SessionSummary[] = [], activity = new Map<string, SessionSummary>();
  for await (const page of readPages(cursor => readSessionPage(client, {
    workspaceId, cursor, limit: active ? 100 : Math.min(100, limit - history.length), activeOnly: active,
  }, active, () => !signal?.aborted))) {
    if (active) {
      for (const { summary } of page.rows) activity.set(summary.id, summary);
      if (activity.size > limit) throw new Error("活动会话超过读取预算，状态尚未完整确认。");
    } else {
      history.push(...page.rows.map(row => row.summary));
      if (history.length >= limit) break;
    }
  }
  signal?.throwIfAborted();
  return active ? [...activity.values()] : history;
}
