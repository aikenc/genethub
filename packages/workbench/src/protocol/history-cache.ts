import type { BlobPayload, RoundLayer, RoundSummary, RoundTrunk, SessionEvent, SessionSnapshot, TimelineItem, SessionStatus, PermissionRequest, TurnError, Usage } from "@genehub/proto";
import type { Client, TimelineEvent } from "./client";
import { batchScopePublication, clearScopeObjects, readScopeQuery, readScopeValue, sourceScopeCache, scopeQueryCursor, writeScopeValue, updateScopeObjects, type ScopeCache } from "./scope-cache";
import { memoScopeProjection } from "./sync";

export const historyPrefix = (sessionId: string) => `${JSON.stringify(["session-history", sessionId]).slice(0, -1)},`;

export type TimelineNarrative = Pick<SessionSnapshot, "items" | "historyExcerptIds">;
type TimelineHistory = { order: string[]; excerpts?: string[]; windowed?: boolean };

export type HistoryObjects = {
  rounds: RoundSummary[];
  layers: Record<string, Pick<RoundLayer, "trunks" | "nextCursor">>;
  trunks: readonly RoundTrunk[];
  trunk(key: string): RoundTrunk | undefined;
  blob(id: string): BlobPayload | undefined;
  before?: string;
};
const emptyHistory: HistoryObjects = { rounds: [], layers: {}, trunks: [], trunk: () => undefined, blob: () => undefined };
const historyKindPrefix = (sessionId: string, kind: string) =>
  `${historyPrefix(sessionId)}${JSON.stringify(kind)},`;
export const historyKey = (sessionId: string, kind: string, id: string) =>
  `${historyKindPrefix(sessionId, kind)}${JSON.stringify(id)}]`;
export const roundLayerKey = (sessionId: string, roundId: string) => historyKey(sessionId, "layers", roundId);
export function readCachedRoundLayer(cache: ScopeCache, key: string) {
  const layer = cache.objects.get(key) as Pick<RoundLayer, "trunks"> | undefined;
  return layer && { ...layer, nextCursor: scopeQueryCursor(cache, key) };
}
const historyWindowKey = (sessionId: string) => historyKey(sessionId, "window", "");
const itemKey = (sessionId: string, id: string) => historyKey(sessionId, "items", id);
const narrativeKey = (sessionId: string) => historyKey(sessionId, "narrative", "");
const executionKey = (sessionId: string) => historyKey(sessionId, "execution", "");

export interface TimelineExecution {
  status: SessionStatus;
  activeTurn: string | null;
  activeTurnStartedAtMs?: number | null;
  activeTurnModelId?: string | null;
  pendingPermission: PermissionRequest | null;
  lastError: TurnError | null;
  usage: Usage | null;
}

export const idleTimelineExecution: TimelineExecution = {
  status: "idle",
  activeTurn: null,
  activeTurnStartedAtMs: null,
  activeTurnModelId: undefined,
  pendingPermission: null,
  lastError: null,
  usage: null,
};

export function timelineExecution(client: Client | null, id: string | null): TimelineExecution | undefined {
  return id === null ? undefined : readScopeValue(sourceScopeCache(client), executionKey(id));
}

