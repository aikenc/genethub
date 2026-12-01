import type { ScopeObjects } from "./scope-cache";
import type { FileNode, GitStatus } from "@genehub/proto";
import type { SyncBatch } from "@genehub/proto";
import registry from "@genehub/proto/sync-registry" with { type: "json" };
import { DataPlaneError } from "../dataplane";

export const MAX_SYNC_MESSAGE_BYTES = 2_900_000;

/** The carrier may cut a length prefix or message at any byte. */
export function decodeSyncBatch(bytes: Uint8Array): SyncBatch {
  const batch = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes)) as SyncBatch;
  if (!batch || typeof batch.version !== "string" || !Array.isArray(batch.ops) || typeof batch.reset !== "boolean" || typeof batch.complete !== "boolean" ||
      (batch.baseVersion != null && typeof batch.baseVersion !== "string")) {
    throw new DataPlaneError("invalid sync batch");
  }
  return batch;
}

export function confirmSyncBase(batch: SyncBatch, initial: boolean, known: string | null, selected: boolean): void {
  if (initial && !batch.reset && !selected && (known === null || batch.version !== known || batch.ops.length || !batch.complete)) {
    throw new DataPlaneError("sync confirmation has no matching cached version");
  }
  if (initial ? batch.baseVersion != null : batch.baseVersion !== known) {
    throw new DataPlaneError("sync update base does not match the last applied version");
  }
}

export function applySyncPart(next: Map<string, unknown>, batch: SyncBatch): void {
  for (const operation of batch.ops) {
    if (!operation || typeof operation.key !== "string") throw new DataPlaneError("invalid sync key");
    switch (operation.op) {
      case "put": next.set(operation.key, operation.value); break;
      case "remove": next.delete(operation.key); break;
      default: throw new DataPlaneError("invalid sync operation");
    }
  }
}

export function scopeValue(scope: string, objects: ReadonlyMap<string, unknown>): unknown {
  if (!Object.hasOwn(registry.nativeKeys, scope)) return objects;
  const value = objects.get(registry.nativeKeys[scope as keyof typeof registry.nativeKeys]);
  if (value === undefined) throw new DataPlaneError("sync object missing");
  const selected = layoutData(objects, value);
  if (scope === "session.page" &&
      (!Array.isArray(selected) || selected.some(page => !Array.isArray(page?.rows)))) {
    throw new DataPlaneError("目标机器没有返回所需的会话页。");
  }
  return selected;
}

export function fileTreeFromSync(
  objects: ReadonlyMap<string, unknown>,
  expectedPath: string | null = null,
  mismatch = "file view answered for another path",
): FileNode {
  const seen = new Set<string>();
  function node(path: unknown): FileNode {
    if (typeof path !== "string" || seen.has(path)) throw new DataPlaneError("invalid file tree path");
    seen.add(path);
    const value = objects.get(`node/${path}`) as FileNode | undefined;
    if (!value || value.path !== path) throw new DataPlaneError("file tree has a missing node");
    const children = objects.get(`children/${path}`);
    if (children === undefined) return value;
    if (!Array.isArray(children)) throw new DataPlaneError("invalid file tree membership");
    return { ...value, children: children.map(node) };
  }
  const tree = node(objects.get("root"));
  if (expectedPath !== null && tree.path !== expectedPath) throw new Error(mismatch);
  return tree;
}

export const isBulkRead = (scope: string): boolean => registry.bulkReads.includes(scope);

export function layoutData(objects: ReadonlyMap<string, unknown>, metadata: unknown): unknown {
  const layout = objects.get("layout") as Record<string, string[]> | undefined;
  if (!layout) return metadata;
  if (typeof metadata !== "object") throw new DataPlaneError("invalid state view metadata");
  const data = { ...metadata };
  for (const [field, keys] of Object.entries(layout)) {
    if (!Array.isArray(keys) || keys.some(key => !objects.has(key))) {
      throw new DataPlaneError("invalid state row order");
    }
    const items = keys.map(key => objects.get(key));
    if (!field) return items;
    Object.defineProperty(data, field, { value: items, enumerable: true });
  }
  return data;
}

export function gitStatusFromSync(objects: ReadonlyMap<string, unknown>): GitStatus {
  const status = layoutData(objects, objects.get("status")) as GitStatus | undefined;
  if (!Array.isArray(status?.changes)) throw new DataPlaneError("git status scope result missing");
  return status;
}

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
