import type { Target } from "./target";

export type ScopeObjects = ReadonlyMap<string, unknown>;
type Query = { cursor?: string; stamp?: number; receipt?: { version: string; keys: string[]; revision: number } };
type Owner = () => boolean | symbol | undefined;
type Cursor = { key: string; expectedCursor?: string | null };
type Continuation = Cursor & { nextCursor: string | null };
type Observation = { revision: number; at?: number };

export interface ScopeCache {
  objects: ScopeObjects;
  instance?: string;
  version?: string;
  observed?: Map<string, Observation>;
  listeners?: Set<() => void>;
  pendingPublication?: boolean;
  queue?: Promise<void>;
  epochs?: Map<string, number>;
  clock?: number;
  pages?: Map<string, Query>;
}

const sources = new WeakMap<object, ScopeCache>();
const empty: ScopeCache = { objects: new Map() };
export function sourceScopeCache(source: object | null, seed?: ScopeCache): ScopeCache {
  if (!source) return empty;
  const cache = sources.get(source);
  if (!cache) {
    const initial = seed ?? { objects: new Map() };
    sources.set(source, initial);
    return initial;
  }
  if (seed && seed !== cache && compatible(cache, seed.instance) && Number(seed.version ?? 0) >= Number(cache.version ?? 0)) {
    seedScopeObjects(cache, seed.objects);
  }
  return cache;
}

export const compatible = (cache: ScopeCache, instance?: string) =>
  !cache.instance || !instance || cache.instance === instance;

export function identifySourceScopeCache(source: object, instance?: string): void {
  const cache = sourceScopeCache(source);
  if (!instance || instance === cache.instance) return;
  const replaced = cache.instance !== undefined;
  cache.instance = instance;
  if (replaced) clearSourceScopeCache(source);
}

export function clearSourceScopeCache(source: object): void {
  const cache = sources.get(source);
  if (!cache) return;
  retireScopeReads(cache);
  cache.version = cache.observed = cache.pages = cache.queue = undefined;
  cache.objects = new Map();
  notifyScopeCache(cache);
}