export function applyExecutionEvent(
  state: TimelineExecution, event: TimelineEvent, model: () => string | null,
): TimelineExecution {
  switch (event.type) {
    case "turnStarted":
      return {
        ...state,
        activeTurn: event.turnId,
        activeTurnStartedAtMs: event.startedAtMs || Date.now(),
        activeTurnModelId: event.turnModelId !== undefined ? event.turnModelId : model(),
        status: "running", lastError: null, usage: null,
      };
    case "item":
      // A durable admission can arrive before the adapter has a turn.
      return event.item.type === "userMessage" && event.turnId && state.status === "idle"
        ? { ...state, status: "running" } : state;
    case "turnProgress":
      return { ...state, usage: event.usage };
    case "turnCompleted":
    case "turnFailed":
    case "turnCanceled":
      return {
        ...state, activeTurn: null, activeTurnStartedAtMs: null, activeTurnModelId: undefined,
        status: event.type === "turnFailed" ? "failed" : "idle",
        usage: event.type === "turnCompleted" ? event.usage : state.usage,
        lastError: event.type === "turnFailed" ? event.error : state.lastError,
      };
    case "permissionRequested":
      return { ...state, status: "waiting", pendingPermission: event.request };
    case "permissionResolved":
      return state.pendingPermission?.id === event.requestId
        ? { ...state, status: state.activeTurn ? "running" : "idle", pendingPermission: null }
        : state;
    case "sessionStatusChanged":
      return { ...state, status: event.status };
    default:
      return state;
  }
}

export function confirmLiveUpdate(
  cache: ScopeCache, id: string, event: TimelineEvent, model: () => string | null,
  notify: (before: TimelineExecution) => void,
): void {
  batchScopePublication(cache, () => {
    const key = executionKey(id);
    const before = readScopeValue<TimelineExecution>(cache, key) ?? idleTimelineExecution;
    const execution = applyExecutionEvent(before, event, model);
    if (execution !== before) writeScopeValue(cache, key, execution);
    installNarrativeEvent(cache, id, event);
    notify(before);
  });
}
const emptyNarrative: TimelineNarrative = { items: [] };

const historySelections = memoScopeProjection<Map<string, WeakRef<HistoryObjects>>>();

export const historyFor = (client: Client | null, id: string): HistoryObjects => {
  if (!client) return emptyHistory;
  const cache = sourceScopeCache(client);
  const selection = historySelections.read(cache, cache.objects, () => new Map(), cache.clock);
  const known = selection.get(id)?.deref();
  if (known) return known;
  const { objects } = cache, prefix = historyPrefix(id);
  const blobs = historyKindPrefix(id, "blobs"), items = historyKindPrefix(id, "items");
  const trunks: RoundTrunk[] = [];
  const history: HistoryObjects = {
    rounds: [], layers: {}, trunks, before: scopeQueryCursor(cache, historyWindowKey(id)),
    trunk: key => objects.get(historyKey(id, "trunks", key)) as RoundTrunk | undefined,
    blob: blobId => objects.get(historyKey(id, "blobs", blobId)) as BlobPayload | undefined,
  };
  for (const [key, value] of objects) {
    if (!key.startsWith(prefix) || key.startsWith(blobs) || key.startsWith(items)) continue;
    const [kind, item] = JSON.parse(`[${key.slice(prefix.length)}`) as [keyof HistoryObjects, string];
    if (kind === "rounds") history.rounds.push(value as RoundSummary);
    else if (kind === "layers") history.layers[item] = readCachedRoundLayer(cache, key)!;
    else if (kind === "trunks") trunks.push(value as RoundTrunk);
  }
  history.rounds.sort((a, b) => a.startedAtMs - b.startedAtMs);
  selection.set(id, new WeakRef(history));
  return history;
};

export function clearHistory(client: Client | null, sessions?: string[]) {
  const history = sessions ? sessions.map(historyPrefix) : ['["session-history",'];
  clearScopeObjects(sourceScopeCache(client), history);
}

function timelineHistory(cache: ScopeCache, id: string) {
  return readScopeValue<TimelineHistory>(cache, narrativeKey(id));
}

export function narrativeItem(cache: ScopeCache, sessionId: string, id: string) {
  return readScopeValue<TimelineItem>(cache, itemKey(sessionId, id));
}

const narrativeViews = new WeakMap<TimelineHistory, TimelineNarrative>();
export function timelineNarrative(client: Client | null, id: string | null): TimelineNarrative {
  if (!id) return emptyNarrative;
  const cache = sourceScopeCache(client), layout = timelineHistory(cache, id);
  if (!layout) return emptyNarrative;
  const known = narrativeViews.get(layout);
  if (known) return known;
  const value = { items: layout.order.map(item => narrativeItem(cache, id, item)!), historyExcerptIds: layout.excerpts };
  narrativeViews.set(layout, value);
  return value;
}

