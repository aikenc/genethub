import type { BlobRef, DeviceInventory, DeviceRemoteChange, HelloResult, RoundTrunk, SessionPageRequest, SessionPageResult, SessionSummary } from "@genehub/proto";
import { WebSocket } from "ws";

import {
  Client,
  ProtocolError_,
  readBlobs,
  exportFork,
  type ActionArgs,
  type ClientDiagnosticEvent,
  type InviteChannelCredential,
  type LocalServerProof,
  type ProtocolDial,
  type WebSocketLike,
  type TimelineStreamRequest,
} from "@genehub/workbench/client";

type ActionName = Parameters<Client["act"]>[0];

export function act<Name extends ActionName>(client: Client, name: Name, args: ActionArgs<Name>) {
  return client.act(name, args);
}

/** Deliberately bypass argument typing to verify the daemon's rejection. */
export function actUnchecked(client: Client, name: string, args?: unknown) {
  return act(client, name as ActionName, args as never);
}

const timelineControllers = new WeakMap<Client, Map<string, AbortController>>();

export async function openTimeline(
  client: Client, sessionId: string, handlers: Pick<TimelineStreamRequest, "onEvent"> & {
    onResync(snapshot: Parameters<NonNullable<TimelineStreamRequest["onSnapshot"]>>[0]): void;
  },
  options?: Omit<TimelineStreamRequest["timeline"], "sessionId">,
) {
  let active = timelineControllers.get(client);
  if (!active) timelineControllers.set(client, active = new Map());
  active.get(sessionId)?.abort();
  const controller = new AbortController();
  active.set(sessionId, controller);
  try {
    const snapshot = await client.stream({
      method: "live", timeline: { sessionId, ...options }, signal: controller.signal,
      onEvent: handlers.onEvent,
      onSnapshot: (snapshot, initial) => { if (!initial) handlers.onResync(snapshot); },
    });
    return { snapshot };
  } catch (error) {
    if (active.get(sessionId) === controller) active.delete(sessionId);
    throw error;
  }
}

export function closeTimeline(client: Client, sessionId: string): void {
  const active = timelineControllers.get(client);
  active?.get(sessionId)?.abort();
  active?.delete(sessionId);
}

/** Obsolete wire cursors must be refused so callers recover from settled rounds. */
export async function rejectLiveResumeCursor(client: Client, sessionId: string, sinceSeq: number) {
  const body = Buffer.from(JSON.stringify({ sessionId, sinceSeq }));
  const stream = client.stream({ method: "live", metadata: null, bodyLength: body.byteLength, timeoutMs: 15_000 });
  try {
    await stream.write(body);
    await stream.finish();
    const head = await stream.responseHead;
    if (head.status !== 400 || head.error?.code !== "badRequest") {
      throw new Error(`obsolete cursor returned ${head.status} (${head.error?.code})`);
    }
  } finally {
    stream.reset();
  }
}

/** Sample the authenticated identity on the control path under test. */
export async function readPeerIdentity(client: Client, timeoutMs = 10_000): Promise<HelloResult> {
  const stream = client.stream({ method: "protocol.identity", metadata: null, bodyLength: 0, timeoutMs });
  await stream.finish();
  const head = await stream.responseHead;
  if (head.status !== 200) throw new Error(`identity exchange failed (${head.status})`);
  const parts: Buffer[] = [];
  let received = 0;
  for await (const chunk of stream.body()) {
    received += chunk.byteLength;
    if (received > 8 * 1024) {
      stream.reset();
      throw new Error("identity response exceeded its limit");
    }
    parts.push(Buffer.from(chunk));
  }
  return JSON.parse(Buffer.concat(parts).toString("utf8")) as HelloResult;
}

type WatchOptions = NonNullable<Parameters<Client["watchScope"]>[1]>;
type SyncPart = Parameters<NonNullable<WatchOptions["onPublication"]>>[0];
export type ScopePublication = SyncPart & { initial: boolean };

export function knownScopeObjects(versions: Record<string, string> = {}) {
  return { objects: new Map(Object.entries(versions).map(([key, version]) => [key, { version }])) };
}

/** Capture public sync publications while using the shared Workbench reader. */
export function observeScope(
  client: Client, scope: string,
  options: Pick<WatchOptions, "cache" | "onUnavailable" | "recoverObjects">,
  receive: (publication: ScopePublication) => void,
) {
  const watch = client.watchScope(scope, { ...options, onPublication: (part, initial) => receive({ ...part, initial }) });
  const stop = watch.subscribe(() => {});
  return { ready: watch.ready(), stop };
}

export type SessionPage = SessionPageResult & { sessions: SessionSummary[] };

/** Present summary facts for callers that do not inspect sync object versions. */
export async function readSessionPage(client: Client, query: { requests: SessionPageRequest[]; includeArchived?: boolean }, options?: { timeoutMs?: number }): Promise<SessionPage[]> {
  const pages = await client.readScope<SessionPageResult[]>("session.page", query, options);
  return pages.map(page => ({ ...page, sessions: page.rows.map(row => row.summary) }));
}

