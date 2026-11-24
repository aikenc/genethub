import type { SyncBatch } from "@genehub/proto";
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
