import type { BlobPayload, BlobRef, CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, RoundLayer, RoundTrunk, SessionNarrativePage, SessionPageRequest, SessionPageResult, SessionSummary, TrunkLocator, WorkspaceInfo } from "@genehub/proto";
import type { RegisteredRawScope, RegisteredViews } from "@genehub/proto/sync-types";
import { useCallback, useEffect, useLayoutEffect, useMemo, useState, useSyncExternalStore } from "react";
import { readBlobs, type ActionArgs, type Client, type RegisteredAction } from "./client";
import { confirmNarrative, confirmedRoundEntry, historyKey, readCachedRoundLayer, roundLayerKey, timelineNarrative, updateTimelineNarrative, type TimelineNarrative } from "./history-cache";
export { clearHistory, confirmHistorySnapshot, confirmNarrative, historyFor, readEarlierHistory, timelineNarrative, updateTimelineNarrative, type TimelineNarrative } from "./history-cache";
import { batchScopePublication, beginScopeRead, compatible, confirmScopeObject, confirmScopeReadBatch, notifyScopeCache, readScopeQuery, restoreScope, scheduleScopePersistence, scopeCacheEpoch, scopeQueryCursor, seedScopeObjects, reusableScopeRead, sourceScopeCache, scopeReadFence, subscribeScopeCache, updateScopeObjects, writeScopeValue, type ScopeCache } from "./scope-cache";
import { historyPrefix } from "./history-cache";
import { memoScopeProjection, readPages, scopeQueryKey, settleScopeRead } from "./sync";
import type { Target } from "./target";
import { withDeadline } from "./machine-connections";
export { readPages } from "./sync";

export function refreshScopeValue<T>(
  cache: ScopeCache, key: string, instance: string | undefined,
  load: () => Promise<T>, wanted: () => boolean, onError?: (error: unknown) => void,
  select: (value: T) => unknown = value => value,
) {
  return settleScopeRead(beginScopeRead(cache, key, instance, wanted), load,
    value => writeScopeValue(cache, key, select(value)), onError);
}

type Scope = keyof RegisteredViews | RegisteredRawScope;
type ScopeQuery<Name extends Scope> = Name extends keyof RegisteredViews ? RegisteredViews[Name]["query"] : unknown;

const subscribeVisibility = (change: () => void) => {
  document.addEventListener("visibilitychange", change);
  return () => document.removeEventListener("visibilitychange", change);
};
export const pageVisible = () => document.visibilityState === "visible";

export function usePageVisible() {
  return useSyncExternalStore(subscribeVisibility, pageVisible, () => false);
}

const absent = {
  snapshot: () => undefined,
  subscribe: () => () => {},
  refresh: () => Promise.resolve(),
};

export function useSourceCache<T>(client: Client | null, read: () => T, serverRead = read): T {
  const cache = sourceScopeCache(client);
  const subscribe = useCallback((listener: () => void) => subscribeScopeCache(cache, listener), [cache]);
  return useSyncExternalStore(subscribe, read, serverRead);
}

export function useScopeHandle<Name extends Scope>(
  client: Client | null, name: Name, query?: ScopeQuery<Name>, onError?: (message: string) => void,
) {
  const key = scopeQueryKey(name, query);
  const subscription = useMemo(() => client?.watchScope(name, { query: JSON.parse(key)[1], onError }) ?? absent, [client, name, key, onError]);
  const value = useSyncExternalStore(subscription.subscribe, subscription.snapshot, absent.snapshot);
  const lifetime = useScopeReadLifetime(client, key);
  const refresh = useCallback(async () => {
    const current = lifetime.current();
    if (!current()) return;
    await settleScopeRead(current, () => subscription.refresh(), undefined, onError && (error => onError(String(error))));
  }, [subscription, lifetime, onError]);
  return { value, refresh, reads: lifetime };
}

export function useScope<Name extends Scope>(
  client: Client | null, name: Name, query?: ScopeQuery<Name>, onError?: (message: string) => void,
) {
  return useScopeHandle(client, name, query, onError).value;
}

