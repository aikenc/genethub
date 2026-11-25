import type { BlobPayload, BlobRef, RoundTrunk, SessionPageRequest, SessionPageResult, SessionSummary, TrunkLocator } from "@genehub/proto";
import type { RegisteredViews } from "@genehub/proto/sync-types";
import { useCallback, useMemo, useSyncExternalStore } from "react";
import { readBlobs, type ActionArgs, type Client, type RegisteredAction } from "./client";
import { sourceRecords } from "./scope-cache";

type Scope = keyof RegisteredViews;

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
  client: Client | null, name: Name, query?: RegisteredViews[Name]["query"], onError?: (message: string) => void,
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
  trunks: Record<string, RoundTrunk>;
  blobs: Record<string, BlobPayload>;
};
const emptyHistory: HistoryObjects = { trunks: {}, blobs: {} };
export const historyRecords = sourceRecords<Record<string, HistoryObjects>>({});
export const historyFor = (client: Client | null, id: string) => historyRecords(client).getState()[id] ?? emptyHistory;

export function publishHistory<K extends keyof HistoryObjects>(
  client: Client, id: string, kind: K, objects: HistoryObjects[K],
) {
  const current = historyFor(client, id);
  historyRecords(client).setState({ [id]: { ...current, [kind]: { ...current[kind], ...objects } } });
}

export async function readTrunkObjects(client: Client, id: string, refs: TrunkLocator[], current: () => boolean) {
  const before = historyFor(client, id).trunks;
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
}

export async function readBlobObjects(client: Client, id: string, refs: BlobRef[], current: () => boolean) {
  const read = await readBlobs(client, id, refs);
  if (!current()) return null;
  publishHistory(client, id, "blobs", Object.fromEntries(read.map(blob => [blob.id, blob])));
  return read;
}

/** Advance opaque continuations without permitting a cycle. */
export async function* readPages<Page extends { nextCursor: string | null }>(read: (cursor: string | null) => Promise<Page>, stopAtRepeated = false) {
  const visited = new Set<string>();
  let cursor: string | null = null;
  do {
    const page = await read(cursor);
    yield page;
    cursor = page.nextCursor;
    if (cursor && visited.has(cursor)) {
      if (stopAtRepeated) return;
      throw new Error("会话分页游标未推进。");
    }
    if (cursor) visited.add(cursor);
  } while (cursor);
}

/** A bounded group of pages from one authenticated source. */
export async function readSessionPages(client: Client, requests: SessionPageRequest[], includeArchived: boolean) {
  const pages = await client.readScope<SessionPageResult[]>("session.page", { requests, includeArchived }, { timeoutMs: 30_000 });
  if (!Array.isArray(pages) || pages.length !== requests.length ||
      pages.some((page, index) => page.workspaceId !== requests[index]!.workspaceId)) {
    throw new Error("目标机器没有返回所需的会话页。");
  }
  return pages;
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
  for await (const page of readPages(async cursor => {
    signal?.throwIfAborted();
    const limitPerRead = active ? 100 : Math.min(100, limit - history.length);
    const [page] = await readSessionPages(client, [{ workspaceId, cursor, limit: limitPerRead, activeOnly: active }], active);
    if (!page || page.error) throw new Error(page?.error ?? "目标机器没有返回会话页。");
    return page;
  })) {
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
