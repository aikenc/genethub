import type { BlobPayload, BlobRef, RoundLayer, RoundTrunk, SessionNarrativePage, SessionPageRequest, SessionPageResult, SessionSummary, TrunkLocator } from "@genehub/proto";
import type { RegisteredRawScope, RegisteredViews } from "@genehub/proto/sync-types";
import type { MachineSummary } from "../workspace/directory";
import { useCallback, useEffect, useLayoutEffect, useMemo, useState, useSyncExternalStore } from "react";
import { readBlobs, type ActionArgs, type Client, type RegisteredAction } from "./client";
import { confirmNarrative, confirmedRoundEntry, historyKey, readCachedRoundLayer, roundLayerKey, timelineNarrative, updateTimelineNarrative, type TimelineNarrative } from "./history-cache";
export { clearHistory, confirmHistorySnapshot, confirmNarrative, historyFor, readEarlierHistory, timelineNarrative, updateTimelineNarrative, type TimelineNarrative } from "./history-cache";
import { batchScopePublication, confirmScopeReadBatch, historyPrefix, matchesScopeInstance, readPages, readScopePointObjects, readScopeQuery, reusableScopeRead, sourceScopeCache, scopeQueryKey, scopeReadFence, subscribeScopeCache, updateScopeObjects } from "./scope-cache";
export { readPages } from "./scope-cache";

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
    await subscription.refresh().catch(error => {
      if (!current()) return;
      if (!onError) throw error;
      onError(String(error));
    });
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
  if (!matchesScopeInstance(cache, instance)) return null;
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

export function readTrunkObjects(client: Client, id: string, refs: TrunkLocator[], current: () => boolean, missingOnly = false) {
  const cache = sourceScopeCache(client);
  const key = ({ roundId, trunkIndex }: TrunkLocator) => historyKey(id, "trunks", `${roundId}:${trunkIndex}`);
  return readScopePointObjects<RoundTrunk>(cache, historyPrefix(id), current, () => {
    const selected = missingOnly ? refs.filter(ref => !cache.objects.has(key(ref))) : refs;
    return {
      keys: selected.map(key),
      read: () => client.readScope<RoundTrunk[]>("round.trunk.read", { sessionId: id, refs: selected }),
      validate: read => {
        if (!Array.isArray(read) || read.length !== selected.length || read.some((trunk, index) => trunk.summary.index !== selected[index]?.trunkIndex)) {
          throw new Error("设备未返回完整的轮次记录");
        }
      },
    };
  });
}

export async function readBlobObjects(client: Client, id: string, refs: BlobRef[], current: () => boolean) {
  return readScopePointObjects<BlobPayload>(sourceScopeCache(client), historyPrefix(id), current, () => ({
    keys: refs.map(ref => historyKey(id, "blobs", ref.id)),
    read: () => readBlobs(client, id, refs),
  }));
}

export const sessionObject = (workspace: string, session: string) => JSON.stringify(["session", workspace, session]);

type PageSource = { active(): boolean; accepted(continued: boolean): void };
/** A lease exposes directory observation and finite pages from one source. */
export interface CatalogSource {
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
    binding?.current?.state !== "denied" && wanted() && (source?.active() ?? true);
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
      const confirmed = confirmScopeReadBatch(cache, accepted, {
        version, minimumRevision: Number(version ?? 0),
        ...(ownedContinuation ? { query: {
          ...ownedContinuation,
          nextCursor: pages[0]?.nextCursor ?? null,
        } } : {}),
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