/** Decode a confirmed raw view and report an unusable snapshot without losing its subscription. */
export function useScopeSelection<T>(
  client: Client | null, name: RegisteredRawScope, query: unknown,
  select: (objects: ReadonlyMap<string, unknown>) => T, report: (message: string | null) => void,
) {
  const { value: objects, ...handle } = useScopeHandle(client, name, query, report);
  const selected = useMemo(() => {
    if (!objects) return;
    try { return { value: select(objects), problem: null }; }
    catch (error) { return { value: undefined, problem: String(error) }; }
  }, [objects, select]);
  useEffect(() => { if (selected) report(selected.problem); }, [selected, report]);
  return { ...handle, value: selected?.value };
}

/** Retire interactive replies when their view leaves a source, even if it returns. */
export function useScopeReadLifetime(client: Client | null, selection?: string | null) {
  const lifetime = useMemo(() => ({ visit: false as false | symbol, pending: Symbol() }), [client, selection]);
  useLayoutEffect(() => {
    lifetime.visit = Symbol();
    return () => { lifetime.visit = false; lifetime.pending = Symbol(); };
  }, [lifetime]);
  return useMemo(() => {
    const retire = () => { lifetime.pending = Symbol(); };
    const fence = (owner: () => false | symbol) =>
      scopeReadFence(sourceScopeCache(client), "", client?.identity?.daemonInstanceId, owner);
    return {
      current: () => fence(() => lifetime.visit),
      begin: () => {
        retire();
        return fence(() => lifetime.visit && lifetime.pending);
      },
      retire,
    };
  }, [client, lifetime]);
}

export async function act<Name extends RegisteredAction>(client: Client | null, name: Name, args: ActionArgs<Name>) {
  if (!client) throw new Error("the workbench is not connected yet");
  return client.act(name, args);
}

export function useAction<Name extends RegisteredAction>(client: Client | null, name: Name) {
  return useCallback((args: ActionArgs<Name>) => act(client, name, args), [client, name]);
}

export function usePendingAction() {
  const [pending, setPending] = useState(0);
  const run = useCallback(async (action: () => Promise<unknown>) => {
    setPending(count => count + 1);
    try { await action(); }
    finally { setPending(count => count - 1); }
  }, []);
  return { busy: pending > 0, run };
}

/** A malformed reply returns null. A valid page without the item returns undefined. */
export async function lookupNarrativeItem(client: Client, sessionId: string, itemId: string | null) {
  const page = await client.readScope<SessionNarrativePage>("session.history", { layer: "narrative", sessionId, itemId });
  if (page?.source?.sessionId !== sessionId || !Array.isArray(page.items)) return null;
  return page.items.find(item => item.id === itemId);
}

export function readNarrativeItem(client: Client, id: string, itemId: string, source: () => boolean) {
  const cache = sourceScopeCache(client);
  const currentItem = (narrative: TimelineNarrative) => narrative.items.find(item => item.id === itemId);
  return readScopeQuery(cache, {
    prefix: historyPrefix(id), source,
    read: async () => ({
      before: currentItem(timelineNarrative(client, id)),
      item: await lookupNarrativeItem(client, id, itemId),
    }),
    confirm: ({ before, item }) => {
      if (item) updateTimelineNarrative(cache, id, current =>
        currentItem(current) === before ? confirmNarrative(current, { items: [item] }) : current);
    },
  });
}

export function confirmRoundPage(client: Client, sessionId: string, page: RoundLayer, { cursor, instance }: { cursor?: string; instance?: string } = {}) {
  const cache = sourceScopeCache(client);
  if (!compatible(cache, instance)) return null;
  const round = confirmedRoundEntry(cache, sessionId, page.round);
  if (cursor === undefined && round[1] !== page.round) return null;
  const id = page.round.roundId, queryKey = roundLayerKey(sessionId, id);
  const previous = readCachedRoundLayer(cache, queryKey);
  const prior = previous?.trunks ?? [];
  const ordered = cursor === undefined ? [...prior, ...page.trunks] : [...page.trunks, ...prior];
  const trunks = new Map(ordered.map(trunk => [trunk.index, trunk]));
  const retainCursor = cursor === undefined && prior[0] && prior[0].index < (page.trunks[0]?.index ?? 0);
  const nextCursor = retainCursor ? previous?.nextCursor : page.nextCursor;
  const body = cursor === undefined && page.expandedTrunk;
  const nextTrunks = [...trunks.values()].sort((a, b) => a.index - b.index);
  const puts: (readonly [string, unknown])[] = [[queryKey, { trunks: nextTrunks }]];
  if (cursor === undefined) puts.push(round);
  if (body) puts.push([historyKey(sessionId, "trunks", `${id}:${body.summary.index}`), body]);
  const confirmed = updateScopeObjects(cache, puts, [], { key: queryKey, expectedCursor: cursor, nextCursor: nextCursor ?? null });
  return confirmed ? { nextCursor } : null;
}

