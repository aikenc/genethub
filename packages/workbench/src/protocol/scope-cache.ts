import type { Target } from "./target";

export type ScopeObjects = ReadonlyMap<string, unknown>;

export function scopeQueryKey(scope: string, query: unknown): string {
  const ordered = new WeakMap<object, Record<string, unknown>>();
  return JSON.stringify([scope, query ?? null], (_, value: unknown) => {
    if (value === null || typeof value !== "object" || Array.isArray(value)) return value;
    const fields = value as Record<string, unknown>;
    const known = ordered.get(fields);
    if (known) return known;
    const sorted = Object.fromEntries(Object.keys(fields).sort().map(key => [key, fields[key]]));
    ordered.set(fields, sorted);
    return sorted;
  });
}

/** Local projections follow the source lifetime and are never wire members. */
export class ScopeCell<T> {
  constructor(public value: T) {}
}

type ScopeQueryState = {
  cursor?: string;
  revision?: number;
  read?: { version: string; keys: string[]; revision: number };
};

export interface ScopeCache {
  objects: ScopeObjects;
  instance?: string;
  version?: string;
  observed?: Map<string, { revision: number; at?: number }>;
  views?: Map<string, ScopeView>;
  readQueue?: Promise<void>;
  queries?: Map<string, ScopeQueryState>;
  queryClock?: number;
  queryEpochs?: Map<string, number>;
  listeners?: Set<() => void>;
  pendingPublication?: boolean;
}

export interface ScopeView {
  objectKey(wireKey: string): string;
  queryLocalRows: boolean;
  version: string | null;
  keys: Set<string>;
  privateKeys: Set<string>;
}

const scopeSelections = memoScopeProjection<{ rows: ScopeObjects; value(): unknown }>();

// Before a source has consumers, remember only the authenticated instance.
const sourceCaches = new WeakMap<object, string | ScopeCache>();
const emptySourceCache: ScopeCache = { objects: new Map() };

function acceptsScopeSeed(owner: ScopeCache, seed: ScopeCache): boolean {
  return matchesScopeInstance(owner, seed.instance) &&
    (owner.version === undefined || Number(seed.version) >= Number(owner.version));
}

export function matchesScopeInstance(cache: ScopeCache, instance?: string): boolean {
  return !cache.instance || !instance || cache.instance === instance;
}

/** Hydrate absent objects without overwriting a confirmed view in this source. */
export function seedScopeObjects(cache: ScopeCache, rows: Iterable<readonly [string, unknown]>): void {
  const draft = scopeObjectDraft(cache);
  for (const [key, value] of rows) {
    if (!draft.rows().has(key) && !(value instanceof ScopeCell)) draft.put(key, value);
  }
  cache.objects = draft.rows();
}

/** Canonical object storage shared by consumers attached to the same source. */
export function sourceScopeCache(source: object | null): ScopeCache {
  return linkScopeCache(source);
}

/** Invalidate admitted data before a new endpoint can start serving requests. */
export function identifySourceScopeCache(source: object, instance?: string): void {
  if (!instance) return;
  const owner = sourceCaches.get(source);
  if (typeof owner === "object") identifyScopeCache(owner, instance);
  else sourceCaches.set(source, instance);
}

export function clearSourceScopeCache(source: object): void {
  const owner = sourceCaches.get(source);
  if (typeof owner === "object") clearScopeCache(owner);
}

/** Adopt initial cache facts into one canonical cache for the source. */
export function linkScopeCache(source: object | null, cache?: ScopeCache): ScopeCache {
  if (!source) return cache ?? emptySourceCache;
  const current = sourceCaches.get(source);
  if (typeof current !== "object") {
    const owner: ScopeCache = cache && matchesScopeInstance(cache, current) ? cache : { objects: new Map() };
    owner.instance ??= current;
    sourceCaches.set(source, owner);
    return owner;
  }
  if (!cache || cache === current || !acceptsScopeSeed(current, cache)) return current;
  seedScopeObjects(current, cache.objects);
  if (cache.observed) current.observed ??= new Map(cache.observed);
  current.instance ??= cache.instance;
  current.version ??= cache.version;
  const acceptsReadReceipts = confirmedScopeReadKeys(current).next().done;
  for (const [key, seed] of cache.queries ?? []) {
    const installed = current.queries?.get(key);
    if (acceptsReadReceipts && seed.read) storeScopeQuery(current, key, { read: seed.read });
    if (seed.read && seed.revision === undefined && seed.cursor === undefined) continue;
    if (installed?.revision !== undefined) continue;
    advanceScopeQuery(current, key, installed?.cursor ?? seed.cursor ?? null);
  }
  if (cache.views) {
    const views = current.views ??= new Map();
    for (const [key, view] of cache.views) if (!views.has(key)) {
      views.set(key, { ...view, keys: new Set(view.keys), privateKeys: new Set(view.privateKeys) });
    }
  }
  return current;
}