export function installNarrativeItem(cache: ScopeCache, sessionId: string, item: TimelineItem) {
  const prior = timelineHistory(cache, sessionId);
  const key = itemKey(sessionId, item.id);
  const exists = cache.objects.has(key);
  updateScopeObjects(cache, [
    [key, item],
    [narrativeKey(sessionId), {
      windowed: prior?.windowed,
      order: exists && prior ? prior.order : [...(prior?.order ?? []), item.id],
      excerpts: prior?.excerpts?.includes(item.id) ? prior.excerpts.filter(id => id !== item.id) : prior?.excerpts,
    } satisfies TimelineHistory],
  ], [], undefined, true);
}

export function installNarrativeEvent(cache: ScopeCache, id: string, event: SessionEvent): void {
  if (event.type === "item") {
    const prior = narrativeItem(cache, id, event.item.id);
    installNarrativeItem(cache, id, prior ? mergeItem(prior, event.item) : event.item);
    return;
  }
  if (event.type !== "itemDelta") return;
  const layout = timelineHistory(cache, id);
  if (!layout || layout.excerpts?.includes(event.itemId)) return;
  const item = narrativeItem(cache, id, event.itemId);
  if (!item) return;
  const next = withDelta(item, event.delta);
  if (next === item) return;
  installNarrativeItem(cache, id, next);
}

function earlierMs(left?: number, right?: number): number | undefined {
  if (left == null) return right;
  if (right == null) return left;
  return Math.min(left, right);
}

function mergeItem(existing: TimelineItem, item: TimelineItem): TimelineItem {
  if (item.type !== "toolCall" || existing.type !== "toolCall") return item;
  return {
    ...item,
    startedAtMs: earlierMs(item.startedAtMs, existing.startedAtMs),
    finishedAtMs: earlierMs(item.finishedAtMs, existing.finishedAtMs),
  };
}

function withDelta(item: TimelineItem, delta: ItemDeltaOf): TimelineItem {
  if (delta.kind === "text") {
    if (item.type === "assistantMessage" || item.type === "reasoning") {
      return { ...item, text: item.text + delta.delta };
    }
    return item;
  }

  if (item.type !== "toolCall") return item;
  const terminal = delta.status === "ok" || delta.status === "error" || delta.status === "canceled";
  return {
    ...item,
    status: delta.status,
    // A status delta may carry a fuller detail (output so far, an exit code).
    // When it does not, the detail we already have is still the best we know.
    detail: delta.detail ?? item.detail,
    // Tool-result images arrive with the settling delta; an empty list means
    // "nothing new", never "clear".
    images: delta.images.length > 0 ? delta.images : item.images,
    finishedAtMs:
      item.finishedAtMs ?? (terminal && item.startedAtMs != null ? Date.now() : item.finishedAtMs),
  };
}

type ItemDeltaOf = Extract<SessionEvent, { type: "itemDelta" }>["delta"];

export function confirmedRoundEntry(
  cache: ScopeCache, sessionId: string, incoming: RoundSummary, keepOnTie = false,
  staged?: ReadonlyMap<string, RoundSummary>,
) {
  const key = historyKey(sessionId, "rounds", incoming.roundId);
  const prior = staged?.get(key) ?? cache.objects.get(key) as RoundSummary | undefined;
  const keep = prior && (prior.endedAtMs > incoming.endedAtMs ||
    keepOnTie && prior.endedAtMs === incoming.endedAtMs);
  return [key, keep ? prior : incoming] as const;
}