export function readRoundPage(client: Client, sessionId: string, roundId: string, current: () => boolean, cursor?: string, limit = 20) {
  const cache = sourceScopeCache(client);
  return readScopeQuery(cache, {
    prefix: historyPrefix(sessionId), source: current,
    continuation: { key: roundLayerKey(sessionId, roundId), expectedCursor: cursor },
    read: () => client.readScope<RoundLayer>("round.trunk.list", { sessionId, roundId, cursor, limit }),
    keyOf: page => page && (roundId === "latest" || page.round.roundId === roundId)
      ? roundLayerKey(sessionId, page.round.roundId) : null,
    confirm: page => confirmRoundPage(client, sessionId, page, { cursor }),
  });
}

export async function loadRoundTrunks(client: Client, sessionId: string, roundId: string, current: () => boolean) {
  if (!current()) return;
  const layer = readCachedRoundLayer(sourceScopeCache(client), roundLayerKey(sessionId, roundId));
  if (layer && !layer.nextCursor) return;
  for await (const _page of readPages(async cursor => {
    const confirmed = await readRoundPage(client, sessionId, roundId, current, cursor ?? undefined, 100);
    if (!current()) return;
    if (!confirmed) throw new Error("轮次记录正在变化，请重试。");
    return confirmed;
  }, false, layer?.nextCursor)) { /* Each page was confirmed with its continuation. */ }
}

function readHistoryObjects<T>(client: Client, id: string, source: () => boolean,
  prepare: () => { keys: string[]; read(): Promise<T[]> },
) {
  const cache = sourceScopeCache(client);
  return readScopeQuery(cache, {
    prefix: historyPrefix(id), source,
    read: async () => {
      const { keys, read } = prepare(), before = keys.map(key => cache.objects.get(key));
      const values = keys.length ? await read() : [];
      return { keys, before, values };
    },
    confirm: ({ keys, before, values }) => {
      updateScopeObjects(cache, keys.flatMap((key, index) => cache.objects.get(key) === before[index]
        ? [[key, values[index]!] as const] : []));
      const rows = keys.map(key => cache.objects.get(key) as T | undefined);
      return rows.some(row => row === undefined) ? null : rows as T[];
    },
  });
}

export function readTrunkObjects(client: Client, id: string, refs: TrunkLocator[], current: () => boolean, missingOnly = false) {
  const key = ({ roundId, trunkIndex }: TrunkLocator) => historyKey(id, "trunks", `${roundId}:${trunkIndex}`);
  return readHistoryObjects(client, id, current, () => {
    const selected = missingOnly ? refs.filter(ref => !sourceScopeCache(client).objects.has(key(ref))) : refs;
    return { keys: selected.map(key), read: async () => {
      const rows = await client.readScope<RoundTrunk[]>("round.trunk.read", { sessionId: id, refs: selected });
      if (!Array.isArray(rows) || rows.length !== selected.length ||
        rows.some((trunk, index) => trunk.summary.index !== selected[index]?.trunkIndex)) {
        throw new Error("设备未返回完整的轮次记录");
      }
      return rows;
    } };
  });
}

export function readBlobObjects(client: Client, id: string, refs: BlobRef[], current: () => boolean) {
  return readHistoryObjects<BlobPayload>(client, id, current, () => ({
    keys: refs.map(ref => historyKey(id, "blobs", ref.id)),
    read: () => readBlobs(client, id, refs),
  }));
}

export const sessionObject = (workspace: string, session: string) => JSON.stringify(["session", workspace, session]);