export function scopeView(
  cache: ScopeCache, key: string, seed?: ScopeCache,
  privateKeys: Iterable<string> = ["layout", "error"],
  queryLocalRows = false, acceptsSeed?: (key: string) => boolean,
): ScopeView {
  const views = cache.views ??= new Map();
  let view = views.get(key);
  if (!view) {
    const initial = seed && acceptsScopeSeed(cache, seed) ? seed : undefined;
    const privateSet = new Set(privateKeys);
    const rows = [...(initial?.objects ?? [])].filter(([key, value]) =>
      acceptsSeed?.(key) !== false && !(value instanceof ScopeCell));
    const keys = new Set(rows.map(([key]) => key).filter(objectKey => !privateSet.has(objectKey)));
    const objectKey = (wireKey: string) => queryLocalRows || privateSet.has(wireKey)
      ? JSON.stringify(["scope-row", key, wireKey]) : wireKey;
    if (initial) seedScopeObjects(cache, rows.map(([key, value]) => [objectKey(key), value]));
    view = { objectKey, queryLocalRows, version: initial?.version ?? null, keys, privateKeys: privateSet };
    views.set(key, view);
  }
  return view;
}

/** Retire the wire view when its last consumer leaves. Confirmed history uses separate keys. */
export function releaseQueryLocalView(cache: ScopeCache, key: string, view: ScopeView): void {
  if (!view.queryLocalRows || cache.views?.get(key) !== view) return;
  cache.views.delete(key);
  scopeSelections.delete(view);
  const removals = [...view.keys, ...view.privateKeys].map(view.objectKey);
  updateScopeObjects(cache, [], removals);
}

/** Rebuild one wire object map without leaking scope-owned keys across views. */
export function scopeViewObjects(cache: ScopeCache, view: ScopeView): Map<string, unknown> {
  const objects = new Map<string, unknown>();
  const include = (key: string) => {
    const stored = view.objectKey(key);
    if (cache.objects.has(stored)) objects.set(key, cache.objects.get(stored));
  };
  view.keys.forEach(include);
  view.privateKeys.forEach(include);
  return objects;
}

/** Select from the canonical cache with a stable identity for React snapshots. */
export function selectScopeView(cache: ScopeCache, view: ScopeView, project: (rows: ScopeObjects) => unknown) {
  return scopeSelections.read(view, cache.objects, prior => {
    const rows = scopeViewObjects(cache, view);
    if (prior && rows.size === prior.rows.size &&
        [...rows].every(([key, value]) => prior.rows.has(key) && prior.rows.get(key) === value)) return prior;
    let selected: { value: unknown } | undefined;
    return { rows, value: () => (selected ??= { value: project(rows) }).value };
  }, view.keys);
}