export function subscribeScopeCache(cache: ScopeCache, listener: () => void): () => void {
  const listeners = cache.listeners ??= new Set();
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

export function notifyScopeCache(cache: ScopeCache): void {
  if (cache.pendingPublication !== undefined) cache.pendingPublication = true;
  else for (const listener of cache.listeners ?? []) listener();
}

export function batchScopePublication<T>(cache: ScopeCache, install: () => T): T {
  if (cache.pendingPublication !== undefined) return install();
  cache.pendingPublication = false;
  try { return install(); }
  finally {
    const changed = cache.pendingPublication;
    cache.pendingPublication = undefined;
    if (changed) notifyScopeCache(cache);
  }
}

export function seedScopeObjects(cache: ScopeCache, rows: Iterable<readonly [string, unknown]>) {
  const seeded = new Map(cache.objects);
  for (const [key, value] of rows) if (!seeded.has(key) && !key.startsWith("ui.") && !key.startsWith('["session-history",')) {
    seeded.set(key, value);
  }
  if (seeded.size !== cache.objects.size) cache.objects = seeded;
}

export const scopeQueryCursor = (cache: ScopeCache, key: string) => cache.pages?.get(key)?.cursor;
const currentCursor = (cache: ScopeCache, { key, expectedCursor }: Cursor) =>
  expectedCursor === undefined || expectedCursor === (scopeQueryCursor(cache, key) ?? null);

function installCursor(cache: ScopeCache, { key, nextCursor }: Continuation) {
  const pages = cache.pages ??= new Map(), prior = pages.get(key);
  const stamp = cache.clock = (cache.clock ?? 0) + 1;
  pages.set(key, { ...prior, cursor: nextCursor ?? undefined, stamp });
  return nextCursor !== (prior?.cursor ?? null);
}

export function retireScopeReads(cache: ScopeCache, prefix = "") {
  const epochs = cache.epochs ??= new Map();
  epochs.set(prefix, (epochs.get(prefix) ?? 0) + 1);
  if (!prefix) for (const key of epochs.keys()) if (key) epochs.delete(key);
}

export function scopeReadFence(cache: ScopeCache, prefix: string, instance?: string, owner?: Owner) {
  const generation = () => [...(cache.epochs ?? [])].reduce((sum, [key, epoch]) =>
    prefix.startsWith(key) ? sum + (key ? epoch : 0) : sum, 0);
  const root = cache.epochs?.get(""), stamp = generation(), bound = owner?.();
  const valid = compatible(cache, instance);
  return () => valid && compatible(cache, instance) && bound !== false &&
    owner?.() === bound && cache.epochs?.get("") === root && generation() === stamp;
}

export function beginScopeRead(cache: ScopeCache, key: string, instance?: string, owner?: Owner) {
  retireScopeReads(cache, key);
  return scopeReadFence(cache, key, instance, owner);
}

/** Queue finite reads within a source. A replacement source can start immediately. */
export function readScopeQuery<T, R>(cache: ScopeCache, query: {
  prefix: string; source: Owner; continuation?: Cursor; read(): Promise<T>;
  keyOf?(value: T): string | null | undefined;
  confirm(value: T, version: string | undefined): R | null; attempts?: number;
}): Promise<R | null> {
  const queued = scopeReadFence(cache, query.prefix, undefined, query.source);
  if (!queued() || query.continuation && !currentCursor(cache, query.continuation)) return Promise.resolve(null);
  const pending = (cache.queue ?? Promise.resolve()).then(async () => {
    if (!queued()) return null;
    const sameSource = scopeReadFence(cache, "", cache.instance, query.source);
    const admitted = () => sameSource() && (!query.continuation || currentCursor(cache, query.continuation));
    for (let i = 0; i < (query.attempts ?? 1) && admitted(); i++) {
      const current = scopeReadFence(cache, query.prefix), version = cache.version, stamp = cache.clock ?? 0;
      let value: T;
      try { value = await query.read(); }
      catch (error) {
        if (!admitted()) return null;
        if (!current()) continue;
        throw error;
      }
      if (!admitted()) return null;
      if (!current()) continue;
      const key = query.keyOf ? query.keyOf(value) : query.continuation?.key;
      if (key === null) return null;
      if (key && (cache.pages?.get(key)?.stamp ?? 0) > stamp) continue;
      const result = query.confirm(value, version);
      if (result !== null) return sameSource() && current() ? result : null;
    }
    return null;
  });
  cache.queue = pending.then(() => {}, () => {});
  return pending;
}

/** Atomically publish confirmed rows. Local live rows share the table without copying it on every delta. */
export function updateScopeObjects(cache: ScopeCache, puts: Iterable<readonly [string, unknown]>,
  removals: Iterable<string> = [], query?: Continuation, local = false, metadataChanged = false,
): boolean {
  if (query && !currentCursor(cache, query)) return false;
  const before = cache.objects;
  let changed: Map<string, unknown> | undefined;
  const edit = () => changed ??= local ? before as Map<string, unknown> : new Map(before);
  for (const key of removals) {
    cache.observed?.delete(key);
    if ((changed ?? before).has(key)) edit().delete(key);
  }
  for (const [key, value] of puts) {
    const rows = changed ?? before;
    if (!rows.has(key) || rows.get(key) !== value) edit().set(key, value);
  }
  if (changed) cache.objects = changed;
  const cursorChanged = query && installCursor(cache, query);
  if (changed || cursorChanged || metadataChanged) notifyScopeCache(cache);
  return true;
}

export function clearScopeObjects(cache: ScopeCache, prefixes: readonly string[]) {
  const matches = (key: string) => prefixes.some(prefix => key.startsWith(prefix));
  for (const prefix of prefixes) retireScopeReads(cache, prefix);
  let cursorChanged = false;
  for (const [key, query] of cache.pages ?? []) if (matches(key)) {
    cursorChanged ||= query.cursor !== undefined;
    cache.pages!.delete(key);
  }
  if (cursorChanged) cache.clock = (cache.clock ?? 0) + 1;
  updateScopeObjects(cache, [], [...cache.objects.keys()].filter(matches), undefined, false, cursorChanged);
}

function newer(cache: ScopeCache, key: string, revision: number, watch = false) {
  const seen = cache.observed?.get(key);
  return seen && (seen.revision > revision || !watch && seen.revision === revision && seen.at !== undefined);
}

export function confirmScopeOps(cache: ScopeCache, rows: Iterable<readonly [string, unknown]>,
  revision: number, source: "watch" | "page" | number, removals: Iterable<string> = [], query?: Continuation,
  metadataChanged = false,
) {
  const accepted = new Map<string, unknown>(), removed: string[] = [];
  for (const key of removals) if (!newer(cache, key, revision, source === "watch")) removed.push(key);
  for (const [key, value] of rows) {
    if (cache.objects.has(key) && newer(cache, key, revision, source === "watch")) continue;
    if (typeof source === "number" || revision > Number(cache.version ?? 0)) {
      (cache.observed ??= new Map()).set(key, { revision, at: typeof source === "number" ? source : undefined });
    } else cache.observed?.delete(key);
    accepted.set(key, value);
  }
  return updateScopeObjects(cache, accepted, removed, query, false, metadataChanged);
}

export function reusableScopeRead(cache: ScopeCache, key: string) {
  const receipt = cache.pages?.get(key)?.receipt;
  return receipt?.keys.every(key => cache.objects.has(key) &&
    (cache.observed?.get(key)?.revision ?? 0) <= receipt.revision) ? receipt : undefined;
}

type Page<T> = { revision: number; etag?: string; requestedEtag?: string; notModified?: boolean; rows?: readonly (readonly [string, T])[] };
export function confirmScopeReadBatch<T>(cache: ScopeCache,
  entries: readonly { key: string; page: Page<T> }[], version: string | undefined, continuation?: Continuation,
) {
  if (cache.version !== version || continuation && !currentCursor(cache, continuation) ||
      entries.some(({ page }) => page.revision < Number(version ?? 0))) return null;
  const accepted = entries.map(({ key, page }) => {
    if (!page.notModified) return page.rows?.map(([key]) => key) ?? [];
    const known = reusableScopeRead(cache, key);
    if (!known || known.version !== page.requestedEtag || known.version !== page.etag) {
      throw new Error("会话页缺少已确认的缓存。");
    }
    return known.keys;
  });
  return batchScopePublication(cache, () => {
    for (const [index, { key, page }] of entries.entries()) {
      if (!page.notModified) confirmScopeOps(cache, page.rows ?? [], page.revision, "page");
      if (page.etag) {
        const pages = cache.pages ??= new Map();
        pages.set(key, { ...pages.get(key), receipt: { version: page.etag, keys: accepted[index]!, revision: page.revision } });
      }
    }
    if (continuation) updateScopeObjects(cache, [], [], continuation);
    return accepted.map(keys => keys.map(key => cache.objects.get(key) as T));
  });
}

export function confirmScopeObject(cache: ScopeCache, key: string, revision: number, value: unknown, instance?: string) {
  if (instance && cache.instance !== instance || revision < Number(cache.version ?? 0) || newer(cache, key, revision)) return false;
  return confirmScopeOps(cache, [[key, value]], revision, Date.now(), [], undefined, true);
}

export const readScopeValue = <T>(cache: ScopeCache, key: string) => cache.objects.get(key) as T | undefined;
export const writeScopeValue = <T>(cache: ScopeCache, key: string, value: T) =>
  updateScopeObjects(cache, [[key, value]], [], undefined, true);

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