type PageSource = { active(): boolean; accepted(continued: boolean): void };
/** A lease exposes directory observation and finite pages from one source. */
export interface CatalogSource {
  instance?: string;
  current?: MachineSummary;
  onReaderError?: () => void;
  confirm?(summary: SessionSummary, revision: number, version: string): boolean;
  includeArchived?: boolean;
  pages?: PageSource;
}
export const catalogSources = new WeakMap<Client, CatalogSource>();

/** Read bounded pages and publish their members through the source's object cache. */
export function readSessionPages(
  client: Client, requests: SessionPageRequest[], includeArchived: boolean, wanted = () => true,
  continuation?: { key: string; prefix: string; expectedCursor: string | null },
) {
  if (continuation && requests.length !== 1) throw new Error("目录续接一次只能确认一页。");
  const binding = catalogSources.get(client), source = binding?.pages, cache = sourceScopeCache(client);
  const ownedContinuation = source ? continuation : undefined;
  const current = () => catalogSources.get(client) === binding &&
    binding?.current?.state !== "denied" &&
    (!binding?.instance || binding.instance === client.identity?.daemonInstanceId) && wanted() && (source?.active() ?? true);
  return readScopeQuery(cache, {
    prefix: continuation?.prefix ?? "directory.page", source: current, attempts: 3,
    continuation: ownedContinuation,
    read: async () => {
      const views = requests.map(request => {
        const key = JSON.stringify([request.workspaceId, request.cursor, request.limit, includeArchived, request.activeOnly ?? false]);
        const known = reusableScopeRead(cache, key);
        return { key, query: known ? { ...request, ifNoneMatch: known.version } : request };
      });
      const pages = await client.readScope<SessionPageResult[]>("session.page",
        { requests: views.map(view => view.query), includeArchived }, { timeoutMs: 30_000 });
      return { views, pages };
    },
    keyOf: () => continuation?.key,
    confirm: (result, version) => batchScopePublication(cache, () => {
      const { views, pages } = result;
      if (pages.length !== requests.length || pages.some((page, index) =>
        page.workspaceId !== requests[index]!.workspaceId ||
        page.workspaceId != null && page.rows.some(row => row.summary.workspaceId !== page.workspaceId)
      )) {
        throw new Error("目标机器没有返回所需的会话页。");
      }
      if (continuation && pages[0]?.error) throw new Error(pages[0].error);
      const accepted = pages.flatMap((result, index) => result.error ? [] : [{
        result, key: views[index]!.key,
        page: {
          revision: result.catalogRevision ?? 0, etag: result.etag, notModified: result.notModified,
          requestedEtag: views[index]!.query.ifNoneMatch ?? undefined,
          rows: result.notModified ? [] : result.rows.map(item => [
            sessionObject(item.summary.workspaceId, item.summary.id), item,
          ] as const),
        },
      }]);
      const confirmed = confirmScopeReadBatch(cache, accepted, version, ownedContinuation && {
        ...ownedContinuation, nextCursor: pages[0]?.nextCursor ?? null,
      });
      if (!confirmed) return null;
      for (const [index, { result }] of accepted.entries()) {
        result.rows = confirmed[index]!;
      }
      if (accepted.length && current()) source?.accepted(ownedContinuation !== undefined);
      return pages;
    }),
  }).then(pages => {
    if (pages) return pages;
    if (!current()) throw new DOMException("Cancelled", "AbortError");
    throw new Error("目录正在变化，请重试此页。");
  });
}

export async function readSessionPage(
  client: Client, request: SessionPageRequest, archived: boolean, wanted?: () => boolean,
  continuation?: { key: string; prefix: string; expectedCursor: string | null },
) {
  const [page] = await readSessionPages(client, [request], archived, wanted, continuation);
  if (!page || page.error) throw new Error(page?.error ?? "目标机器没有返回会话页。");
  return page;
}

/** Used by the Forward target picker; its 500-row budget is explicit. */
export async function readRecentSessions(client: Client, { limit = 500, signal }: { limit?: number; signal?: AbortSignal } = {}): Promise<SessionSummary[]> {
  const sessions: SessionSummary[] = [];
  for await (const page of readPages(cursor => readSessionPage(client, {
    workspaceId: null, cursor, limit: Math.min(100, limit - sessions.length), activeOnly: false,
  }, false, () => !signal?.aborted))) {
    sessions.push(...page.rows.map(row => row.summary));
    if (sessions.length >= limit) break;
  }
  return sessions;
}