/** Install an initial, recovered, or earlier window with its rounds and cursor. */
export function confirmHistorySnapshot(
  cache: ScopeCache, id: string,
  snapshot: Pick<SessionSnapshot, "items" | "rounds" | "historyExcerptIds" | "historyWindowed" | "historyBefore">,
  before?: string,
) {
  const prior = timelineHistory(cache, id), windowed = Boolean(snapshot.historyWindowed);
  const earlier = before !== undefined;
  if (earlier && !windowed) throw new Error("此服务尚不支持历史窗口，请更新服务后重试。");
  const incoming = new Set(snapshot.items.map(item => item.id));
  const overlaps = !earlier && windowed && prior?.windowed && prior.order.some(item => incoming.has(item));
  const key = historyWindowKey(id);
  const query = !overlaps || !cache.pages?.has(key) ? {
    key, expectedCursor: before, nextCursor: snapshot.historyBefore ?? null,
  } : undefined;
  const rounds = new Map<string, RoundSummary>();
  const staged = !earlier && windowed ? rounds : undefined;
  for (const round of snapshot.rounds ?? []) {
    rounds.set(...confirmedRoundEntry(cache, id, round, earlier, staged));
  }
  const prefix = historyKindPrefix(id, "rounds");
  const removals = !windowed
    ? [...cache.objects.keys()].filter(objectKey => objectKey.startsWith(prefix) && !rounds.has(objectKey))
    : [];
  const puts: [string, unknown][] = [...rounds];
  const order = windowed ? [...(prior?.order ?? [])] : [];
  const known = new Set(prior?.order), excerpts = new Set(prior?.excerpts);
  const partial = new Set(snapshot.historyExcerptIds);
  let anchor = before;
  for (const item of earlier ? [...snapshot.items].reverse() : snapshot.items) {
    const key = itemKey(id, item.id), exists = known.has(item.id);
    const truncated = partial.has(item.id), wasExcerpt = excerpts.has(item.id);
    if (!windowed || !exists) {
      if (anchor === undefined) order.push(item.id);
      else order.splice(Math.max(order.indexOf(anchor), 0), 0, item.id);
    }
    if (!exists || !(earlier ? truncated || !wasExcerpt : truncated && !wasExcerpt)) {
      puts.push([key, item]);
      known.add(item.id);
      if (truncated) excerpts.add(item.id);
      else excerpts.delete(item.id);
    }
    if (earlier) anchor = item.id;
  }
  if (!windowed) for (const previous of prior?.order ?? []) {
    if (!incoming.has(previous)) removals.push(itemKey(id, previous));
  }
  puts.push([narrativeKey(id), {
    windowed: earlier ? prior?.windowed : windowed,
    order, excerpts: order.filter(item => excerpts.has(item)),
  } satisfies TimelineHistory]);
  updateScopeObjects(cache, puts, removals, query);
}

export function confirmLiveHistory(cache: ScopeCache, id: string, snapshot: SessionSnapshot): void {
  batchScopePublication(cache, () => {
    confirmHistorySnapshot(cache, id, snapshot);
    const pendingPermission = snapshot.pendingPermissions?.[0] ?? null;
    writeScopeValue<TimelineExecution>(cache, executionKey(id), {
      ...idleTimelineExecution,
      status: pendingPermission && !snapshot.summary.inputSummary ? "waiting" : snapshot.summary.status,
      pendingPermission,
    });
  });
}

export async function readEarlierHistory(client: Client, id: string, source: () => boolean) {
  const cache = sourceScopeCache(client), key = historyWindowKey(id);
  const before = scopeQueryCursor(cache, key);
  if (before === undefined) return;
  return readScopeQuery(cache, {
    prefix: historyPrefix(id), source, continuation: { key, expectedCursor: before },
    read: () => client.readScope<SessionSnapshot>("session.history", { sessionId: id, recentRounds: 10, beforeItemId: before }),
    confirm: page => {
      if (page.summary?.id !== id) throw new Error("目标机器没有返回所需会话的历史。");
      confirmHistorySnapshot(cache, id, page, before);
    },
  });
}