/** Read bounded catalog pages through one authenticated test client. */
export async function readAllSessions(client: Client, workspaceId: string | null, includeArchived: boolean): Promise<SessionSummary[]> {
  const rows: SessionSummary[] = [];
  const seen = new Set<string>();
  let cursor: string | null = null;
  do {
    const pages = await readSessionPage(client, {
      requests: [{ workspaceId, cursor, limit: 100 }],
      includeArchived,
    });
    const page = pages[0];
    if (!page || page.workspaceId !== workspaceId || page.error) {
      throw new Error(page?.error ?? "the daemon did not return the requested history page");
    }
    rows.push(...page.sessions);
    cursor = page.nextCursor;
    if (cursor && seen.has(cursor)) throw new Error("session cursor did not advance");
    if (cursor) seen.add(cursor);
  } while (cursor);
  return rows;
}

export async function readTrunk(client: Client, sessionId: string, roundId: string, trunkIndex: number) {
  const [trunk] = await client.readScope<RoundTrunk[]>("round.trunk.read", {
    sessionId, refs: [{ roundId, trunkIndex }],
  });
  if (trunk?.summary.index !== trunkIndex) throw new Error("the daemon did not return the requested trunk");
  return trunk;
}

export { exportFork };

export function writeArtifactChunk(client: Client, metadata: import("@genehub/proto").SessionArtifactChunk, body: Uint8Array) {
  return client.stream({ method: "session.artifact.chunk", metadata, body });
}

export function forkSession(
  client: Client, sessionId: string, turnId: string, destination: import("@genehub/proto").ForkDestination,
) {
  return act(client, "session.fork", { source: { kind: "local", data: { sessionId, turnId } }, destination });
}

export async function readBlob(client: Client, sessionId: string, reference: BlobRef) {
  const [row] = await readBlobs(client, sessionId, [reference]);
  if (!row) throw new Error("the daemon did not return the requested blob");
  return row;
}

type RelaySettings = Omit<Extract<DeviceRemoteChange, { operation: "attach" }>, "operation">;

export async function configureRelay(client: Client, settings: RelaySettings | null) {
  const change: DeviceRemoteChange = settings
    ? { operation: "attach", ...settings }
    : { operation: "detach" };
  await act(client, "device.remote", change);
  return (await client.readScope<DeviceInventory>("devices")).remote;
}

export async function connectProductClient(input: ProtocolDial & {
  url: string;
  localServerProof?: LocalServerProof;
  credential?: { deviceId: string; secret: string };
  inviteCredential?: InviteChannelCredential;
  name?: string;
  socketFactory?: (url: string) => WebSocketLike;
  onDiagnostic?: (event: ClientDiagnosticEvent) => void;
  redial?: () => Promise<{
    url: string;
    localServerProof?: LocalServerProof;
    credential?: { deviceId: string; secret: string };
    inviteCredential?: InviteChannelCredential;
  }>;
}): Promise<Client> {
  const diagnostics: ClientDiagnosticEvent[] = [];
  const client = new Client({
    url: input.url,
    localServerProof: input.localServerProof,
    credential: input.credential,
    channelCredential: input.channelCredential,
    fabricRouteTicket: input.fabricRouteTicket,
    fabricAuthorizationExpiresAt: input.fabricAuthorizationExpiresAt,
    inviteCredential: input.inviteCredential,
    rtcEnabled: false,
    connectTimeoutMs: 45_000,
    helloTimeoutMs: 45_000,
    redialTimeoutMs: 45_000,
    onDiagnostic: (event) => {
      diagnostics.push(event);
      if (diagnostics.length > 12) diagnostics.shift();
      input.onDiagnostic?.(event);
    },
    redial: input.redial
      ? async () => {
          const next = await input.redial!();
          return {
            url: next.url,
            localServerProof: next.localServerProof,
            credential: next.credential,
            inviteCredential: next.inviteCredential,
          };
        }
      : undefined,
    socketFactory:
      input.socketFactory ?? ((url: string) => new WebSocket(url) as unknown as WebSocketLike),
    clientName: input.name ?? "testctl",
  });
  let lastError = "";
  client.connect();
  const deadline = Date.now() + 45_000;
  while (Date.now() < deadline) {
    if (client.connectionState === "ready") return client;
    if (client.failure) lastError = JSON.stringify(client.failure);
    if (client.connectionState === "closed") {
      throw new Error(
        `canonical Client closed: ${JSON.stringify(client.lastCloseReason ?? {})} ${lastError}; diagnostics=${JSON.stringify(diagnostics)}`,
      );
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  const close = client.lastCloseReason;
  client.close();
  throw new Error(
    `canonical Client did not become ready (${client.connectionState}): ${JSON.stringify(close ?? {})} ${client.failure?.message ?? ""}; diagnostics=${JSON.stringify(diagnostics)}`,
  );
}

export { fetchPreview, openTerminal } from "@genehub/workbench/client";

export function writeWorkspaceFile(client: Client, workspaceId: string, path: string, content: string) {
  return client.stream({ method: "file.write", metadata: { workspaceId, path }, body: new TextEncoder().encode(content) });
}

/** Exercise the transfer decoder with input a typed file writer cannot send. */
export async function unsafeFileWrite(client: Client, workspaceId: string, path: string, body?: Uint8Array) {
  const stream = client.stream({ method: "file.write", metadata: { workspaceId, path }, bodyLength: body?.byteLength });
  if (body) await stream.write(body);
  await stream.finish();
  const head = await stream.responseHead;
  if (head.error) throw new ProtocolError_(head.error);
  for await (const _ of stream.body()) { /* verify the finite reply ends */ }
}
