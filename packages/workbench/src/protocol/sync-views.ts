import type {
  AccessReport, FileAccessInfo, FileNode, GitChange, GitStatus, ProtocolError, ProviderInfo, SpeechCapabilities, AgentInfo, AgentUserRequest, BackgroundProcess, DeviceInfo, RemoteAccess, HubStatus, HubMachine, CatalogBatch, CatalogKnownSession, CatalogKnownWorkspace,
  CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SyncBatch, SyncRead, Request, Reply, Settings, SessionPageResult, WorkspaceInfo, SessionSummary, SessionChangesResult,
} from "@genehub/proto";
import { DataPlaneError } from "../dataplane";
import { applySyncUpdate } from "./sync";

export function agentsFromSync(objects: ReadonlyMap<string, unknown>): AgentInfo[] {
  const order = objects.get("order");
  if (!Array.isArray(order)) throw new DataPlaneError("invalid agent view order");
  return order.map((id: unknown) => {
    if (typeof id !== "string") throw new DataPlaneError("invalid agent view key");
    const agent = objects.get(`agent/${id}`) as AgentInfo | undefined;
    if (!agent || agent.id !== id) throw new DataPlaneError("agent view has a missing row");
    return agent;
  });
}

export function agentRequestsFromSync(objects: ReadonlyMap<string, unknown>): AgentUserRequest[] {
  const order = objects.get("order");
  if (!Array.isArray(order)) throw new DataPlaneError("invalid Agent request order");
  return order.map((key: unknown) => {
    if (typeof key !== "string") throw new DataPlaneError("invalid Agent request key");
    const request = objects.get(key) as AgentUserRequest | undefined;
    if (!request || JSON.stringify([request.agentId, request.id]) !== key) {
      throw new DataPlaneError("Agent request view has a missing row");
    }
    return request;
  });
}

export function processObjectKey(process: BackgroundProcess): string {
  return JSON.stringify([
    process.workspaceId ?? null, process.sessionId, process.pid,
    process.service?.runId ?? null, process.service?.entryPath ?? null,
  ]);
}

export function processesFromSync(objects: ReadonlyMap<string, unknown>): BackgroundProcess[] {
  const order = objects.get("order");
  if (!Array.isArray(order)) throw new DataPlaneError("invalid process view order");
  return order.map((key: unknown) => {
    if (typeof key !== "string") throw new DataPlaneError("invalid process view key");
    const process = objects.get(key) as BackgroundProcess | undefined;
    if (!process || processObjectKey(process) !== key) throw new DataPlaneError("process view has a missing row");
    return process;
  });
}

function devicesFromSync(objects: ReadonlyMap<string, unknown>): { devices: DeviceInfo[]; remote: RemoteAccess } {
  const order = objects.get("order");
  const remote = objects.get("remote") as RemoteAccess | undefined;
  if (!Array.isArray(order) || typeof remote?.online !== "boolean") throw new DataPlaneError("invalid device view");
  const devices = order.map((key: unknown) => {
    if (typeof key !== "string") throw new DataPlaneError("invalid device view key");
    const device = objects.get(key) as DeviceInfo | undefined;
    if (!device || `device/${device.id}` !== key) throw new DataPlaneError("device view has a missing row");
    return device;
  });
  return { devices, remote };
}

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

export function gitChangeKey(change: GitChange): string {
  return JSON.stringify([change.path, change.staged]);
}

export function gitStatusFromSync(objects: ReadonlyMap<string, unknown>): GitStatus {
  const order = objects.get("order");
  const meta = objects.get("meta") as Omit<GitStatus, "changes"> | undefined;
  if (!Array.isArray(order) || typeof meta?.clean !== "boolean") throw new DataPlaneError("invalid git view");
  const changes = order.map((key: unknown) => {
    if (typeof key !== "string") throw new DataPlaneError("invalid git change key");
    const row = objects.get(key) as GitChange | undefined;
    if (!row || gitChangeKey(row) !== key) throw new DataPlaneError("git view has a missing change");
    return row;
  });
  return { ...meta, changes };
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
  switch (scope) {
    case "session.get":
    case "session.drafts":
    case "session.previewAnnotations.get":
    case "session.components":
    case "session.inspect":
    case "session.narrative":
    case "session.rounds":
    case "session.context":
    case "round.trunk.list":
    case "round.trunk.get":
    case "round.trunk.batchGet": return true;
    default: return false;
  }
}