export const directoryPage = { key: "directory.page", objectKey: '["page"]' };
const pageObject = directoryPage.objectKey, errorsObject = '["errors"]';
export const directoryCursor = (cache: ScopeCache) => scopeQueryCursor(cache, directoryPage.key) ?? null;
export const machineReady = ({ state }: Pick<MachineSummary, "state">) => state === "ready" || state === "partial";

export type SummaryState = "deferred" | "waiting" | "loading" | "ready" | "offline" | "denied" | "timeout" | "unavailable" | "notChecked" | "partial" | "rateLimited";
export interface MachineSummary {
  target: Target;
  state: SummaryState;
  stateSource: "directory" | "daemon" | "request";
  observedAt: string;
  refreshing?: boolean;
  cached?: boolean;
  catalogRevision?: number;
  catalogErrors?: CatalogScopeError[];
  version?: string;
  nextCursor?: string | null;
  updatedAt: string | null;
  sessions: SessionSummary[];
  activeSessionKeys?: ReadonlySet<string>;
  pointChecks?: ScopeCache["observed"];
  activityComplete?: boolean;
  workspaces: WorkspaceInfo[];
}
export function catalogSourceSnapshot(client: Client | null) {
  if (!client) return null;
  const source = catalogSources.get(client);
  return source?.instance && source.instance !== client.identity?.daemonInstanceId ? undefined : source?.current;
}
const workspaceSessions = new WeakMap<SessionSummary[], Map<string, SessionSummary[]>>();
export function catalogWorkspaceSessions(sessions: SessionSummary[] | undefined, workspaceId?: string): readonly SessionSummary[] {
  if (!sessions || workspaceId === undefined) return [];
  let index = workspaceSessions.get(sessions);
  if (!index) {
    index = new Map();
    for (const session of sessions) {
      const group = index.get(session.workspaceId);
      if (group) group.push(session);
      else index.set(session.workspaceId, [session]);
    }
    workspaceSessions.set(sessions, index);
  }
  return index.get(workspaceId) ?? [];
}
export const selectCatalogSession = (sessions: SessionSummary[] | undefined, id: string | null, workspaceId?: string) =>
  id ? (workspaceId === undefined ? sessions : catalogWorkspaceSessions(sessions, workspaceId))?.find(session => session.id === id) : undefined;
export const catalogSession = (client: Client | null, id: string | null, workspaceId?: string) =>
  selectCatalogSession(catalogSourceSnapshot(client)?.sessions, id, workspaceId);
export const pointCheckedAt = (source: MachineSummary | null, session: SessionSummary) =>
  source?.pointChecks?.get(sessionObject(session.workspaceId, session.id))?.at ?? 0;
export function confirmSessionObservation(client: Client, summary: SessionSummary, observation: unknown) {
  if (Array.isArray(observation) && Number.isSafeInteger(observation[0]) && observation[0] >= 0 &&
      typeof observation[1] === "string" && /^[0-9a-f]{64}:[01]$/.test(observation[1])) {
    return catalogSources.get(client)?.confirm?.(summary, observation[0], observation[1]);
  }
}
export function notifyCatalogSource(client: Client, row: MachineSummary, failed?: () => void) {
  const binding = row.state === "denied" ? {} : catalogSources.get(client) ?? {};
  Object.assign(binding, { current: row, onReaderError: failed });
  catalogSources.set(client, binding);
  notifyScopeCache(sourceScopeCache(client));
}
export function observeCatalogSource(client: Client, reader: (row: MachineSummary) => void) {
  let prior = catalogSourceSnapshot(client);
  const stop = subscribeScopeCache(sourceScopeCache(client), () => {
    const source = catalogSources.get(client);
    const value = catalogSourceSnapshot(client);
    if (prior === value) return;
    prior = value;
    if (prior) try { reader(prior); } catch { source?.onReaderError?.(); }
  });
  if (prior) reader(prior);
  return stop;
}
async function awaitCatalogSource(client: Client, signal?: AbortSignal) {
  let stop = () => {};
  try {
    return await withDeadline(() => new Promise<{ row: MachineSummary; binding: CatalogSource }>((resolve, reject) => {
      stop = observeCatalogSource(client, row => {
        const binding = catalogSources.get(client);
        if (binding?.current === row && machineReady(row) && !row.refreshing && row.catalogRevision !== undefined) resolve({ row, binding });
        else if (row.state === "denied" || row.state === "offline" || row.state === "timeout" || row.state === "unavailable") reject(new Error("目录读取未完成，请重试。"));
      });
    }), 45_000, "目录尚未就绪，请重试。", signal);
  } finally { stop(); }
}
export const readCatalogSource = (client: Client, signal?: AbortSignal) => awaitCatalogSource(client, signal).then(result => result.row);
export async function readWorkspaceHistory(client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
  const { binding } = await awaitCatalogSource(client, signal);
  signal.throwIfAborted();
  const wanted = () => !signal.aborted && catalogSources.get(client) === binding;
  if (!wanted()) throw new DOMException("Cancelled", "AbortError");
  if (binding.includeArchived === undefined) return;
  for await (const _ of readPages(cursor => readSessionPage(client,
    { workspaceId, cursor, limit: complete ? 100 : 10 }, binding.includeArchived!, wanted))) {
    if (!complete || !wanted()) break;
  }
}

