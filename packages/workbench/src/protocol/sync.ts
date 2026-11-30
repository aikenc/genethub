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