export function syncReadForRequest(request: Request): SyncRead | undefined {
  const read = { watch: false, known: null };
  switch (request.type) {
    case "agent.list": return { ...read, scope: "agents" };
    case "agent.requests": return { ...read, scope: "agent-requests" };
    case "workspace.list": return { ...read, scope: "workspace-list" };
    case "provider.list": return { ...read, scope: "providers" };
    case "access.list": return { ...read, scope: "access" };
    case "fileAccess.list": return { ...read, scope: "file-access" };
    case "speech.capabilities": return { ...read, scope: "speech-capabilities" };
    case "agentSpace.children": return { ...read, scope: "space-children", query: request.payload };
    case "file.tree": return { ...read, scope: "file-tree", query: request.payload };
    case "git.status": return { ...read, scope: "git-status", query: request.payload };
    case "hub.status": return { ...read, scope: "hub-status" };
    case "hub.machines": return { ...read, scope: "hub-machines" };
    case "device.list": return { ...read, scope: "devices" };
    case "process.list": return { ...read, scope: "processes" };
    case "process.workspaceList": return { ...read, scope: "processes", query: request.payload };
    case "settings.get": return { ...read, scope: "settings" };
    case "session.page": return { ...read, scope: "session-pages", query: request.payload };
    case "session.list": return { ...read, scope: "session-list", query: request.payload };
    case "session.changes": return { ...read, scope: "session-changes", query: request.payload };
    default:
      return "payload" in request && isSessionRead(request.type)
        ? { ...read, scope: request.type, query: request.payload }
        : undefined;
  }
}

export function readViewReply(scope: string, objects: ReadonlyMap<string, unknown>): Reply {
  if (scope === "agents") return { type: "agents", data: agentsFromSync(objects) };
  if (scope === "agent-requests") return { type: "agentRequests", data: agentRequestsFromSync(objects) };
  if (scope === "file-tree") return { type: "fileTree", data: fileTreeFromSync(objects) };
  if (scope === "git-status") return { type: "gitStatus", data: gitStatusFromSync(objects) };
  if (scope === "devices") return { type: "devices", data: devicesFromSync(objects) };
  if (scope === "processes") return { type: "processes", data: processesFromSync(objects) };
  if (!objects.has("result")) throw new DataPlaneError("state view result missing");
  const value = objects.get("result");
  if (isSessionRead(scope)) {
    const reply = value as Reply;
    const layout = objects.get("layout") as Record<string, string[]> | undefined;
    if (!layout) return reply;
    if (!("data" in reply) || typeof reply.data !== "object" || reply.data === null) {
      throw new DataPlaneError("invalid session view metadata");
    }
    const data = { ...reply.data };
    for (const [field, keys] of Object.entries(layout)) {
      if (!Array.isArray(keys) || keys.some(key => !objects.has(key))) {
        throw new DataPlaneError("invalid session row order");
      }
      Object.defineProperty(data, field, { value: keys.map(key => objects.get(key)), enumerable: true });
    }
    if (reply.type === "sessionDrafts") return { ...reply, data: (data as Record<string, unknown>).drafts as typeof reply.data };
    return { ...reply, data } as Reply;
  }
  switch (scope) {
    case "workspace-list": return { type: "workspaces", data: value as WorkspaceInfo[] };
    case "providers": return { type: "providers", data: value as ProviderInfo[] };
    case "access": return { type: "access", data: value as AccessReport };
    case "file-access": return { type: "fileAccess", data: value as FileAccessInfo };
    case "speech-capabilities": return { type: "speechCapabilities", data: value as SpeechCapabilities };
    case "space-children": return { type: "workspaces", data: value as WorkspaceInfo[] };
    case "hub-status": return { type: "hubStatus", data: value as HubStatus };
    case "hub-machines": return { type: "hubMachines", data: value as HubMachine[] };
    case "settings": return { type: "settings", data: value as Settings };
    case "session-pages": return { type: "sessionPages", data: value as SessionPageResult[] };
    case "session-list": return { type: "sessions", data: value as SessionSummary[] };
    case "session-changes": return { type: "sessionChanges", data: value as SessionChangesResult };
    default: throw new DataPlaneError("unrecognized state view");
  }
}
