import type { SyncBatch, SyncEdit, SyncOp } from "@genehub/proto";
import { DataPlaneError } from "../dataplane";

export const MAX_SYNC_MESSAGE_BYTES = 2_900_000;

/** The carrier may cut a length prefix or message at any byte. */
export async function* readMessages(body: AsyncIterable<Uint8Array>, maximum: number): AsyncGenerator<Uint8Array> {
  const prefix = new Uint8Array(4);
  const length = new DataView(prefix.buffer);
  let prefixBytes = 0;
  let message: Uint8Array | undefined;
  let messageBytes = 0;
  for await (const chunk of body) {
    let offset = 0;
    while (offset < chunk.byteLength) {
      if (!message) {
        const take = Math.min(4 - prefixBytes, chunk.byteLength - offset);
        prefix.set(chunk.subarray(offset, offset + take), prefixBytes);
        prefixBytes += take;
        offset += take;
        if (prefixBytes < 4) break;
        const size = length.getUint32(0, false);
        if (size === 0 || size > maximum) throw new DataPlaneError("invalid stream message length");
        message = new Uint8Array(size);
      }
      const take = Math.min(message.byteLength - messageBytes, chunk.byteLength - offset);
      message.set(chunk.subarray(offset, offset + take), messageBytes);
      messageBytes += take;
      offset += take;
      if (messageBytes === message.byteLength) {
        yield message;
        message = undefined;
        messageBytes = 0;
        prefixBytes = 0;
      }
    }
  }
  if (prefixBytes !== 0) throw new DataPlaneError("truncated stream message");
}

export function decodeSyncBatch(bytes: Uint8Array): SyncBatch {
  const batch = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes)) as SyncBatch;
  if (!batch || typeof batch.version !== "string" || !Array.isArray(batch.ops) || typeof batch.reset !== "boolean" || typeof batch.complete !== "boolean" ||
      (batch.baseVersion != null && typeof batch.baseVersion !== "string")) {
    throw new DataPlaneError("invalid sync batch");
  }
  return batch;
}

export function applySyncBatch(cache: ReadonlyMap<string, unknown>, batch: SyncBatch): Map<string, unknown> {
  const next = batch.reset ? new Map<string, unknown>() : new Map(cache);
  for (const operation of batch.ops) {
    if (!operation || typeof operation.key !== "string") throw new DataPlaneError("invalid sync key");
    switch (operation.op) {
      case "put":
      case "patch":
        next.set(operation.key, applySyncUpdate(next.get(operation.key), operation, batch));
        break;
      case "remove": next.delete(operation.key); break;
      default: throw new DataPlaneError("invalid sync operation");
    }
  }
  return next;
}

export function applySyncUpdate(
  previous: unknown,
  operation: Extract<SyncOp, { op: "put" | "patch" }>,
  batch: Pick<SyncBatch, "reset" | "baseVersion">,
): unknown {
  if (operation.op === "put") return operation.value;
  if (batch.reset || batch.baseVersion == null || !Array.isArray(operation.edits) ||
      !operation.edits.length || operation.edits.length > 64) {
    throw new DataPlaneError("invalid sync patch");
  }
  let value = previous;
  for (const edit of operation.edits) {
    if (!edit || !Array.isArray(edit.path) || !edit.path.length || edit.path.length > 16 ||
        !edit.path.every(segment => typeof segment === "string")) throw new DataPlaneError("invalid sync patch path");
    value = applyEdit(value, edit, 0);
  }
  return value;
}

function applyEdit(value: unknown, edit: SyncEdit, depth: number): Record<string, unknown> {
  if (value == null || typeof value !== "object" || Array.isArray(value)) {
    throw new DataPlaneError("sync patch requires an object base");
  }
  const key = edit.path[depth]!;
  const next = { ...value } as Record<string, unknown>;
  if (depth + 1 < edit.path.length) {
    if (!Object.hasOwn(next, key)) throw new DataPlaneError("sync patch path is missing");
    Object.defineProperty(next, key, {
      value: applyEdit(next[key], edit, depth + 1), writable: true, enumerable: true, configurable: true,
    });
  } else if (edit.op === "put") {
    Object.defineProperty(next, key, { value: edit.value, writable: true, enumerable: true, configurable: true });
  } else if (edit.op === "remove" && Object.hasOwn(next, key)) {
    delete next[key];
  } else {
    throw new DataPlaneError("invalid sync patch edit");
  }
  return next;
}
