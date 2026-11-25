import { createStore, type StoreApi } from "zustand/vanilla";
import type { Target } from "./target";

export type ScopeObjects = ReadonlyMap<string, unknown>;

export interface ScopeCache {
  objects: ScopeObjects;
  instance?: string;
  version?: string;
  recoverObjects?: boolean;
  observed?: Map<string, { revision: number; at?: number }>;
  confirmedReads?: Record<string, { version: string; keys: string[]; revision: number }>;
}

export function identifyScopeCache(cache: ScopeCache, instance?: string): boolean {
  if (!instance || cache.instance === instance) return false;
  const replaced = cache.instance !== undefined;
  cache.instance = instance;
  if (replaced) cache.version = cache.observed = cache.confirmedReads = undefined;
  return replaced;
}

/** Publish a confirmed object to the same cache from a watch, finite read, or point read. */
export function reconcileScopeObject(
  cache: ScopeCache, key: string, revision: number, incoming?: unknown,
  source: "watch" | "page" | number = "watch",
) {
  const confirmed = cache.observed?.get(key);
  const ahead = confirmed && (confirmed.revision > revision ||
    confirmed.revision === revision && confirmed.at !== undefined && source !== "watch");
  if (ahead && cache.objects.has(key)) return cache.objects.get(key);
  if (incoming !== undefined && (typeof source === "number" || revision > Number(cache.version ?? 0))) {
    (cache.observed ??= new Map()).set(key, { revision, ...(typeof source === "number" ? { at: source } : {}) });
  } else cache.observed?.delete(key);
  return incoming;
}

export function sourceRecords<T>(initial: T) {
  const empty = createStore(() => initial);
  const records = new WeakMap<object, StoreApi<T>>();
  return (source: object | null) => {
    if (!source) return empty;
    if (!records.has(source)) records.set(source, createStore(() => initial));
    return records.get(source)!;
  };
}

export function cachedRecovery(objects: ScopeObjects) {
  const known = Object.create(null) as Record<string, string>;
  const encoder = new TextEncoder();
  const retained = new Map<string, unknown>();
  for (const [key, value] of objects) {
    const version = (value as { version?: unknown } | null)?.version;
    if (typeof version !== "string" || !/^[0-9a-f]{64}(?::[01])?$/.test(version)) continue;
    if (encoder.encode(key).length > 900) continue;
    known[key] = version;
    retained.set(key, value);
    if (retained.size === 16_096) break;
  }
  return { known, retained };
}

const DB = "genehub-directory-v1", STORE = "sources", CLEAR_KEY = "genehub.directory.cleared";
const MAX_BYTES = 8 * 1024 * 1024, MAX_SOURCES = 16;
let opened: Promise<IDBDatabase | null> | undefined;
let epoch = 0;
const invalidated = new Map<string, number>();
const listeners = new Set<() => void>();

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

export async function persistScope<T>(
  key: string | null, before: number, row: T, trim: (row: T) => T | null,
): Promise<void> {
  if (!key || before !== epoch || !globalThis.crypto?.subtle) return;
  const current = scopeCurrent(key, before);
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

export async function forgetScope(key: string | null): Promise<void> {
  if (!key) return;
  invalidated.set(key, (invalidated.get(key) ?? 0) + 1);
  await transaction("readwrite", store => store.delete(key));
}

export async function clearDirectoryCaches(): Promise<void> {
  clearReaders();
  try { localStorage.setItem(CLEAR_KEY, `${Date.now()}:${Math.random()}`); } catch { /* Local cache still clears. */ }
  await transaction("readwrite", store => store.clear());
}