export function subscribeScopeCache(cache: ScopeCache, listener: () => void): () => void {
  const listeners = cache.listeners ??= new Set();
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

/** Reuse a projection until its confirmed objects or view revision change. */
export function memoScopeProjection<T>() {
  const selections = new WeakMap<object, { objects: WeakRef<ScopeObjects>; revision: unknown; value: T }>();
  return {
    read(owner: object, objects: ScopeObjects, project: (prior?: T) => T, revision?: unknown): T {
      const prior = selections.get(owner);
      if (prior?.objects.deref() === objects && prior.revision === revision) return prior.value;
      const value = project(prior?.value);
      selections.set(owner, { objects: new WeakRef(objects), revision, value });
      return value;
    },
    delete: (owner: object) => selections.delete(owner),
  };
}

/** Serialize bounded history reads with the canonical per-source cache. */
export function serializeScopeRead<T>(cache: ScopeCache, read: () => Promise<T>): Promise<T> {
  const pending = (cache.readQueue ?? Promise.resolve()).then(read);
  cache.readQueue = pending.then(() => undefined, () => undefined);
  return pending;
}

export const historyPrefix = (sessionId: string) => `${JSON.stringify(["session-history", sessionId]).slice(0, -1)},`;

type SourceOwner = () => boolean | symbol | undefined;

export function scopeLifetimeFence(cache: ScopeCache, prefix: string, owner?: SourceOwner): () => boolean {
  const epoch = scopeQueryEpoch(cache, prefix), bound = owner?.();
  return () => bound !== false && owner?.() === bound && scopeQueryEpoch(cache, prefix) === epoch;
}

/** Capture the owner, authenticated instance and query lifetime before starting work. */
export function scopeReadFence(
  cache: ScopeCache, prefix: string, authenticatedInstance?: string, owner?: SourceOwner,
): () => boolean {
  const instance = cache.instance, current = scopeLifetimeFence(cache, prefix, owner);
  const compatible = matchesScopeInstance(cache, authenticatedInstance);
  return () => compatible && current() &&
    (cache.instance === instance || (instance === undefined && cache.instance === authenticatedInstance));
}

/** A synchronous publication may retire the source before subscribe returns. */
export function retainScopeObservation(current: () => boolean, subscribe: () => () => void) {
  if (!current()) return;
  const stop = subscribe();
  if (current()) return stop;
  stop();
}

/** Back off a recoverable source until its next confirmed result. */
export function retryScopeSource(resume: () => void, initialDelay = 250, maximumDelay = 5_000) {
  let delay = initialDelay;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const cancel = () => { clearTimeout(timer); timer = undefined; };
  const resetBackoff = () => { delay = initialDelay; };
  return {
    cancel,
    resetBackoff,
    pending: () => timer !== undefined,
    confirmed() { resetBackoff(); cancel(); },
    schedule(after = delay) {
      if (timer !== undefined) return;
      timer = setTimeout(() => { timer = undefined; resume(); }, after);
      delay = Math.min(maximumDelay, delay * 2);
    },
  };
}

/** A newer interactive read supersedes the previous request for the same object. */
export function beginScopeRead(cache: ScopeCache, key: string, authenticatedInstance?: string, owner?: SourceOwner) {
  invalidateScopeReads(cache, key);
  return scopeReadFence(cache, key, authenticatedInstance, owner);
}

/** Admit a page only while its source and query still match the read. */
export function readScopeQuery<T, R>(
  cache: ScopeCache, query: {
    prefix: string;
    source: SourceOwner;
    continuation?: CursorExpectation;
    read(): Promise<T>;
    keyOf?(value: T): string | null | undefined;
    confirm(value: T, version: string | undefined): R | null;
    attempts?: number;
  },
): Promise<R | null> {
  const { continuation } = query;
  // Authentication can complete while queued. Bind the instance before sending.
  const queued = scopeLifetimeFence(cache, query.prefix, query.source);
  const cursorCurrent = () => !continuation || matchesScopeCursor(cache, continuation);
  if (!queued() || !cursorCurrent()) return Promise.resolve(null);
  return serializeScopeRead(cache, async () => {
    if (!queued()) return null;
    // An active directory read may retry a scoped refresh in the same source.
    const sameSource = scopeReadFence(cache, "", undefined, query.source);
    const canRead = () => sameSource() && cursorCurrent();
    for (let attempt = 0; attempt < (query.attempts ?? 1); attempt++) {
      const version = cache.version;
      const currentAttempt = scopeLifetimeFence(cache, query.prefix);
      if (!canRead()) return null;
      // Some queries only reveal their key in the reply.
      const startedAt = cache.queryClock ?? 0;
      let outcome: { value: T } | { error: unknown };
      try { outcome = { value: await query.read() }; }
      catch (error) { outcome = { error }; }
      if (!canRead()) return null;
      if (!currentAttempt()) continue;
      if ("error" in outcome) throw outcome.error;
      const { value } = outcome;
      const key = query.keyOf ? query.keyOf(value) : continuation?.key;
      if (key === null) return null;
      if (key !== undefined && (cache.queries?.get(key)?.revision ?? 0) > startedAt) continue;
      const confirmed = query.confirm(value, version);
      if (confirmed !== null) return sameSource() && currentAttempt() ? confirmed : null;
    }
    return null;
  });
}

/** Advance opaque query continuations without permitting a cycle. */
export async function* readPages<Page extends { nextCursor?: string | null }>(
  read: (cursor: string | null) => Promise<Page | undefined>, stopAtRepeated = false,
  cursor: string | null = null,
) {
  const visited = new Set(cursor ? [cursor] : []);
  do {
    const page = await read(cursor);
    if (page === undefined) return;
    yield page;
    cursor = page.nextCursor ?? null;
    if (!cursor) break;
    if (visited.has(cursor)) {
      if (stopAtRepeated) return;
      throw new Error("会话分页游标未推进。");
    }
    visited.add(cursor);
  } while (true);
}

export function scopeQueryCursor(cache: ScopeCache, key: string): string | undefined {
  return cache.queries?.get(key)?.cursor;
}

function scopeQueryEpoch(cache: ScopeCache, prefix: string): string {
  let scoped = 0;
  for (const [owner, epoch] of cache.queryEpochs ?? []) {
    if (owner && prefix.startsWith(owner)) scoped += epoch;
  }
  return `${cache.queryEpochs?.get("") ?? 0}:${scoped}`;
}

export function scopeQueryRevision(cache: ScopeCache, key: string, prefix?: string): string {
  const epoch = scopeQueryEpoch(cache, prefix ?? "");
  return `${epoch}:${cache.queries?.get(key)?.revision ?? 0}`;
}

function storeScopeQuery(cache: ScopeCache, key: string, update: ScopeQueryState): void {
  const queries = cache.queries ??= new Map();
  queries.set(key, { ...queries.get(key), ...update });
}

export function advanceScopeQuery(cache: ScopeCache, key: string, cursor = scopeQueryCursor(cache, key) ?? null): void {
  const revision = (cache.queryClock ?? 0) + 1;
  cache.queryClock = revision;
  storeScopeQuery(cache, key, { cursor: cursor ?? undefined, revision });
}

export function invalidateScopeReads(cache: ScopeCache, prefix?: string): void {
  const epochs = cache.queryEpochs ??= new Map();
  const owner = prefix ?? "";
  epochs.set(owner, (epochs.get(owner) ?? 0) + 1);
  if (prefix === undefined) for (const key of epochs.keys()) if (key) epochs.delete(key);
}

export function clearScopeQueryState(cache: ScopeCache, match?: string | readonly string[]): boolean {
  const prefixes = typeof match === "string" ? [match] : match;
  for (const prefix of prefixes ?? [undefined]) invalidateScopeReads(cache, prefix);
  const queries = cache.queries;
  if (!queries) return false;
  let changed = false;
  for (const [key, { read, cursor }] of queries) {
    if (prefixes && !prefixes.some(prefix => key.startsWith(prefix))) continue;
    changed ||= cursor !== undefined;
    if (read) queries.set(key, { read });
    else queries.delete(key);
  }
  if (changed) cache.queryClock = (cache.queryClock ?? 0) + 1;
  return changed;
}

export function notifyScopeCache(cache: ScopeCache): void {
  if (cache.pendingPublication !== undefined) {
    cache.pendingPublication = true;
    return;
  }
  for (const listener of cache.listeners ?? []) listener();
}

/** Publish rows and their derived view at the same synchronous boundary. */
export function batchScopePublication<T>(cache: ScopeCache, install: () => T): T {
  if (cache.pendingPublication !== undefined) return install();
  cache.pendingPublication = false;
  try {
    return install();
  } finally {
    const changed = cache.pendingPublication;
    cache.pendingPublication = undefined;
    if (changed) notifyScopeCache(cache);
  }
}

function scopeObjectDraft(cache: ScopeCache) {
  let edited: Map<string, unknown> | undefined;
  const rows = () => edited ?? cache.objects;
  const edit = () => edited ??= new Map(cache.objects);
  return {
    rows,
    remove(key: string) {
      if (rows().has(key)) edit().delete(key);
    },
    put(key: string, value: unknown, force = false) {
      const current = rows();
      if (force || !current.has(key) || current.get(key) !== value) edit().set(key, value);
    },
    install(metadataChanged = false) {
      if (edited) cache.objects = edited;
      if (edited || metadataChanged) notifyScopeCache(cache);
      return edited !== undefined;
    },
  };
}

type ScopeObjectDraft = ReturnType<typeof scopeObjectDraft>;

export function scopeCellValue<T>(cache: ScopeCache, key: string): T | undefined {
  const cell = cache.objects.get(key);
  return cell instanceof ScopeCell ? cell.value as T : undefined;
}

/** Publish a finite result or failure only to its source, while still observing retired failures. */
export async function settleScopeRead<T>(
  admitted: () => boolean, load: () => Promise<T>, confirm?: (value: T) => void,
  onError?: (error: unknown) => void, prepareError?: (error: unknown) => unknown,
): Promise<T | undefined> {
  try {
    const value = await load();
    if (!admitted()) return;
    confirm?.(value);
    return admitted() ? value : undefined;
  } catch (error) {
    const failure = prepareError ? prepareError(error) : error;
    if (!admitted()) return;
    if (!onError) throw failure;
    onError(failure);
  }
}

/** Admit the latest temporary result for a source, including errors. */
export function refreshScopeCell<T>(
  cache: ScopeCache, key: string, instance: string | undefined,
  load: () => Promise<T>, wanted: () => boolean, onError?: (error: unknown) => void,
  select: (value: T) => unknown = value => value,
): Promise<T | undefined> {
  return settleScopeRead(beginScopeRead(cache, key, instance, wanted), load,
    value => updateScopeCell(cache, key, select(value)), onError);
}

/** Replace a live projection without copying unrelated source objects on each delta. */
export function updateScopeCell<T>(cache: ScopeCache, key: string, value: T): void {
  const cell = cache.objects.get(key) as ScopeCell<T> | undefined;
  if (!cell) updateScopeObjects(cache, [[key, new ScopeCell(value)]], []);
  else if (cell.value !== value) {
    cell.value = value;
    notifyScopeCache(cache);
  }
}

/** Apply non-sync object writes through the canonical source cache. */
export function updateScopeObjects(
  cache: ScopeCache, puts: Iterable<readonly [string, unknown]>, removals: Iterable<string>,
  query?: QueryContinuation,
): boolean {
  if (query && !matchesScopeCursor(cache, query)) return false;
  const draft = scopeObjectDraft(cache);
  for (const key of removals) {
    cache.observed?.delete(key);
    draft.remove(key);
  }
  for (const [key, value] of puts) draft.put(key, value);
  return draft.install(query && publishScopeCursor(cache, query, query.nextCursor, true));
}

/** Clear source objects and their query state in one confirmation. */
export function clearScopeObjects(cache: ScopeCache, prefixes: readonly string[]): void {
  if (!prefixes.length) return;
  const cursorChanged = clearScopeQueryState(cache, prefixes);
  const removals = [...cache.objects.keys()].filter(key =>
    prefixes.some(prefix => key.startsWith(prefix)));
  if (!updateScopeObjects(cache, [], removals) && cursorChanged) notifyScopeCache(cache);
}

export function identifyScopeCache(cache: ScopeCache, instance?: string): boolean {
  if (!instance || cache.instance === instance) return false;
  const replaced = cache.instance !== undefined;
  cache.instance = instance;
  if (replaced) clearScopeCache(cache);
  return replaced;
}

function clearScopeCache(cache: ScopeCache): void {
  cache.version = cache.observed = cache.queries = undefined;
  // Reads from the new daemon do not wait on the retired queue.
  cache.readQueue = undefined;
  invalidateScopeReads(cache);
  for (const view of cache.views?.values() ?? []) {
    view.version = null;
    view.keys.clear();
    scopeSelections.delete(view);
  }
  cache.objects = new Map();
  notifyScopeCache(cache);
}

type RowSource = "watch" | "page" | number;

function hasNewerObservation(cache: ScopeCache, key: string, revision: number, replaceAtSameRevision = false): boolean {
  const observed = cache.observed?.get(key);
  return observed !== undefined && (observed.revision > revision ||
    observed.revision === revision && observed.at !== undefined && !replaceAtSameRevision);
}

/** Publish a confirmed object to the same cache from a watch, finite read, or point read. */
export function reconcileScopeObject(
  cache: ScopeCache, key: string, revision: number, incoming?: unknown,
  source: RowSource = "watch", objects = cache.objects,
) {
  if (hasNewerObservation(cache, key, revision, source === "watch") && objects.has(key)) {
    return objects.get(key);
  }
  if (incoming !== undefined && (typeof source === "number" || revision > Number(cache.version ?? 0))) {
    (cache.observed ??= new Map()).set(key, { revision, ...(typeof source === "number" ? { at: source } : {}) });
  } else cache.observed?.delete(key);
  return incoming;
}

/** Apply admitted rows to the pending cache without notifying readers mid-install. */
function stageScopeRows(
  cache: ScopeCache, draft: ScopeObjectDraft, rows: Iterable<readonly [string, unknown]>,
  evidence: { revision: number; source: RowSource; before?: ScopeObjects; view?: ScopeView },
): void {
  const { revision, source, before, view } = evidence;
  for (const [raw, incoming] of rows) {
    const key = view?.objectKey(raw) ?? raw;
    const objects = draft.rows();
    if (before && (before.has(key) !== objects.has(key) || before.get(key) !== objects.get(key))) continue;
    const value = before || view?.privateKeys.has(raw) ? incoming
      : reconcileScopeObject(cache, key, revision, incoming, source, objects);
    draft.put(key, value, !view && typeof source === "number" || before !== undefined);
  }
}

/** Install a point-confirmed object only while its source and scope revision are current. */
export function confirmScopeObject(
  cache: ScopeCache, key: string, revision: number, incoming: unknown, instance?: string,
): boolean {
  if (instance !== undefined && cache.instance !== instance) return false;
  if (revision < Number(cache.version ?? 0)) return false;
  if (hasNewerObservation(cache, key, revision)) return false;
  confirmScopeReadBatch(cache, [{ key, page: {
    revision, rows: [[key, incoming]], observedAt: Date.now(),
  } }]);
  return true;
}

/** Return a reusable query result only while all of its confirmed objects remain available. */
export function reusableScopeRead(cache: ScopeCache, key: string) {
  const read = cache.queries?.get(key)?.read;
  return read?.keys.every(objectKey => cache.objects.has(objectKey) &&
    (cache.observed?.get(objectKey)?.revision ?? 0) <= read.revision) ? read : undefined;
}

/** Previously opened finite queries, including those whose rows need repair. */
export function* confirmedScopeReadKeys(cache: ScopeCache) {
  for (const [key, { read }] of cache.queries ?? []) if (read) yield key;
}

type CursorExpectation = { key: string; expectedCursor?: string | null };
type QueryContinuation = CursorExpectation & { nextCursor: string | null };

function matchesScopeCursor(cache: ScopeCache, query: CursorExpectation): boolean {
  return query.expectedCursor === undefined ||
    (scopeQueryCursor(cache, query.key) ?? null) === query.expectedCursor;
}

function publishScopeCursor(cache: ScopeCache, query: CursorExpectation, next: string | null, advance = false): boolean {
  const changed = (scopeQueryCursor(cache, query.key) ?? null) !== next;
  if (advance || changed) advanceScopeQuery(cache, query.key, next);
  return changed;
}

/** Confirm point reads or related query pages before notifying canonical-cache subscribers. */
export function confirmScopeReadBatch<T>(
  cache: ScopeCache,
  entries: readonly { key: string; page: {
    revision: number; etag?: string; requestedEtag?: string; notModified?: boolean; observedAt?: number;
    rows?: readonly (readonly [string, T])[];
    before?: ReadonlyMap<string, unknown>;
  } }[],
  fence?: {
    version: string | undefined;
    minimumRevision?: number;
    query?: QueryContinuation;
  },
) {
  if (fence && cache.version !== fence.version) return null;
  const minimumRevision = fence?.minimumRevision;
  if (minimumRevision !== undefined && entries.some(({ page }) => page.revision < minimumRevision)) return null;
  const query = fence?.query;
  if (query && !matchesScopeCursor(cache, query)) return null;
  const prepared = entries.map(({ key, page }) => {
    if (!page.notModified) return { key, page, keys: (page.rows ?? []).map(([key]) => key) };
    const known = reusableScopeRead(cache, key);
    if (!known || known.version !== page.requestedEtag || known.version !== page.etag) {
      throw new Error("会话页缺少已确认的缓存。");
    }
    return { key, page, keys: known.keys };
  });
  const draft = scopeObjectDraft(cache);
  for (const { key, page, keys } of prepared) {
    if (!page.notModified) stageScopeRows(cache, draft, page.rows ?? [],
      { revision: page.revision, source: page.observedAt ?? "page", before: page.before },
    );
    if (page.etag) storeScopeQuery(cache, key, { read: { version: page.etag, revision: page.revision, keys } });
  }
  const cursorChanged = query && publishScopeCursor(cache, query, query.nextCursor, true);
  const objects = draft.rows();
  const confirmed = prepared.map(({ page, keys }) => {
    const visible = page.before ? keys.filter(key => objects.has(key)) : keys;
    return visible.map(key => objects.get(key) as T);
  });
  draft.install(cursorChanged);
  return confirmed;
}

/** Read related point objects and install only rows unchanged since the read began. */
export function readScopePointObjects<T>(
  cache: ScopeCache, prefix: string, source: () => boolean,
  prepare: () => { keys: string[]; read: () => Promise<T[]>; validate?(values: T[]): void },
): Promise<T[] | null> {
  return readScopeQuery(cache, {
    prefix, source,
    read: async () => {
      const { keys, read, validate } = prepare();
      if (!keys.length) return null;
      const before = cache.objects;
      const values = await read();
      validate?.(values);
      return { before, rows: keys.map((key, index) => [key, values[index]!] as const) };
    },
    confirm: result => {
      if (!result) return [];
      const [confirmed] = confirmScopeReadBatch(cache, [{ key: "scope.point-read", page: {
        revision: 0, ...result,
      } }])!;
      return confirmed?.length === result.rows.length ? confirmed : null;
    },
  });
}

type ViewCursor = CursorExpectation & { objectKey: string };

/** Confirm one watched view and reconcile its membership with other live views. */
export function confirmScopeView(
  cache: ScopeCache, view: ScopeView, confirmed: ScopeObjects, version: string,
  queryCursor?: ViewCursor,
): void {
  const revision = Number(version);
  const draft = scopeObjectDraft(cache);
  const membershipChanged = reconcileViewMembers(cache, view, confirmed, draft, revision);
  for (const key of view.privateKeys) if (!confirmed.has(key)) draft.remove(view.objectKey(key));
  stageScopeRows(cache, draft, confirmed, { revision, source: "watch", view });
  view.version = version;
  const versionChanged = queryCursor !== undefined && cache.version !== version;
  let cursorChanged = false;
  if (queryCursor) {
    cache.version = version;
    const incoming = confirmed.get(queryCursor.objectKey);
    if (matchesScopeCursor(cache, queryCursor)) cursorChanged = publishScopeCursor(cache, queryCursor, typeof incoming === "string" ? incoming : null);
  }
  draft.install(membershipChanged || cursorChanged || versionChanged);
}

function reconcileViewMembers(
  cache: ScopeCache, view: ScopeView, confirmed: ScopeObjects, draft: ScopeObjectDraft, revision: number,
): boolean {
  const keys = new Set([...confirmed.keys()].filter(key => !view.privateKeys.has(key)));
  let removed = false;
  for (const key of view.keys) {
    if (keys.has(key)) continue;
    const stored = view.objectKey(key);
    const retained = reconcileScopeObject(cache, stored, revision);
    if (retained !== undefined) {
      keys.add(key);
      continue;
    }
    removed = true;
    const shared = [...(cache.views?.values() ?? [])].some(other =>
      other !== view && other.keys.has(key) && other.objectKey(key) === stored);
    if (!shared) draft.remove(stored);
  }
  const changed = removed || keys.size !== view.keys.size;
  view.keys = keys;
  return changed;
}

export function cachedRecovery(objects: ScopeObjects, accepts?: (key: string) => boolean) {
  const known = Object.create(null) as Record<string, string>;
  const encoder = new TextEncoder();
  let retained = 0;
  for (const [key, value] of objects) {
    if (retained === 16_096) break;
    const version = (value as { version?: unknown } | null)?.version;
    if (accepts?.(key) !== false && typeof version === "string" && /^[0-9a-f]{64}(?::[01])?$/.test(version) &&
        encoder.encode(key).length <= 900) {
      known[key] = version;
      retained++;
    }
  }
  return {
    known,
    *rows() {
      for (const row of objects) if (Object.hasOwn(known, row[0])) yield row;
    },
  };
}

const DB = "genehub-directory-v1", STORE = "sources", CLEAR_KEY = "genehub.directory.cleared";
const MAX_BYTES = 8 * 1024 * 1024, MAX_SOURCES = 16;
let opened: Promise<IDBDatabase | null> | undefined;
let epoch = 0;
const invalidated = new Map<string, number>();
const listeners = new Set<() => void>();
type ScopeWrite = { pending: boolean; persist(): Promise<void> };
const scopeWrites = new Map<string, ScopeWrite>();
let scopeWriteTimer: ReturnType<typeof setTimeout> | undefined;

export function scopeCacheKey(owner: string, target: Target): string | null {
  return owner && target.deviceHandle && target.fingerprint
    ? JSON.stringify([owner, target.deviceHandle, target.fingerprint]) : null;
}
export const scopeCacheEpoch = () => epoch;
export function onScopeCachesCleared(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}
function clearReaders() {
  epoch++;
  scopeWrites.clear();
  clearTimeout(scopeWriteTimer);
  scopeWriteTimer = undefined;
  for (const listener of listeners) try { listener(); } catch { /* Notify all observers. */ }
}
if (typeof window !== "undefined") {
  window.addEventListener("storage", event => { if (event.key === CLEAR_KEY) clearReaders(); });
}

function database(): Promise<IDBDatabase | null> {
  return opened ??= new Promise(resolve => {
    try {
      if (!globalThis.indexedDB) { resolve(null); return; }
      const request = indexedDB.open(DB, 2);
      request.onupgradeneeded = () => {
        const store = request.result.objectStoreNames.contains(STORE)
          ? request.transaction!.objectStore(STORE)
          : request.result.createObjectStore(STORE, { keyPath: "key" });
        if (!store.indexNames.contains("savedAt")) store.createIndex("savedAt", "savedAt");
      };
      request.onerror = request.onblocked = () => resolve(null);
      request.onsuccess = () => {
        const database = request.result;
        database.onversionchange = () => { database.close(); opened = undefined; };
        resolve(database);
      };
    } catch { resolve(null); }
  });
}

async function transaction<T>(
  mode: IDBTransactionMode, apply: (store: IDBObjectStore) => IDBRequest<T>,
): Promise<T | null> {
  const db = await database();
  if (!db) return null;
  return new Promise(resolve => {
    try {
      const pending = db.transaction(STORE, mode);
      const result = apply(pending.objectStore(STORE));
      pending.oncomplete = () => resolve(result.result);
      pending.onerror = pending.onabort = () => resolve(null);
    } catch { resolve(null); }
  });
}

function scopeCurrent(key: string, before = epoch): () => boolean {
  const generation = invalidated.get(key);
  return () => before === epoch && invalidated.get(key) === generation;
}

async function checksum(value: unknown): Promise<string | null> {
  try {
    const bytes = new TextEncoder().encode(JSON.stringify(value));
    if (bytes.byteLength > MAX_BYTES || !globalThis.crypto?.subtle) return null;
    const hash = await crypto.subtle.digest("SHA-256", bytes);
    return [...new Uint8Array(hash)].map(byte => byte.toString(16).padStart(2, "0")).join("");
  } catch { return null; }
}

interface StoredScope<T> { key: string; version: 2; savedAt: number; checksum: string; row: T; }

export async function restoreScope<T>(key: string | null, valid: (row: T) => boolean): Promise<T | null> {
  if (!key) return null;
  const current = scopeCurrent(key);
  const saved = await transaction<StoredScope<T> | undefined>("readonly", store => store.get(key));
  if (!current() || !saved || saved.version !== 2 || saved.key !== key ||
      Date.now() - saved.savedAt > 30 * 86400_000 || !valid(saved.row)) return null;
  const hash = await checksum(saved.row);
  return current() && hash && hash === saved.checksum ? saved.row : null;
}

async function persistScope<T>(
  key: string, row: T, trim: (row: T) => T | null, current: () => boolean,
): Promise<void> {
  if (!globalThis.crypto?.subtle) return;
  let hash = await checksum(row);
  while (current() && !hash) {
    const smaller = trim(row);
    if (smaller === null) return;
    row = smaller;
    hash = await checksum(row);
  }
  if (!hash || !current()) return;
  await transaction("readwrite", store => {
    if (!current()) throw new Error("scope changed");
    const saved: StoredScope<T> = { key, version: 2, savedAt: Date.now(), checksum: hash!, row };
    let count = 0;
    // Keep only the newest keys without deserializing unrelated sources.
    const put = store.put(saved);
    const ordered = store.index("savedAt").openKeyCursor(null, "prev");
    ordered.onsuccess = () => {
      const item = ordered.result;
      if (!item) return;
      if (++count > MAX_SOURCES) store.delete(item.primaryKey);
      item.continue();
    };
    return put;
  });
}

/** Coalesce snapshot writes by source; callers supply only their bounded view. */
export function scheduleScopePersistence<T>(
  key: string | null, before: number, row: T, trim: (row: T) => T | null,
): void {
  if (!key || before !== epoch) return;
  const write: ScopeWrite = {
    pending: true,
    persist: () => persistScope(key, row, trim, () => scopeWrites.get(key) === write),
  };
  scopeWrites.set(key, write);
  if (scopeWriteTimer) return;
  scopeWriteTimer = setTimeout(() => {
    scopeWriteTimer = undefined;
    for (const [key, write] of scopeWrites) {
      if (!write.pending) continue;
      write.pending = false;
      const release = () => {
        if (scopeWrites.get(key) === write) scopeWrites.delete(key);
      };
      void write.persist().then(release, release);
    }
  }, 300);
}

export async function forgetScope(key: string | null): Promise<void> {
  if (!key) return;
  scopeWrites.delete(key);
  invalidated.set(key, (invalidated.get(key) ?? 0) + 1);
  await transaction("readwrite", store => store.delete(key));
}

export async function clearDirectoryCaches(): Promise<void> {
  clearReaders();
  try { localStorage.setItem(CLEAR_KEY, `${Date.now()}:${Math.random()}`); } catch { /* Local cache still clears. */ }
  await transaction("readwrite", store => store.clear());
}