type CachedRows = { updatedAt: string | null; objects: Array<[string, CatalogSessionRow | CatalogWorkspaceRow]> };
type DirectoryViewFields = Pick<MachineSummary, "sessions" | "workspaces" | "catalogErrors" | "activeSessionKeys">;
export type DirectoryStatus = Omit<MachineSummary, keyof DirectoryViewFields | "activityComplete" | "catalogRevision" | "nextCursor" | "pointChecks">;
export function directorySummary(status: DirectoryStatus, cache?: ScopeCache, confirmed = false): MachineSummary {
  const objects = directoryObjects(cache);
  return { ...status, ...objects, catalogRevision: cache?.version === undefined ? undefined : Number(cache.version),
    nextCursor: cache ? directoryCursor(cache) : null, pointChecks: cache?.observed,
    activityComplete: machineReady(status) && confirmed && !objects.catalogErrors?.length };
}
export function directoryState(cache: ScopeCache) {
  const { catalogErrors, workspaces } = directoryObjects(cache);
  return directoryCursor(cache) || catalogErrors?.length || workspaces.length > 500 ? "partial" : "ready";
}
const selection = memoScopeProjection<DirectoryViewFields>();
const empty: DirectoryViewFields = { sessions: [], workspaces: [] };
export function catalogRowMatches(key: string, value: unknown): boolean {
  if (key === errorsObject) return Array.isArray(value);
  if (key === pageObject) return value === null || typeof value === "string";
  const s = (value as CatalogSessionRow | undefined)?.summary, w = (value as CatalogWorkspaceRow | undefined)?.workspace;
  return s ? typeof s.id === "string" && typeof s.workspaceId === "string" && key === sessionObject(s.workspaceId, s.id) :
    typeof w?.id === "string" && key === JSON.stringify(["workspace", w.id]);
}
export function directoryObjects(cache?: ScopeCache): DirectoryViewFields {
  if (!cache) return empty;
  return selection.read(cache, cache.objects, prior => {
    const sessions: SessionSummary[] = [], workspaces: WorkspaceInfo[] = [], activeSessionKeys = new Set<string>();
    for (const [key, value] of cache.objects) {
      if (key.startsWith('["session",')) {
        const item = value as CatalogSessionRow;
        sessions.push(item.summary);
        if (item.active) activeSessionKeys.add(key);
      } else if (key.startsWith('["workspace",')) workspaces.push((value as CatalogWorkspaceRow).workspace);
    }
    return {
      sessions, activeSessionKeys, catalogErrors: cache.objects.get(errorsObject) as CatalogScopeError[] | undefined,
      workspaces: prior?.workspaces.length === workspaces.length && workspaces.every((w, i) => w === prior.workspaces[i]) ? prior.workspaces : workspaces,
    };
  });
}
function validRows(row: CachedRows): boolean {
  if (!Array.isArray(row?.objects) || row.objects.length > 16_096) return false;
  let sessions = 0, workspaces = 0;
  return row.objects.every(entry => {
    if (!Array.isArray(entry) || entry.length !== 2 || !entry[1] || !catalogRowMatches(...entry)) return false;
    const value = entry[1];
    return "summary" in value ? ++sessions <= 12_000 && typeof value.summary.agentId === "string" &&
      typeof value.summary.status === "string" && Number.isFinite(value.summary.updatedAtMs)
      : ++workspaces <= 4096 && typeof value.workspace.name === "string" && typeof value.workspace.root === "string";
  });
}
export function persistDirectory(key: string | null, cache: ScopeCache, updatedAt: string | null) {
  if (!key) return;
  const view = directoryObjects(cache);
  const ids = new Set(view.sessions.slice().sort((a, b) => b.updatedAtMs - a.updatedAtMs).slice(0, 500).map(s => sessionObject(s.workspaceId, s.id)));
  for (const id of view.activeSessionKeys ?? []) if (ids.size < 12_000) ids.add(id);
  for (const w of view.workspaces.slice(0, 4096)) ids.add(JSON.stringify(["workspace", w.id]));
  const objects = [...ids].map(id => [id, cache.objects.get(id)] as CachedRows["objects"][number]);
  scheduleScopePersistence(key, scopeCacheEpoch(), { objects, updatedAt }, data =>
    data.objects.length ? { ...data, objects: data.objects.slice(0, data.objects.length >> 1) } : null);
}
export async function restoreDirectory(key: string | null, cache: ScopeCache, current: () => boolean) {
  const data = await restoreScope(key, validRows);
  if (!data || !current() || cache.version !== undefined) return;
  seedScopeObjects(cache, data.objects);
  return data;
}

