import type {
  FileNode, ProtocolError, CatalogBatch, CatalogKnownSession, CatalogKnownWorkspace,
  CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SyncBatch, SyncRead, Request, Reply,
} from "@genehub/proto";
import routes from "@genehub/proto/view-routes" with { type: "json" };
import { DataPlaneError } from "../dataplane";
import { applySyncUpdate } from "./sync";

export function readObservedView<T>(
  objects: ReadonlyMap<string, unknown>,
  read: (objects: ReadonlyMap<string, unknown>) => T,
  change: (value: T) => void,
  error: (problem: string) => void,
): void {
  const failure = objects.get("error") as ProtocolError | undefined;
  if (failure) error(failure.message);
  else change(read(objects));
}

export function fileTreeFromSync(objects: ReadonlyMap<string, unknown>): FileNode {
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
  return node(objects.get("root"));
}

export function directorySyncHints(known: { sessions: CatalogKnownSession[]; workspaces: CatalogKnownWorkspace[] }): Record<string, string> {
  const items: Record<string, string> = {};
  for (const row of known.sessions) {
    items[JSON.stringify(["session", row.workspaceId, row.id])] = `${row.etag}:${row.active ? 1 : 0}`;
  }
  for (const row of known.workspaces) {
    items[JSON.stringify(["workspace", row.id])] = row.etag;
  }
  return items;
}

// Match the stream writer's bounded set of possible patch bases.
const DIRECTORY_BASE_KEYS = 512;

export function directoryBatchFromSync(
  message: SyncBatch, bases: Map<string, CatalogSessionRow | CatalogWorkspaceRow>,
  initial: boolean, first: boolean, previous?: number,
): CatalogBatch {
  const revision = Number(message.version);
  const previousRevision = initial ? revision : revision - 1;
  if (message.reset || !Number.isSafeInteger(revision) || revision < 0 ||
      (initial ? message.baseVersion != null : message.baseVersion !== String(previousRevision)) ||
      (!initial && previous === undefined) ||
      (previous !== undefined && revision !== previous + (initial || !first ? 0 : 1))) {
    throw new DataPlaneError("directory sync version discontinuity");
  }
  const batch: CatalogBatch = {
    revision, previousRevision, first, complete: message.complete,
    snapshot: initial, resetRequired: false, sessions: [], removedSessions: [], active: [], inactive: [],
    workspaces: [], removedWorkspaces: [], scopeErrors: null,
  };
  for (const operation of message.ops) {
    if (!operation || typeof operation.key !== "string") throw new DataPlaneError("invalid directory sync key");
    const parts: unknown = JSON.parse(operation.key);
    if (!Array.isArray(parts) || !parts.every(part => typeof part === "string")) throw new DataPlaneError("invalid directory sync key");
    const [kind, a, b] = parts as string[];
    if (operation.op === "put" || operation.op === "patch") {
      const track = bases.has(operation.key) || bases.size < DIRECTORY_BASE_KEYS;
      if (kind === "session" && a && b && parts.length === 3) {
        const row = applySyncUpdate(bases.get(operation.key), operation, message) as CatalogSessionRow;
        if (row?.summary?.id !== b || row.summary.workspaceId !== a) throw new DataPlaneError("invalid directory session");
        if (track) bases.set(operation.key, row);
        batch.sessions.push(row);
        continue;
      }
      if (kind === "workspace" && a && parts.length === 2) {
        const row = applySyncUpdate(bases.get(operation.key), operation, message) as CatalogWorkspaceRow;
        if (row?.workspace?.id !== a) throw new DataPlaneError("invalid directory workspace");
        if (track) bases.set(operation.key, row);
        batch.workspaces.push(row);
        continue;
      }
      if (operation.op === "patch") throw new DataPlaneError("invalid directory patch key");
      if (kind === "active" && a && b && parts.length === 3 && typeof operation.value === "boolean") {
        (operation.value ? batch.active : batch.inactive).push({ workspaceId: a, id: b });
        continue;
      }
      if (kind === "errors" && parts.length === 1 && Array.isArray(operation.value)) {
        batch.scopeErrors = operation.value as CatalogScopeError[];
        continue;
      }
    }
    if (operation.op === "remove") {
      if (kind === "session" && a && b && parts.length === 3) {
        bases.delete(operation.key);
        batch.removedSessions.push({ workspaceId: a, id: b });
        continue;
      }
      if (kind === "workspace" && a && parts.length === 2) {
        bases.delete(operation.key);
        batch.removedWorkspaces.push(a);
        continue;
      }
    }
    throw new DataPlaneError("invalid directory sync operation");
  }
  return batch;
}

export function isSessionRead(scope: string): boolean {
  return routes.history.includes(scope);
}

export function requestNameForView(scope: string, hasQuery: boolean): string | undefined {
  if (isSessionRead(scope)) return scope;
  if (scope === "processes" && hasQuery) return "process.workspaceList";
  return Object.entries(routes.reads).find(([, value]) => value === scope)?.[0];
}

export function syncReadForRequest(request: Request): SyncRead | undefined {
  const scope = (routes.reads as Record<string, string>)[request.type]
    ?? (isSessionRead(request.type) ? request.type : undefined);
  if (typeof scope === "string") {
    return { scope, watch: false, known: null, query: "payload" in request ? request.payload : undefined };
  }
}

export function readViewReply(scope: string, objects: ReadonlyMap<string, unknown>): Reply {
  if (scope === "file-tree") return { type: "fileTree", data: fileTreeFromSync(objects) };
  const reply = objects.get("result") as Reply | undefined;
  if (!reply || typeof reply.type !== "string") throw new DataPlaneError("state view result missing");
  const layout = objects.get("layout") as Record<string, string[]> | undefined;
  if (!layout) return reply;
  if (!("data" in reply) || typeof reply.data !== "object") {
    throw new DataPlaneError("invalid state view metadata");
  }
  const data = { ...reply.data };
  for (const [field, keys] of Object.entries(layout)) {
    if (!Array.isArray(keys) || keys.some(key => !objects.has(key))) {
      throw new DataPlaneError("invalid state row order");
    }
    const items = keys.map(key => objects.get(key));
    if (!field) return { ...reply, data: items } as Reply;
    Object.defineProperty(data, field, { value: items, enumerable: true });
  }
  return { ...reply, data } as Reply;
}

type DataReply = Extract<Reply, { data: unknown }>;
type ReplyData<K extends DataReply["type"]> = Extract<DataReply, { type: K }>["data"];

export function viewData<K extends DataReply["type"]>(
  scope: string, objects: ReadonlyMap<string, unknown>, type: K,
): ReplyData<K> {
  const reply = readViewReply(scope, objects);
  if (reply.type !== type || !("data" in reply)) throw new DataPlaneError("unexpected view reply");
  return reply.data as unknown as ReplyData<K>;
}