export function observeSessionSummary(client: Client, source: Pick<PageSource, "active">, publish: () => void): NonNullable<CatalogSource["confirm"]> {
  const cache = sourceScopeCache(client);
  return (item, revision, version) => batchScopePublication(cache, () => {
    if (!source.active()) return false;
    const key = sessionObject(item.workspaceId, item.id), old = cache.objects.get(key) as CatalogSessionRow | undefined;
    const accepted = confirmScopeObject(cache, key, revision, old?.version === version ? old :
      { summary: item, version, active: version.endsWith(":1") }, client.identity?.daemonInstanceId);
    if (accepted) publish();
    return accepted;
  });
}

export const catalogDiagnostic: NonNullable<NonNullable<Parameters<Client["watchScope"]>[1]>["onPublication"]> = ({ batch, bytes }, initial, requestId) => {
  const counts = { summaryRows: 0, workspaceRows: 0, removedRows: 0 };
  for (const op of batch.ops) {
    if (op.op === "put" && !catalogRowMatches(op.key, op.value)) throw new Error("invalid summary object identity");
    if (op.key.startsWith('["session",')) counts[op.op === "put" ? "summaryRows" : "removedRows"]++;
    if (op.key.startsWith('["workspace",') && op.op === "put") counts.workspaceRows++;
  }
  const revision = Number(batch.version);
  return { operation: "catalog.receive", requestId, phase: "finish", outcome: "ok", snapshot: initial, complete: batch.complete,
    revision, previousRevision: initial ? revision : Number(batch.baseVersion), ...counts, responseBytes: bytes };
};

export async function repairDirectory(client: Client, cache: ScopeCache, archived: boolean, live: () => boolean) {
  const { workspaces, catalogErrors } = directoryObjects(cache);
  const excluded = new Set(catalogErrors?.map(error => error.workspaceId));
  const parents = new Set(workspaces.map(w => w.agentSpace?.parentWorkspaceId));
  const seen = new Set([...cache.pages ?? []].flatMap(([key, data]) => {
    if (!data.receipt) return [];
    const [id, cursor] = JSON.parse(key) as [string | null, string | null];
    return id && cursor === null ? [id] : [];
  }));
  const repair = workspaces.filter(w => !excluded.has(w.id) &&
    (excluded.size || seen.has(w.id) || !w.agentSpace?.parentWorkspaceId && parents.has(w.id))).slice(0, 32);
  for (let i = 0; i < repair.length && live(); i += 10) {
    await readSessionPages(client, repair.slice(i, i + 10).map(w => ({
      workspaceId: w.id, cursor: null, limit: seen.has(w.id) ? 10 : 5,
    })), archived, live);
  }
}
