import type {
  AgentInfo,
  AgentUserRequest,
  AssetPreviewError,
  AssetPreviewMetadata,
  AssetPreviewRepresentation,
  BackgroundProcess,
  CatalogBatch,
  CatalogKnownSession,
  CatalogKnownWorkspace,
  HelloResult,
  LiveFrame,
  FileNode,
  GitStatus,
  HubStatus,
  PeerWelcome,
  ProtocolError,
  Reply,
  Request,
  SequencedEvent,
  PtyAttach,
  PtyInput,
  PtyFrame,
  SupportDiagnostics,
  SyncRead,
  Settings,
  SyncBatch,
  UpdateDownload,
} from "@genehub/proto";

import {
  DATA_PLANE_VERSION,
  DataEndpoint,
  DataPlaneError,
  DataReset,
  openFabricDataLink,
  WebSocketRecordCarrier,
  binaryMessage,
  collectBody,
  collectBodyExact,
  openRtcDataLink,
  preparePeerHandshake,
  RtcUpgradeError,
  type DataStream,
  type FabricDataLink,
  type PeerCredential,
  type RtcDataLink,
  type RtcPhase,
} from "../dataplane";
import type { BinaryWebSocketLike } from "../dataplane/websocket";
import { applySyncPart, decodeSyncBatch, MAX_SYNC_MESSAGE_BYTES, readMessages } from "./sync";
import { directoryBatchFromSync, directorySyncHints, fileTreeFromSync, isSessionRead, readObservedView, readViewReply, syncReadForRequest, viewData } from "./sync-views";
import {
  CALL_METHOD,
  WEB_PROTOCOL_VERSION,
  UnsupportedBusinessProtocolError,
  protocolCodec,
  type ProtocolCodec,
} from "./codec";

export { WEB_PROTOCOL_VERSION } from "./codec";
export const MAX_RPC_BODY_BYTES = 2_900_000;
const MAX_PREVIEW_BYTES = 64 * 1024 * 1024;
const PREVIEW_HEAD_TIMEOUT_MS = 60_000;
const PREVIEW_STALL_TIMEOUT_MS = 60_000;
const MAX_SYNC_READ_BYTES = 64 * 1024 * 1024;
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

/** A carrier that dies before this point is flapping, not a healthy recovery. */
const STABLE_AFTER_MS = 30_000;
/** A carrier lost this soon after the page returns ended with the suspension. */
const REVIVE_GRACE_MS = 10_000;
/**
 * How often an idle ready connection is asked to prove it is still alive.
 * Mobile browsers — iOS Safari above all — suspend the page and let the
 * carrier die without ever firing close, so without this the workbench only
 * learns the connection is gone when the next user request times out.
 */
const HEARTBEAT_MS = 25_000;
/** A heartbeat that takes this long is a dead carrier, not a slow peer. */
const HEARTBEAT_TIMEOUT_MS = 10_000;
/** Renewal must still finish on the old grant, including a redial on a slow network. */
const RENEW_BEFORE_EXPIRY_MS = 15_000;

/**
 * Every renewal replaces the fabric carrier and renegotiates RTC, so it runs
 * once half the remaining grant has elapsed instead of on a fixed cadence:
 * a 60s grant renews every 30s, a 24h grant after 12h.
 */
export function authorizationRenewalDelay(expiresAt: string | undefined, now = Date.now()): number {
  const remaining = Date.parse(expiresAt ?? "") - now;
  if (!Number.isFinite(remaining)) return 30_000;
  return Math.max(1000, Math.min(remaining / 2, remaining - RENEW_BEFORE_EXPIRY_MS));
}

export interface HostedChannelCredential {
  capabilityId: string;
  secret: string;
}

export interface LocalServerProof {
  proof: string;
  challenge: string;
  pid: number;
  machineId: string;
  fingerprint: string;
  expiresAt: number;
}

export interface InviteChannelCredential {
  inviteId: string;
  secret: string;
}

export interface ProtocolDial {
  /** Independently admitted body carrier, advertised by the endpoint owner. */
  bulk?: ProtocolDial;
  url: string;
  fabricRouteTicket?: string;
  fabricAuthorizationExpiresAt?: string;
  channelCredential?: HostedChannelCredential;
  localServerProof?: LocalServerProof;
}

export type ConnectionState = "connecting" | "ready" | "reconnecting" | "closed";
export type RtcState =
  | "disabled"
  | "unavailable"
  | "standby"
  | "connecting"
  | "connected"
  | "failed";

export interface RtcFailure {
  phase: RtcPhase | "identity" | "upgrade";
  message: string;
  durationMs: number;
}

export type ClientDiagnosticKind = "connection" | "transport" | "rtc" | "operation" | "error";
export type ClientDiagnosticDetail = Record<string, string | number | boolean | null>;

/** Safe, transport-independent evidence emitted by the business client. */
export interface ClientDiagnosticEvent {
  at: string;
  kind: ClientDiagnosticKind;
  detail: ClientDiagnosticDetail;
}

export interface ClientOptions {
  /** Opt out when a deployment intentionally budgets one physical carrier. */
  separateDataChannel?: boolean;
  bulk?: ProtocolDial;
  url: string;
  redial?: (signal?: AbortSignal) => Promise<string | ProtocolDial>;
  clientName?: string;
  credential?: { deviceId: string; secret: string };
  channelCredential?: HostedChannelCredential;
  fabricRouteTicket?: string;
  fabricAuthorizationExpiresAt?: string;
  localServerProof?: LocalServerProof;
  inviteCredential?: InviteChannelCredential;
  rtcEnabled?: boolean;
  /** Test/embedding seam; production uses the browser WebRTC implementation. */
  rtcFactory?: (
    base: DataEndpoint,
    diagnosticId?: string,
    onDiagnostic?: (detail: ClientDiagnosticDetail) => void,
    options?: import("../dataplane/rtc").RtcLinkOptions,
  ) => Promise<RtcDataLink>;
  socketFactory?: (url: string) => WebSocketLike;
  backoffMs?: (attempt: number) => number;
  connectTimeoutMs?: number;
  redialTimeoutMs?: number;
  helloTimeoutMs?: number;
  requestTimeoutMs?: number;
  maxQueuedRequests?: number;
  maxPendingRequests?: number;
  maxPendingBytes?: number;
  maxQueueAgeMs?: number;
  /** Idle liveness probe cadence; 0 disables it. Defaults to 25s. */
  heartbeatMs?: number;
  /** Deadline for a single liveness probe. Defaults to 10s. */
  heartbeatTimeoutMs?: number;
  now?: () => number;
  onError?: (error: unknown) => void;
  onDiagnostic?: (event: ClientDiagnosticEvent) => void;
}

export interface WebSocketLike extends BinaryWebSocketLike {}

export interface CloseReason {
  code?: number;
  reason?: string;
}

export interface AssetPreviewResult {
  metadata: AssetPreviewMetadata;
  bytes: Uint8Array;
  transfer: AssetPreviewTransferStats;
}

export type AssetPreviewTransport = "websocket" | "fabric" | "rtc";

/** User-facing measurements for the entry file of one Preview request. */
export interface AssetPreviewTransferStats {
  transport: AssetPreviewTransport;
  responseBytes: number;
  /** Request start through exact body completion: the user's total wait. */
  elapsedMs: number;
  /** Request start through the first non-empty DATA chunk; null for an empty body. */
  firstByteMs: number | null;
  /** Response-head acceptance through exact body completion. */
  transferMs: number;
  /** Body bytes divided by transferMs; null when the clock cannot resolve it. */
  averageBytesPerSecond: number | null;
  chunkCount: number;
  largestChunkBytes: number;
}

export class ProtocolError_ extends Error {
  constructor(public readonly detail: ProtocolError) {
    super(detail.message);
    this.name = "ProtocolError";
  }
}

export class AssetPreviewError_ extends Error {
  constructor(
    public readonly detail: AssetPreviewError,
    public readonly status: number,
    public readonly sourceBytes?: number,
  ) {
    super(previewErrorMessage(detail, sourceBytes));
    this.name = "AssetPreviewError";
  }
}

export class ConnectionOutcomeUnknownError extends Error {
  constructor(public readonly close?: CloseReason) {
    const detail = describeClose(close);
    super(`the connection was lost after the request was sent${detail}; its outcome is unknown`);
    this.name = "ConnectionOutcomeUnknownError";
  }
}

export class ClientRequestTimeoutError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ClientRequestTimeoutError";
  }
}

export class ClientRequestTooLargeError extends Error {
  constructor() {
    super("request is too large for the data-plane RPC exchange");
    this.name = "ClientRequestTooLargeError";
  }
}

export class ClientQueueFullError extends Error {
  constructor() {
    super("too many requests are already waiting for this peer");
    this.name = "ClientQueueFullError";
  }
}

interface Recovery {
  resync: Promise<void> | null;
  needsResync: boolean;
  initializing: boolean;
  retry: ReturnType<typeof setTimeout> | null;
  retryDelay: number;
}
export interface CatalogHandlers {
  known(): {sessions: CatalogKnownSession[]; workspaces: CatalogKnownWorkspace[]};
  onBatch(batch: CatalogBatch): void;
  onUnavailable(error?: unknown): void;
}
interface CatalogSubscription extends Recovery {
  handlers: CatalogHandlers;
  stream: DataStream | null;
  reject?: (error: unknown) => void;
  resolveReady: () => void;
  rejectReady: (error: unknown) => void;
}
interface Subscription extends Recovery {
  seq: number;
  onEvent(event: SequencedEvent): void;
  onResync(snapshot: unknown, replayed: SequencedEvent[], reset: boolean): void;
  onView?(reply: Reply): void;
  onViewError?(problem: string): void;
  stopViews?: () => void;
  expandLastRound: boolean;
  recentRounds?: number;
}

type TerminalRequest =
  | { type: "pty.open"; payload: Omit<Extract<PtyAttach, { type: "open" }>, "type"> }
  | { type: "pty.attach"; payload: { ptyId: string } }
  | { type: "pty.write"; payload: { ptyId: string; data: string } }
  | { type: "pty.resize"; payload: { ptyId: string; cols: number; rows: number } }
  | { type: "pty.close"; payload: { ptyId: string } };

type ClientRequest = Request | TerminalRequest;

interface TerminalStream {
  endpoint: DataEndpoint;
  stream: DataStream;
  ready: Promise<string>;
  ended: boolean;
  sequence: number;
  answers: Map<number, { resolve(): void; reject(error: unknown): void }>;
}

interface PendingCall {
  id: string;
  operation: string;
  queuedAt: number;
  request: ClientRequest;
  bytes: number;
  resolve(value: Reply | undefined): void;
  reject(error: unknown): void;
  queueTimer: ReturnType<typeof setTimeout> | null;
  started: boolean;
  deadline?: number;
}

/**
 * Business client over protocol v3. WebSocket/Fabric/RTC are only carriers;
 * RPC, events and Preview each use independent E2EE logical streams.
 */
export class Client {
  private bulkDial: ProtocolDial | undefined;
  private dataChannelEnabled: boolean;
  private bulkClient: Client | null = null;
  private bulkReady: Promise<Client | null> | null = null;
  private bulkRetryAt = 0;
  private readonly bulkSubscriptions = new Map<string, symbol>();
  private socket: WebSocketLike | null = null;
  private fabricLink: FabricDataLink | null = null;
  private dialingTransport = false;
  private endpoint: DataEndpoint | null = null;
  private endpointLifecycleCleanup: (() => void) | null = null;
  private epoch: symbol | null = null;
  private activeChannelCredential: HostedChannelCredential | undefined;
  private activeLocalServerProof: LocalServerProof | undefined;
  private activeFabricRouteTicket: string | undefined;
  private readonly queue: PendingCall[] = [];
  private readonly active = new Set<PendingCall>();
  private pendingBytes = 0;
  private readonly subscriptions = new Map<string, Subscription>();
  private readonly terminals = new Map<string, TerminalStream>();
  private readonly liveStreams = new Map<string, DataStream>();
  private catalog: CatalogSubscription | null = null;
  private readonly stateListeners = new Set<(state: ConnectionState) => void>();
  private readonly rtcListeners = new Set<(state: RtcState) => void>();
  private readonly ptyListeners = new Set<(ptyId: string, data: string | null) => void>();
  private readonly processListeners = new Set<(rows: BackgroundProcess[]) => void>();
  private stopProcessesSync: (() => void) | undefined;
  private lastProcesses: BackgroundProcess[] | undefined;
  private readonly agentsListeners = new Set<(agents: AgentInfo[]) => void>();
  private stopAgentsSync: (() => void) | undefined;
  private state: ConnectionState = "connecting";
  private stopped = false;
  private attempt = 0;
  private connectTimer: ReturnType<typeof setTimeout> | null = null;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private readyAt: number | null = null;
  private revivedAt: number | null = null;
  private authorizationExpiresAt: string | undefined;
  private authorizationTimer: ReturnType<typeof setTimeout> | null = null;
  private renewalAbort: AbortController | null = null;
  private redialTimer: ReturnType<typeof setTimeout> | null = null;
  private redialAbort: AbortController | null = null;
  private redialGeneration = 0;
  private redialing = false;
  private heartbeatTimer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatInFlight = false;
  private lifecycleCleanup: (() => void) | null = null;
  private lastClose: CloseReason | undefined;
  private rtcEnabled: boolean;
  private rtcState_: RtcState;
  private rtcFailure_: RtcFailure | null = null;
  private rtcLink: RtcDataLink | null = null;
  private rtcRetryTimer: ReturnType<typeof setTimeout> | null = null;
  private rtcRetryDelay = 1000;
  private rtcFailures = 0;
  private rtcPaused = false;
  private reconnectCause: "page-resume" | null = null;
  private rtcGeneration = 0;
  private rtcNegotiating = false;
  private connectionEpoch = 0;
  private connectionAttemptId: string | null = null;
  private carrier: "websocket" | "fabric" | null = null;
  private businessCodec: ProtocolCodec = protocolCodec(WEB_PROTOCOL_VERSION);

  failure: ProtocolError | null = null;
  identity: HelloResult | null = null;

  constructor(private readonly options: ClientOptions) {
    this.dataChannelEnabled = options.separateDataChannel !== false;
    this.bulkDial = options.separateDataChannel === false ? undefined : options.bulk;
    this.activeChannelCredential = options.channelCredential;
    this.authorizationExpiresAt = options.fabricAuthorizationExpiresAt;
    this.activeLocalServerProof = options.localServerProof;
    this.activeFabricRouteTicket = options.fabricRouteTicket ?? embeddedFabricRoute(options.url);
    this.rtcEnabled = options.rtcEnabled !== false;
    this.rtcState_ = this.rtcEnabled ? "standby" : "disabled";
  }

  get connectionState(): ConnectionState {
    return this.state;
  }

  /** Stable diagnostic identity across carrier changes; never a recovery credential. */
  get logicalConnectionId(): string | null { return this.endpoint?.logicalId ?? null; }

  /** The adopted carrier, including while its activation is finishing. */
  get activePath() { return this.endpoint?.activePath ?? null; }

  get lastCloseReason(): CloseReason | undefined {
    return this.lastClose;
  }

  get rtcState(): RtcState {
    return this.rtcState_;
  }

  get rtcFailure(): RtcFailure | null {
    return this.rtcFailure_;
  }

  onStateChange(listener: (state: ConnectionState) => void): () => void {
    this.stateListeners.add(listener);
    return () => this.stateListeners.delete(listener);
  }

  onRtcStateChange(listener: (state: RtcState) => void): () => void {
    this.rtcListeners.add(listener);
    return () => this.rtcListeners.delete(listener);
  }

  /** Background directory leases keep only the control carrier warm. */
  setDataChannelEnabled(enabled: boolean): void {
    enabled = enabled && this.options.separateDataChannel !== false;
    if (this.dataChannelEnabled === enabled) return;
    this.dataChannelEnabled = enabled;
    if (!enabled) {
      this.bulkClient?.close();
      this.bulkClient = null;
      this.bulkSubscriptions.clear();
    } else {
      this.bulkRetryAt = 0;
      if (this.state === "ready") void this.prepareDataChannel();
    }
  }

  setRtcEnabled(enabled: boolean): void {
    this.bulkClient?.setRtcEnabled(enabled);
    if (this.rtcEnabled === enabled) return;
    this.rtcEnabled = enabled;
    if (!enabled) {
      this.closeRtc();
      this.rtcFailure_ = null;
      this.setRtcState("disabled");
      return;
    }
    this.rtcPaused = false;
    this.rtcFailures = 0;
    this.rtcRetryDelay = 1000;
    this.setRtcState("standby");
    if (this.endpoint && this.epoch && this.identity && this.state === "ready") {
      void this.startRtc(this.endpoint, this.epoch);
    }
  }

  onPty(listener: (ptyId: string, data: string | null) => void): () => void {
    this.ptyListeners.add(listener);
    return () => this.ptyListeners.delete(listener);
  }

  onFileTree(
    workspaceId: string, path: string | null,
    onChange: (tree: FileNode) => void, onError: (problem: string) => void,
  ): () => void {
    return this.followSync("file-tree", objects => readObservedView(objects, fileTreeFromSync, onChange, onError), {
      query: { workspaceId, path, depth: 1 }, onError,
    });
  }

  onGitStatus(
    workspaceId: string,
    onChange: (status: GitStatus) => void, onError: (problem: string) => void,
  ): () => void {
    return this.followSync("git-status", objects => readObservedView(objects, rows => viewData("git-status", rows, "gitStatus"), onChange, onError), {
      query: { workspaceId }, onError,
    });
  }

  onHub(listener: (status: HubStatus) => void): () => void {
    return this.followSync("hub-status", objects => {
      const reply = readViewReply("hub-status", objects);
      if (reply.type === "hubStatus") listener(reply.data);
    });
  }

  onDevices(listener: (view: Extract<Reply, { type: "devices" }>["data"]) => void): () => void {
    return this.followSync("devices", objects => {
      const reply = readViewReply("devices", objects);
      if (reply.type === "devices") listener(reply.data);
    });
  }

  onSettings(listener: (settings: Settings) => void): () => void {
    return this.followSync("settings", objects => {
      const reply = readViewReply("settings", objects);
      if (reply.type === "settings") listener(reply.data);
    });
  }

  onUpdateDownload(listener: (download: UpdateDownload) => void): () => void {
    return this.followSync("update", objects => listener(objects.get("download") as UpdateDownload));
  }

  onBackgroundProcesses(listener: (processes: BackgroundProcess[]) => void): () => void {
    this.processListeners.add(listener);
    const last = this.lastProcesses;
    if (last) this.callListener(() => listener(last));
    this.stopProcessesSync ??= this.followSync("processes", objects => {
      const rows = viewData("processes", objects, "processes");
      this.lastProcesses = rows;
      for (const receive of this.processListeners) this.callListener(() => receive(rows));
    });
    return () => {
      this.processListeners.delete(listener);
      if (this.processListeners.size === 0) {
        this.stopProcessesSync?.();
        this.stopProcessesSync = undefined;
        this.lastProcesses = undefined;
      }
    };
  }

  onAgents(listener: (agents: AgentInfo[]) => void): () => void {
    this.agentsListeners.add(listener);
    this.stopAgentsSync ??= this.followSync("agents", objects => {
      const agents = viewData("agents", objects, "agents");
      for (const notify of this.agentsListeners) this.callListener(() => notify(agents));
    });
    return () => {
      this.agentsListeners.delete(listener);
      if (this.agentsListeners.size === 0) {
        this.stopAgentsSync?.();
        this.stopAgentsSync = undefined;
      }
    };
  }

  /** Watch one source-owned view. Closing the stream releases the source. */
  followSync(
    scope: string,
    onChange: (objects: ReadonlyMap<string, unknown>, initial: boolean) => void,
    options?: { query: unknown; onError(problem: string): void },
  ): () => void {
    let cache = new Map<string, unknown>();
    let known: string | null = null;
    let stream: DataStream | null = null;
    let retry: ReturnType<typeof setTimeout> | undefined;
    const stopStream = () => {
      const active = stream;
      stream = null;
      active?.reset(DataReset.Cancelled);
      clearTimeout(retry);
    };
    const connect = () => {
      if (stream || this.stopped || this.connectionState !== "ready" || !this.identity) return;
      const request: SyncRead = { scope, watch: true, known, query: options?.query };
      const body = encoder.encode(JSON.stringify(request));
      const active = this.requireReadyEndpoint().open({
        version: DATA_PLANE_VERSION, method: "sync", metadata: { watch: true }, bodyLength: body.byteLength,
      });
      stream = active;
      let initial = true;
      const consume = async () => {
        const maximum = isSessionRead(scope) ? MAX_SYNC_READ_BYTES : MAX_SYNC_MESSAGE_BYTES;
        let staged = cache;
        for await (const { batch, bytes, first } of this.readSync(active, body, maximum)) {
          if (stream !== active) return;
          this.diagnostic("operation", {
            operation: "sync.receive", phase: "finish", scope, version: batch.version,
            baseVersion: batch.baseVersion ?? null, complete: batch.complete, responseBytes: bytes,
          });
          if (initial && !batch.reset && (known === null || batch.version !== known || batch.ops.length || !batch.complete)) {
            throw new DataPlaneError("sync confirmation has no matching cached version");
          }
          if (!initial && batch.baseVersion !== known) {
            throw new DataPlaneError("sync patch base does not match the last applied version");
          }
          if (first) staged = batch.reset ? new Map() : new Map(cache);
          applySyncPart(staged, batch);
          if (!batch.complete) continue;
          cache = staged;
          known = batch.version;
          this.callListener(() => onChange(cache, initial));
          initial = false;
        }
        if (stream === active) throw new DataPlaneError("sync stream ended");
      };
      void consume().catch((error: unknown) => {
        if (stream !== active) return;
        stopStream();
        this.report(error);
        options?.onError(error instanceof Error ? error.message : String(error));
        if (!(error instanceof ProtocolError_)) retry = setTimeout(connect, 500);
      });
    };
    const unbind = this.onStateChange(state => {
      if (state === "ready") connect();
      else stopStream();
    });
    connect();
    return () => { unbind(); stopStream(); };
  }

  onAgentRequests(listener: (requests: AgentUserRequest[], initial: boolean) => void): () => void {
    return this.followSync("agent-requests", (objects, initial) =>
      listener(viewData("agent-requests", objects, "agentRequests"), initial));
  }

  connect(): void {
    if (this.stopped || this.socket || this.fabricLink || this.dialingTransport || this.redialing) return;
    this.attachLifecycle();
    this.clearRetryTimer();
    // `attempt` is reset after a healthy grace period, so it cannot tell an
    // initial dial from a later carrier loss. A restarted local daemon needs
    // a newly issued endpoint proof on its very first reconnect too.
    if (this.connectionEpoch === 0 || !this.options.redial) {
      this.dial({
        url: this.options.url,
        channelCredential: this.activeChannelCredential,
        localServerProof: this.activeLocalServerProof,
        fabricRouteTicket: this.activeFabricRouteTicket,
        fabricAuthorizationExpiresAt: this.authorizationExpiresAt,
      });
      return;
    }
    this.redial();
  }

  close(): void {
    if (this.stopped && this.state === "closed") return;
    this.stopped = true;
    for (const sessionId of this.liveStreams.keys()) this.closeLive(sessionId);
    for (const terminal of this.terminals.values()) terminal.stream.reset(DataReset.Cancelled);
    this.terminals.clear();
    this.bulkClient?.close();
    this.bulkClient = null;
    this.bulkSubscriptions.clear();
    this.renewalAbort?.abort();
    this.renewalAbort = null;
    this.redialGeneration += 1;
    this.redialAbort?.abort();
    this.redialAbort = null;
    this.redialing = false;
    this.clearTimers();
    if (this.catalog) {
      if (this.catalog.retry) clearTimeout(this.catalog.retry);
      this.catalog.stream?.reset(DataReset.Cancelled);
      this.catalog.reject?.(new Error("directory connection closed"));
      this.catalog.rejectReady(new Error("directory connection closed"));
      this.callListener(() => this.catalog?.handlers.onUnavailable());
      this.catalog = null;
    }
    for (const subscription of this.subscriptions.values()) {
      subscription.stopViews?.();
      if (subscription.retry !== null) clearTimeout(subscription.retry);
      subscription.retry = null;
    }
    this.detachLifecycle();
    const endpoint = this.endpoint;
    const socket = this.socket;
    const fabricLink = this.fabricLink;
    this.endpoint = null;
    this.socket = null;
    this.fabricLink = null;
    this.dialingTransport = false;
    this.epoch = null;
    this.closeRtc();
    this.endpointLifecycleCleanup?.(); this.endpointLifecycleCleanup = null;
    if (endpoint) endpoint.close("client closed");
    else { socket?.close(1000, "client closed"); fabricLink?.close(); }
    this.rejectQueued(new Error("the connection was closed"));
    this.setState("closed");
  }

  async call(request: ClientRequest, options: { timeoutMs?: number } = {}): Promise<Reply | undefined> {
    if (options.timeoutMs !== undefined && (!Number.isFinite(options.timeoutMs) || options.timeoutMs <= 0)) throw new Error("request deadline must be positive");
    // Decide before opening an operation. A failed operation is never retried
    // on another owner: it may already have executed on the daemon.
    if (this.dataChannelEnabled && this.bulkDial && /^(file\.(read|write)|session\.(get|export|import))$/.test(request.type)) {
      const body = await this.prepareDataChannel();
      if (body !== this) return body.call(request, options);
    }
    const operation = request.type;
    const id = diagnosticId("op");
    const queuedAt = this.now();
    const serializedRequest = JSON.stringify(request);
    const bytes = encoder.encode(serializedRequest).byteLength;
    if (bytes > MAX_RPC_BODY_BYTES) {
      this.diagnostic("operation", {
        operation,
        requestId: id,
        phase: "rejected",
        outcome: "too-large",
        requestBytes: bytes,
      });
      throw new ClientRequestTooLargeError();
    }
    if (
      this.queue.length + this.active.size >= (this.options.maxPendingRequests ?? 128) ||
      this.pendingBytes + bytes > (this.options.maxPendingBytes ?? 16 * 1024 * 1024)
    ) {
      this.diagnostic("operation", {
        operation,
        requestId: id,
        phase: "rejected",
        outcome: "queue-full",
        requestBytes: bytes,
      });
      throw new ClientQueueFullError();
    }
    if (!this.endpoint && this.queue.length >= (this.options.maxQueuedRequests ?? 128)) {
      this.diagnostic("operation", {
        operation,
        requestId: id,
        phase: "rejected",
        outcome: "queue-full",
        requestBytes: bytes,
      });
      throw new ClientQueueFullError();
    }
    return new Promise<Reply | undefined>((resolve, reject) => {
      const pending: PendingCall = {
        id,
        operation,
        queuedAt,
        // Keep the admitted JSON and its byte charge together. Callers may
        // reuse their object while this request waits for an execution slot.
        // The negotiated protocol codec still runs when the call starts.
        request: JSON.parse(serializedRequest) as ClientRequest,
        bytes,
        resolve,
        reject,
        queueTimer: null,
        started: false,
        deadline: options.timeoutMs === undefined ? undefined : queuedAt + options.timeoutMs,
      };
      this.pendingBytes += bytes;
      const endpoint = this.state === "ready" ? this.requestEndpoint() : null;
      const epoch = endpoint ? this.epoch : null;
      if (endpoint && epoch && this.canStartCall(pending)) {
        this.startCall(pending, endpoint, epoch);
      } else {
        pending.queueTimer = setTimeout(() => {
          const index = this.queue.indexOf(pending);
          if (index < 0) return;
          this.queue.splice(index, 1);
          this.release(pending);
          this.diagnostic("operation", {
            operation,
            requestId: id,
            phase: "finish",
            outcome: "queue-timeout",
            queueMs: Math.round(this.now() - queuedAt),
            requestBytes: bytes,
          });
          reject(new ClientRequestTimeoutError("the request waited too long for admission"));
        }, Math.min(options.timeoutMs ?? Infinity, this.options.maxQueueAgeMs ?? 30_000));
        this.queue.push(pending);
      }
    });
  }

  async preview(workspaceHandle: string, path: string, representation: AssetPreviewRepresentation = "original", signal?: AbortSignal): Promise<AssetPreviewResult> {
    if (signal?.aborted) throw new DOMException("Preview cancelled", "AbortError");
    if (representation !== "original" && !this.identity?.features?.includes("asset.preview.image.v1")) {
      throw new DataPlaneError("当前设备不支持图片缩略图预览");
    }
    const deadline = this.now() + PREVIEW_HEAD_TIMEOUT_MS;
    return this.previewAttempt(workspaceHandle, path, representation, deadline, signal);
  }

  private async previewAttempt(workspaceHandle: string, path: string, representation: AssetPreviewRepresentation, deadline: number, signal?: AbortSignal): Promise<AssetPreviewResult> {
    if (signal?.aborted) throw new DOMException("Preview cancelled", "AbortError");
    if (representation !== "original" && !this.identity?.features?.includes("asset.preview.image.v1")) {
      throw new DataPlaneError("当前设备不支持图片缩略图预览");
    }
    if (isMachinePath(path) && !this.identity?.features?.includes("asset.preview.machine-file.v1")) {
      throw new DataPlaneError("当前设备尚不支持机器绝对路径预览，请更新源设备或使用原项目链接");
    }
    const remaining = deadline - this.now();
    if (remaining <= 0) throw new ClientRequestTimeoutError("asset preview response head timed out");
    const body = await this.prepareDataChannel();
    const endpoint = body.requireReadyEndpoint();
    const requestId = diagnosticId("preview");
    const started = this.now();
    const transport = this.transportFor(endpoint);
    this.diagnostic("operation", {
      operation: "asset.preview",
      requestId,
      phase: "start",
      transport,
      path,
    });
    const stream = endpoint.open({
      version: DATA_PLANE_VERSION,
      method: "asset.preview",
      metadata: {
        source: isMachinePath(path)
          ? { kind: "machineFile", absolutePath: path }
          : { kind: "workspaceFile", workspaceHandle, path },
        ...(representation !== "original" ? { representation } : {}),
        diagnosticId: requestId,
      },
      bodyLength: 0,
    });
    const cancel = () => stream.reset(DataReset.Cancelled);
    signal?.addEventListener("abort", cancel, { once: true });
    if (signal?.aborted) cancel();
    const operation = (async () => {
      const observed = {
        firstByteAt: null as number | null,
        chunkCount: 0,
        largestChunkBytes: 0,
      };
      const head = await withTimeout(
        (async () => {
          await stream.finish();
          return stream.responseHead;
        })(),
        remaining,
        "asset preview response head timed out",
        () => stream.reset(DataReset.Timeout),
      );
      if (head.status !== 200) {
        const metadata = asRecord(head.metadata);
        throw new AssetPreviewError_(
          previewError(metadata.error),
          head.status,
          typeof metadata.sourceBytes === "number" ? metadata.sourceBytes : undefined,
        );
      }
      if (
        typeof head.bodyLength !== "number" ||
        !Number.isSafeInteger(head.bodyLength) ||
        head.bodyLength < 0 ||
        head.bodyLength > MAX_PREVIEW_BYTES
      ) {
        stream.reset(DataReset.TooLarge);
        throw new AssetPreviewError_("tooLarge", 413, head.bodyLength);
      }
      const metadata = previewMetadata(head.metadata);
      if (representation !== "original" &&
          (metadata.kind !== "image" || metadata.representation !== representation ||
           !metadata.width || !metadata.height ||
           Math.max(metadata.width, metadata.height) > (representation === "image-128" ? 128 : 1024) ||
           head.bodyLength > 12 * 1024 * 1024)) {
        stream.reset(DataReset.ProtocolViolation);
        throw new DataPlaneError("the daemon did not return the requested image representation");
      }
      const bodyStarted = this.now();
      const now = () => this.now();
      const measuredBody = (async function* () {
        for await (const chunk of stream.body()) {
          const at = now();
          if (chunk.byteLength > 0 && observed.firstByteAt === null) {
            observed.firstByteAt = at;
          }
          observed.chunkCount += 1;
          observed.largestChunkBytes = Math.max(
            observed.largestChunkBytes,
            chunk.byteLength,
          );
          yield chunk;
        }
      })();
      const bytes = await collectBodyExact(measuredBody, head.bodyLength, MAX_PREVIEW_BYTES, {
        stallTimeoutMs: PREVIEW_STALL_TIMEOUT_MS,
        onStall: () => stream.reset(DataReset.Timeout),
        stallError: () => new ClientRequestTimeoutError("asset preview stalled"),
      });
      if (
        bytes.byteLength !== head.bodyLength ||
        (representation === "original" && metadata.sourceBytes !== bytes.byteLength)
      ) {
        throw new DataPlaneError("the preview body does not match its exact metadata");
      }
      const finished = this.now();
      const elapsedMs = Math.max(0, finished - started);
      const transferMs = Math.max(0, finished - bodyStarted);
      return {
        metadata,
        bytes,
        transfer: {
          transport,
          responseBytes: bytes.byteLength,
          elapsedMs,
          firstByteMs:
            observed.firstByteAt === null
              ? null
              : Math.max(0, observed.firstByteAt - started),
          transferMs,
          averageBytesPerSecond:
            bytes.byteLength > 0 && transferMs > 0
              ? (bytes.byteLength * 1_000) / transferMs
              : null,
          chunkCount: observed.chunkCount,
          largestChunkBytes: observed.largestChunkBytes,
        },
      };
    })();
    try {
      const result = await operation;
      this.diagnostic("operation", {
        operation: "asset.preview",
        requestId,
        phase: "finish",
        outcome: "ok",
        transport,
        path,
        durationMs: Math.round(this.now() - started),
        responseBytes: result.bytes.byteLength,
        firstByteMs: result.transfer.firstByteMs,
        transferMs: Math.round(result.transfer.transferMs),
        averageBytesPerSecond:
          result.transfer.averageBytesPerSecond === null
            ? null
            : Math.round(result.transfer.averageBytesPerSecond),
        chunks: result.transfer.chunkCount,
        largestChunkBytes: result.transfer.largestChunkBytes,
      });
      return result;
    } catch (error) {
      const failure = signal?.aborted ? new DOMException("Preview cancelled", "AbortError") : error;
      this.diagnostic("operation", {
        operation: "asset.preview",
        requestId,
        phase: "finish",
        outcome: errorName(failure),
        transport,
        path,
        durationMs: Math.round(this.now() - started),
      });
      throw failure;
    } finally {
      signal?.removeEventListener("abort", cancel);
    }
  }

  /** Fetches only the daemon's bounded allowlisted ring, never its raw log. */
  async diagnostics(): Promise<SupportDiagnostics> {
    const reply = await this.call({ type: "diagnostics.snapshot" });
    if (reply?.type !== "diagnostics") {
      throw new Error(`unexpected reply to diagnostics.snapshot: ${reply?.type}`);
    }
    return reply.data;
  }

  /**
   * Opens the Qwen3-ASR speech stream. The community model runtime terminates
   * at a user device; this logical stream can travel over loopback, Fabric or
   * RTC without exposing runtime-specific transport to the UI.
   */
  /** Public, permission-gated service Preview stream. Targets are daemon registrations. */
  openServicePreview(request: { workspaceHandle: string; entryPath: string; operation: "describe" | "connect" | "ice"; runId?: string; allowTurn?: boolean }, options: { policy: "relay-allowed" | "direct-only" } = { policy: "direct-only" }): DataStream {
    const direct = request.operation === "describe" || options.policy === "relay-allowed" || this.identity?.transport === "loopback" ? this.endpoint : this.rtcLink?.endpoint;
    if (this.state !== "ready" || !direct || direct.state !== "open") throw new DataPlaneError("the service requires an available direct connection");
    return direct.open({
      version: DATA_PLANE_VERSION,
      method: "service.preview",
      metadata: request,
      ...(request.operation !== "connect" ? { bodyLength: 0, timeoutMs: 10_000 } : {}),
    });
  }

  openSpeechStream(): DataStream {
    return this.requireReadyEndpoint().open({
      version: DATA_PLANE_VERSION,
      method: "speech.transcribe",
      metadata: null,
    });
  }

  /**
   * Opens the daemon `shell.run` stream. argv is a list, never a command line;
   * the request body is the command's already-decided standard input.
   * The same method the CLI publishes as `genet shell`.
   */
  openShellStream(request: {
    workspaceId: string;
    argv: string[];
    cwd?: string | null;
    env?: Record<string, string>;
    timeoutMs?: number | null;
  }): DataStream {
    return (this.bulkClient?.connectionState === "ready" ? this.bulkClient : this).requireReadyEndpoint().open({
      version: DATA_PLANE_VERSION,
      method: "shell.run",
      metadata: {
        workspaceId: request.workspaceId,
        argv: request.argv,
        cwd: request.cwd ?? null,
        env: request.env ?? {},
        timeoutMs: request.timeoutMs ?? null,
      },
    });
  }

  /** One directory scope on each control peer. The directory owns cached rows. */
  followCatalog(handlers: CatalogHandlers): {ready: Promise<void>; stop(): void} {
    if (this.catalog) throw new Error("this client already has a directory consumer");
    let resolveReady!: () => void;
    let rejectReady!: (error: unknown) => void;
    const ready = new Promise<void>((resolve, reject) => { resolveReady = resolve; rejectReady = reject; });
    const subscription: CatalogSubscription = {
      handlers, stream: null, resync: null, needsResync: true, initializing: false,
      retry: null, retryDelay: 250, resolveReady, rejectReady,
    };
    this.catalog = subscription;
    void this.repairCatalog();
    return { ready, stop: () => {
      if (this.catalog !== subscription) return;
      this.catalog = null;
      this.diagnostic("operation", { operation: "catalog.sync", phase: "stop" });
      if (subscription.retry) clearTimeout(subscription.retry);
      const cancelled = new DOMException("Cancelled", "AbortError");
      subscription.stream?.reset(DataReset.Cancelled);
      subscription.reject?.(cancelled);
      subscription.rejectReady(cancelled);
    } };
  }

  async refreshCatalog(): Promise<void> {
    if (this.catalog?.resync) await this.catalog.resync;
    else await this.repairCatalog();
  }

  private async repairCatalog(): Promise<void> {
    const subscription = this.catalog;
    if (!subscription || this.stopped) return;
    subscription.needsResync = true;
    if (subscription.resync || this.state !== "ready") return;
    if (subscription.retry) clearTimeout(subscription.retry);
    subscription.retry = null;
    subscription.needsResync = false;
    subscription.initializing = true;
    subscription.stream?.reset(DataReset.Cancelled);
    subscription.stream = null;
    this.callListener(() => subscription.handlers.onUnavailable());
    const requestId = diagnosticId("catalog");
    const repair = (async () => {
      let finish!: () => void;
      const complete = new Promise<void>((resolve, reject) => { finish = resolve; subscription.reject = reject; });
      void complete.catch(() => {});
      const deadline = setTimeout(() => subscription.reject?.(new ClientRequestTimeoutError("directory snapshot exceeded total budget")), 180_000);
      let stalled: ReturnType<typeof setTimeout>;
      const progress = () => {
        clearTimeout(stalled);
        stalled = setTimeout(() => subscription.reject?.(new ClientRequestTimeoutError("directory snapshot stopped making progress")), 45_000);
      };
      progress();
      try {
        const request: SyncRead = { scope: "directory", watch: true, known: null,
          knownItems: directorySyncHints(subscription.handlers.known()) };
        const body = encoder.encode(JSON.stringify(request));
        if (body.byteLength > MAX_SYNC_MESSAGE_BYTES) throw new ClientRequestTooLargeError();
        const stream = this.requireReadyEndpoint().open({
          version: DATA_PLANE_VERSION, method: "sync", metadata: { watch: true }, bodyLength: body.byteLength,
        });
        subscription.stream = stream;
        this.diagnostic("operation", { operation: "catalog.sync", requestId, phase: "start", requestBytes: body.byteLength });
        void this.readDirectory(stream, body, requestId, subscription, progress, finish).catch((error: unknown) => {
          if (subscription.stream !== stream || this.catalog !== subscription) return;
          subscription.stream = null;
          stream.reset(DataReset.Cancelled);
          if (subscription.initializing) subscription.reject?.(error);
          else {
            this.callListener(() => subscription.handlers.onUnavailable(error));
            void this.repairCatalog();
          }
        });
        await complete;
        subscription.retryDelay = 250;
        this.diagnostic("operation", { operation: "catalog.sync", requestId, phase: "finish", outcome: "ok" });
      } catch (error) {
        if (this.catalog !== subscription || this.stopped) return;
        subscription.stream?.reset(DataReset.Cancelled);
        subscription.stream = null;
        subscription.initializing = false;
        const refused = error instanceof ProtocolError_ &&
          ["unauthenticated", "unauthorized", "forbidden", "badRequest", "notFound"].includes(error.detail.code);
        subscription.needsResync = !refused && !(error instanceof ClientRequestTooLargeError) &&
          !String(error).includes("directory capacity") && !this.failure;
        if (!subscription.needsResync) subscription.rejectReady(error);
        this.diagnostic("operation", { operation: "catalog.sync", requestId, phase: "finish", outcome: "error" });
        this.callListener(() => subscription.handlers.onUnavailable(error));
      } finally {
        clearTimeout(deadline);
        clearTimeout(stalled!);
        subscription.reject = undefined;
      }
    })();
    subscription.resync = repair;
    try { await repair; }
    finally {
      if (subscription.resync === repair) subscription.resync = null;
      if (subscription.needsResync) this.retryRecovery(subscription, () => this.catalog === subscription, () => { void this.repairCatalog(); });
    }
  }

  private async readDirectory(
    stream: DataStream, body: Uint8Array, requestId: string, subscription: CatalogSubscription,
    progress: () => void, finish: () => void,
  ): Promise<void> {
    let initial = true;
    let revision: number | undefined;
    const bases: Parameters<typeof directoryBatchFromSync>[1] = new Map();
    for await (const { batch: message, bytes, first } of this.readSync(stream, body)) {
      if (this.catalog !== subscription || subscription.stream !== stream) return;
      const batch = directoryBatchFromSync(message, bases, initial, first, revision);
      revision = batch.revision;
      if (initial) progress();
      this.diagnostic("operation", { operation: "catalog.receive", requestId, phase: "finish", outcome: "ok",
        snapshot: batch.snapshot, complete: batch.complete, revision: batch.revision, previousRevision: batch.previousRevision,
        summaryRows: batch.sessions.length, workspaceRows: batch.workspaces.length, removedRows: batch.removedSessions.length, patchRows: message.ops.filter(op => op.op === "patch").length, responseBytes: bytes });
      this.callListener(() => subscription.handlers.onBatch(batch));
      if (initial && batch.complete) {
        initial = false;
        subscription.initializing = false;
        finish();
        subscription.resolveReady();
      }
    }
    throw new DataPlaneError("directory sync stream ended");
  }

  async subscribe(
    sessionId: string,
    handlers: Pick<Subscription, "onEvent" | "onResync" | "onView" | "onViewError">,
    options: { expandLastRound?: boolean; recentRounds?: number } = {},
  ): Promise<{ snapshot: unknown; replayed: SequencedEvent[]; reset: boolean }> {
    const body = this.bulkSubscriptions.has(sessionId) && this.bulkClient
      ? this.bulkClient : this.subscriptions.has(sessionId) ? this : await this.prepareDataChannel();
    if (body !== this) {
      const attempt = Symbol("body-subscription");
      this.bulkSubscriptions.set(sessionId, attempt);
      try { return await body.subscribe(sessionId, handlers, options); }
      catch (error) {
        if (this.bulkSubscriptions.get(sessionId) === attempt) this.bulkSubscriptions.delete(sessionId);
        throw error;
      }
    }
    const subscription: Subscription = {
      seq: 0,
      ...handlers,
      resync: null,
      needsResync: false,
      initializing: true,
      retry: null,
      retryDelay: 250,
      expandLastRound: options.expandLastRound ?? true,
      recentRounds: options.recentRounds,
    };
    const previous = this.subscriptions.get(sessionId);
    if (previous?.retry != null) clearTimeout(previous.retry);
    previous?.stopViews?.();
    this.subscriptions.set(sessionId, subscription);
    const connection = this.connectionEpoch;
    const reply = await this.call({
      type: "subscribe",
      payload: { sessionId, expandLastRound: subscription.expandLastRound, recentRounds: subscription.recentRounds },
    }).catch((error: unknown) => {
      if (this.subscriptions.get(sessionId) === subscription) this.subscriptions.delete(sessionId);
      throw error;
    });
    if (this.subscriptions.get(sessionId) !== subscription || connection !== this.connectionEpoch || reply?.type !== "subscribed") {
      if (this.subscriptions.get(sessionId) === subscription) this.subscriptions.delete(sessionId);
      throw new Error(`unexpected reply to subscribe: ${reply?.type ?? "none"}`);
    }
    this.acceptCheckpoint(subscription, reply.data);
    subscription.initializing = false;
    // Let the caller install the initial snapshot before delivering a repair.
    if (subscription.needsResync) this.retrySubscription(sessionId, subscription, 0);
    if (handlers.onView) {
      const onError = (problem: string) => handlers.onViewError?.(problem);
      const sources = [
        ["session.drafts", { sessionId }],
        ["session.previewAnnotations.get", { sessionId }],
        ["round.trunk.list", { sessionId, roundId: "latest", cursor: null, limit: 20 }],
      ] as const;
      const stop = sources.map(([scope, query]) => this.followSync(
        scope, objects => handlers.onView?.(readViewReply(scope, objects)), { query, onError },
      ));
      subscription.stopViews = () => { for (const release of stop) release(); };
    }
    return { snapshot: reply.data.snapshot, replayed: reply.data.replayed, reset: reply.data.reset };
  }

  async unsubscribe(sessionId: string): Promise<void> {
    if (this.bulkSubscriptions.delete(sessionId)) {
      await this.bulkClient?.unsubscribe(sessionId);
      return;
    }
    const subscription = this.subscriptions.get(sessionId);
    if (!subscription) return;
    if (subscription?.retry != null) clearTimeout(subscription.retry);
    subscription.stopViews?.();
    this.subscriptions.delete(sessionId);
    await this.call({ type: "unsubscribe", payload: { sessionId } });
  }

  /** Warm the advertised data lane. Admission is best effort and globally bounded. */
  async prepareDataChannel(): Promise<Client> {
    if (!this.dataChannelEnabled || this.stopped || this.state !== "ready" || !this.identity || !this.bulkDial || this.options.separateDataChannel === false) return this;
    if (this.bulkClient?.connectionState === "ready") return this.bulkClient;
    if (this.bulkReady) return (await this.bulkReady) ?? this;
    // Reuse a live data companion. It owns its own reconnect and reports lost
    // in-flight operations; do not start another companion during admission.
    if (this.bulkClient || this.now() < this.bulkRetryAt) return this;
    const dial = this.bulkDial;
    let dataAttempt = 0;
    const child = new Client({
      ...this.options, ...dial, bulk: undefined, separateDataChannel: false, rtcEnabled: this.rtcEnabled,
      redial: async (signal) => {
        const next = this.options.redial ? await this.options.redial(signal) : { url: this.options.url };
        const fresh = typeof next === "string" ? { url: next } : next;
        if (fresh.bulk) return { ...fresh.bulk, bulk: undefined };
        // Authenticate a fresh endpoint without replaying any old stream.
        // Preserve the admission credential returned by the route provider.
        // Paired routes alternate so a removed tail cannot strand the body.
        if (dial.fabricRouteTicket || ++dataAttempt % 2 === 1) {
          this.diagnostic("transport", { phase: "data-node-fallback", cause: "preferred-node-unavailable" });
          return { ...fresh, bulk: undefined };
        }
        return { ...dial, bulk: undefined };
      },
      onDiagnostic: (event) => this.options.onDiagnostic?.({ ...event, detail: { ...event.detail, lane: "body" } }),
    });
    this.bulkClient = child;
    this.bulkReady = new Promise<Client | null>((resolve) => {
      let finished = false;
      let stop = () => {};
      const finish = (ready: boolean) => {
        if (finished) return;
        finished = true; clearTimeout(timer); stop();
        if (!ready) {
          child.close();
          if (this.bulkClient === child) this.bulkClient = null;
          if (!this.stopped && this.dataChannelEnabled) {
            this.bulkRetryAt = this.now() + 60_000;
            this.diagnostic("transport", { phase: "data-fallback", cause: "admission-unavailable" });
          }
        }
        resolve(ready ? child : null);
      };
      const timer = setTimeout(() => finish(false), 3000);
      stop = child.onStateChange((state) => {
        if (state === "ready") {
          // A second route must terminate on the same authenticated machine.
          finish(!this.stopped && !!this.identity && child.identity?.machineId === this.identity.machineId && child.identity?.fingerprint === this.identity.fingerprint);
        } else if (state === "closed") finish(false);
      });
      child.connect();
    });
    try { return (await this.bulkReady) ?? this; }
    finally { this.bulkReady = null; }
  }

  private dial(dial: ProtocolDial): void {
    if (Object.hasOwn(dial, "bulk") && this.options.separateDataChannel !== false) this.bulkDial = dial.bulk;
    this.activeChannelCredential = dial.channelCredential;
    this.authorizationExpiresAt = dial.fabricAuthorizationExpiresAt;
    this.activeLocalServerProof = dial.localServerProof;
    this.activeFabricRouteTicket = dial.fabricRouteTicket;
    this.connectionEpoch += 1;
    this.connectionAttemptId = diagnosticId("conn");
    this.carrier = dial.fabricRouteTicket ? "fabric" : "websocket";
    this.diagnostic("transport", {
      phase: "dial",
      transport: this.carrier,
      attempt: this.attempt,
    });
    if (dial.fabricRouteTicket) {
      this.dialFabric(dial);
      return;
    }
    let socket: WebSocketLike;
    try {
      const factory =
        this.options.socketFactory ?? ((url: string) => new WebSocket(url) as WebSocketLike);
      socket = factory(dial.url);
    } catch (error) {
      this.diagnostic("transport", {
        phase: "dial-failed",
        transport: "websocket",
        outcome: errorName(error),
      });
      this.scheduleReconnect();
      return;
    }
    if ("binaryType" in socket) socket.binaryType = "arraybuffer";
    const epoch = Symbol("data-plane-peer");
    this.socket = socket;
    this.epoch = epoch;
    this.endpoint = null;
    this.connectTimer = setTimeout(
      () => this.dropSocket(socket, epoch),
      this.options.connectTimeoutMs ?? 5_000,
    );
    socket.onopen = () => {
      if (!this.isCurrent(socket, epoch)) return;
      this.clearConnectTimer();
      void this.establish(socket, epoch).catch((error: unknown) => {
        if (!this.isCurrent(socket, epoch)) return;
        if (fatalConnectionError(error)) {
          this.failClosed(error.message);
        } else {
          this.report(error);
          this.dropSocket(socket, epoch);
        }
      });
    };
    socket.onclose = (event) => this.dropped(socket, epoch, asCloseReason(event));
    socket.onerror = () => this.dropSocket(socket, epoch);
  }

  private dialFabric(dial: ProtocolDial): void {
    const epoch = Symbol("fabric-data-peer");
    this.epoch = epoch;
    this.endpoint = null;
    this.dialingTransport = true;
    let credential: PeerCredential;
    try {
      credential = this.peerCredential();
    } catch (error) {
      this.dialingTransport = false;
      if (error instanceof PeerAuthenticationError) {
        this.failClosed(error.message);
      } else {
        this.report(error);
        this.droppedTransport(epoch);
      }
      return;
    }
    void openFabricDataLink({
      url: dial.url,
      routeTicket: dial.fabricRouteTicket!,
      credential,
      clientName: this.options.clientName,
      rtcSupported: this.rtcEnabled && rtcAvailableHere(),
      ...(this.options.socketFactory
        ? { socketFactory: this.options.socketFactory as unknown as (url: string) => import("../fabric").FabricSocketLike }
        : {}),
      onError: (error) => this.report(error),
      onDiagnostic: this.options.onDiagnostic ? detail => this.diagnostic("transport", detail) : undefined,
    }).then(
      async (link) => {
        if (!this.finishFabricDial(epoch)) {
          link.close();
          return;
        }
        this.fabricLink = link;
        this.endpoint = link.endpoint;
        this.bindEndpoint(link.endpoint, epoch);
        try {
          await this.activateEndpoint(link.endpoint, epoch);
        } catch (error) {
          if (!this.isCurrentEpoch(epoch)) return;
          if (fatalConnectionError(error)) this.failClosed(error.message);
          else {
            this.report(error);
            link.close();
            // Failed activation ends this endpoint; a later dial starts fresh.
            this.droppedTransport(epoch);
          }
        }
      },
      (error: unknown) => {
        if (!this.finishFabricDial(epoch)) return;
        this.report(error);
        // No stream exists yet; report the admission failure and redial.
        this.droppedTransport(epoch);
      },
    );
  }

  private finishFabricDial(epoch: symbol): boolean {
    // Admission may close the endpoint while the dial is pending.
    // Its close callback cannot redial until this attempt ends.
    // A callback from an older attempt must never clear a newer dial's guard.
    if (this.epoch !== null && this.epoch !== epoch) return false;
    this.dialingTransport = false;
    if (this.isCurrentEpoch(epoch)) return true;
    if (!this.endpoint) this.scheduleReconnect();
    return false;
  }

  private async establish(socket: WebSocketLike, epoch: symbol): Promise<void> {
    const credential = this.peerCredential();
    const prepared = await preparePeerHandshake(credential, {
      clientName: this.options.clientName,
      rtcSupported: this.rtcEnabled && rtcAvailableHere(),
    });
    const welcomeBytes = nextBinaryMessage(
      socket,
      this.options.helloTimeoutMs ?? 10_000,
    );
    socket.send(encoder.encode(JSON.stringify(prepared.hello)));
    const welcomeWire = await welcomeBytes;
    let welcome: PeerWelcome;
    try {
      welcome = JSON.parse(decoder.decode(welcomeWire)) as PeerWelcome;
    } catch (cause) {
      throw new PeerAuthenticationError("the daemon returned an invalid peer welcome", { cause });
    }
    let handshake;
    try {
      handshake = await prepared.complete(welcome);
    } catch (cause) {
      throw new PeerAuthenticationError("对面没有通过端到端身份验证，连接已中止", { cause });
    }
    if (!this.isCurrent(socket, epoch)) return;

    const carrier = new WebSocketRecordCarrier(socket);
    const endpoint = new DataEndpoint({
      role: "client",
      carrier,
      key: handshake.key,
      maxReceiveBytesPerStream: 64 * 1024 * 1024,
      onError: (error) => this.report(error),
      onDiagnostic: this.options.onDiagnostic ? detail => this.diagnostic("transport", detail) : undefined,
    });
    this.endpoint = endpoint;
    this.bindEndpoint(endpoint, epoch);

    await endpoint.ready();
    await this.activateEndpoint(endpoint, epoch);
  }

  private bindEndpoint(endpoint: DataEndpoint, epoch: symbol): void {
    this.endpointLifecycleCleanup?.();
    this.endpointLifecycleCleanup = endpoint.onClose((reason) => {
      if (this.endpoint !== endpoint || this.epoch !== epoch) return;
      this.report(reason);
      this.droppedTransport(epoch, closeReasonFromUnknown(reason) ?? this.lastClose);
    });
  }

  private markStableAfterGrace(): void {
    // Suspended pages run no timers, so the grace period is judged from the
    // wall clock when the next loss is scheduled.
    this.readyAt = this.now();
  }

  private async activateEndpoint(endpoint: DataEndpoint, epoch: symbol): Promise<void> {
    // Pairing is a deliberately tiny bootstrap session. The daemon permits
    // exactly one encrypted device.claim RPC and reveals identity in that
    // reply, so opening the normal identity stream here would widen
    // the invitation's authority for no product benefit.
    if (this.options.inviteCredential) {
      this.failure = null;
      this.attempt = 0;
      this.setState("ready");
      this.flushQueue(endpoint, epoch);
      return;
    }

    this.businessCodec = protocolCodec(await this.protocolIdentityOn(endpoint));
    const identity = await this.rpc(endpoint, { type: "connection.identity" });
    if (identity?.type !== "hello") {
      throw new PeerAuthenticationError("the encrypted peer identity was not returned");
    }
    if (identity.data.webProtocol !== this.businessCodec.version) {
      throw new UnsupportedBusinessProtocolError(identity.data.webProtocol, this.businessCodec.version);
    }
    this.verifyIdentity(identity.data);
    if (!this.isCurrentEpoch(epoch) || this.endpoint !== endpoint) return;
    this.identity = identity.data;
    if (!this.bulkDial && identity.data.transport === "forwarded" && this.options.credential && identity.data.dataChannelUrl && this.options.separateDataChannel !== false) {
      this.bulkDial = { url: identity.data.dataChannelUrl };
    }
    this.failure = null;
    // Completing E2EE proves identity, but not that the carrier is healthy.
    // A relay that kills every fresh channel must keep escalating backoff
    // instead of returning to a one-second reconnect loop after each Hello.
    this.markStableAfterGrace();
    this.setState("ready");
    void this.prepareDataChannel();
    this.scheduleHeartbeat();
    this.flushQueue(endpoint, epoch);
    for (const ptyId of this.terminals.keys()) {
      // A fresh logical connection may still be attached to the same running terminal.
      void this.attachTerminal(endpoint, ptyId, 10_000).ready.catch(error => this.report(error));
    }
    void this.resubscribe();
    void this.startRtc(endpoint, epoch);
  }

  private peerCredential(): PeerCredential {
    const candidates: PeerCredential[] = [];
    if (this.options.credential) {
      candidates.push({ kind: "device", ...this.options.credential });
    }
    if (this.activeChannelCredential) {
      candidates.push({ kind: "hosted", ...this.activeChannelCredential });
    }
    if (this.activeLocalServerProof) {
      if (!validLocalServerProof(this.activeLocalServerProof, this.options.now?.() ?? Date.now())) {
        throw new PeerAuthenticationError("本地 daemon 的一次性连接凭证已失效");
      }
      candidates.push({ kind: "loopback", secret: this.activeLocalServerProof.proof });
    }
    if (this.options.inviteCredential) {
      candidates.push({ kind: "invite", ...this.options.inviteCredential });
    }
    if (candidates.length !== 1 || !validPeerCredential(candidates[0]!)) {
      throw new PeerAuthenticationError("this endpoint requires exactly one valid E2EE credential");
    }
    return candidates[0]!;
  }

  private verifyIdentity(identity: HelloResult): void {
    if (typeof identity.daemonInstanceId !== "string" || !identity.daemonInstanceId) {
      throw new PeerAuthenticationError("daemon identity is missing its run identifier");
    }
    const expected = this.activeLocalServerProof;
    if (
      expected &&
      (identity.transport !== "loopback" ||
        identity.machineId !== expected.machineId ||
        identity.fingerprint !== expected.fingerprint)
    ) {
      throw new PeerAuthenticationError("本地端口返回了不匹配的 daemon 身份");
    }
  }

  private startCall(pending: PendingCall, endpoint: DataEndpoint, epoch: symbol): void {
    pending.started = true;
    if (pending.queueTimer !== null) clearTimeout(pending.queueTimer);
    pending.queueTimer = null;
    this.active.add(pending);
    const started = this.now();
    const transport = this.transportFor(endpoint);
    this.diagnostic("operation", {
      ...diagnosticContext(pending.request),
      operation: pending.operation,
      requestId: pending.id,
      phase: "start",
      transport,
      queueMs: Math.round(started - pending.queuedAt),
      requestBytes: pending.bytes,
    });
    void this.rpc(endpoint, pending.request, pending.deadline === undefined ? undefined : Math.max(1, pending.deadline - started), pending.id)
      .then((reply) => {
        this.diagnostic("operation", {
          ...diagnosticContext(pending.request),
          operation: pending.operation,
          requestId: pending.id,
          phase: "finish",
          outcome: "ok",
          ...(reply?.type === "sessionPages" ? {
            summaryRows:reply.data.reduce((count,page) => count+page.sessions.length,0),
            unchangedPages:reply.data.filter(page => page.notModified).length,
          } : {}),
          transport,
          durationMs: Math.round(this.now() - started),
          requestBytes: pending.bytes,
        });
        pending.resolve(reply);
      }, (error: unknown) => {
        const rejected =
          error instanceof ProtocolError_ ||
          error instanceof ClientRequestTimeoutError ||
          this.stopped
            ? error
            : this.epoch !== epoch || endpoint.state === "closed"
              ? new ConnectionOutcomeUnknownError(this.lastClose)
              : error;
        this.diagnostic("operation", {
          ...diagnosticContext(pending.request),
          operation: pending.operation,
          requestId: pending.id,
          phase: "finish",
          outcome: errorName(rejected),
          transport,
          durationMs: Math.round(this.now() - started),
          requestBytes: pending.bytes,
          closeCode: this.lastClose?.code ?? null,
          hasCloseReason: Boolean(this.lastClose?.reason),
        });
        if (rejected instanceof ConnectionOutcomeUnknownError) {
          this.diagnostic("error", {
            errorName: errorName(rejected),
            operation: pending.operation,
            requestId: pending.id,
            closeCode: this.lastClose?.code ?? null,
            hasCloseReason: Boolean(this.lastClose?.reason),
          });
        }
        pending.reject(rejected);
      })
      .finally(() => {
        this.active.delete(pending);
        this.release(pending);
        const next = this.state === "ready" ? this.requestEndpoint() : null;
        if (next && this.epoch) this.flushQueue(next, this.epoch);
      });
  }

  private async *readSync(stream: DataStream, body: Uint8Array, maximum = MAX_SYNC_MESSAGE_BYTES): AsyncGenerator<{ batch: SyncBatch; bytes: number; first: boolean }> {
    await stream.write(body);
    await stream.finish();
    const head = await stream.responseHead;
    if (head.error) throw new ProtocolError_(head.error);
    if (head.status !== 200 || asRecord(head.metadata).codec !== "json-u32be") {
      throw new DataPlaneError("invalid sync response");
    }
    let pending: Pick<SyncBatch, "version" | "baseVersion" | "reset"> | undefined;
    let remaining = MAX_SYNC_READ_BYTES;
    for await (const bytes of readMessages(stream.body(), maximum)) {
      const batch = decodeSyncBatch(bytes);
      remaining -= bytes.byteLength;
      if (remaining < 0) throw new DataPlaneError("sync publication exceeds byte budget");
      const first = pending === undefined;
      if (pending && (batch.version !== pending.version || batch.baseVersion !== pending.baseVersion || batch.reset !== pending.reset)) {
        throw new DataPlaneError("sync publication changed before completion");
      }
      if (batch.complete) {
        pending = undefined;
        remaining = MAX_SYNC_READ_BYTES;
      } else {
        if (!batch.ops.length) throw new DataPlaneError("empty sync publication part");
        pending ??= { version: batch.version, baseVersion: batch.baseVersion, reset: batch.reset };
      }
      yield { batch, bytes: bytes.byteLength, first };
    }
    if (pending) throw new DataPlaneError("incomplete sync publication");
  }

  private async rpc(
    endpoint: DataEndpoint,
    request: ClientRequest,
    timeoutMs?: number,
    requestId = diagnosticId("internal"),
  ): Promise<Reply | undefined> {
    const budget = timeoutMs ?? this.options.requestTimeoutMs ?? 60_000;
    if (isTerminalRequest(request)) return this.terminalCall(endpoint, request, budget);
    if (request.type === "subscribe") return this.openLive(endpoint, request.payload, budget);
    if (request.type === "unsubscribe") {
      this.closeLive(request.payload.sessionId);
      return { type: "ack" };
    }
    const view = syncReadForRequest(request);
    const body = view ? encoder.encode(JSON.stringify(view)) : this.businessCodec.encodeRequest(request);
    const stream = endpoint.open({
      version: DATA_PLANE_VERSION,
      method: view ? "sync" : CALL_METHOD,
      metadata: { diagnosticId: requestId, operation: request.type },
      bodyLength: body.byteLength,
      timeoutMs: budget,
    });
    const operation = (async () => {
      if (view) {
        const snapshot = new Map<string, unknown>();
        let complete = false;
        const maximum = isSessionRead(view.scope) ? MAX_SYNC_READ_BYTES : MAX_SYNC_MESSAGE_BYTES;
        for await (const { batch } of this.readSync(stream, body, maximum)) {
          if (complete) throw new DataPlaneError("multiple publications in a one-shot state view");
          if (!batch.reset) throw new DataPlaneError("sync snapshot did not provide a base");
          applySyncPart(snapshot, batch);
          complete = batch.complete;
        }
        if (!complete) throw new DataPlaneError("incomplete sync snapshot");
        return readViewReply(view.scope, snapshot);
      }
      if (body.byteLength > 0) await stream.write(body);
      await stream.finish();
      const head = await stream.responseHead;
      if (head.error) throw new ProtocolError_(head.error);
      if (head.status !== 200) {
        throw new ProtocolError_({ code: "internal", message: `RPC failed (${head.status})` });
      }
      if (
        typeof head.bodyLength === "number" &&
        head.bodyLength > MAX_RPC_BODY_BYTES
      ) {
        stream.reset(DataReset.TooLarge);
        throw new ClientRequestTooLargeError();
      }
      const value = await collectBody(stream.body(), MAX_RPC_BODY_BYTES);
      return value.byteLength === 0 ? undefined : this.businessCodec.decodeReply(value);
    })();
    return withTimeout(
      operation,
      budget,
      "the daemon did not answer the request before its deadline",
      () => stream.reset(DataReset.Timeout),
    );
  }

  private async protocolIdentityOn(endpoint: DataEndpoint): Promise<number> {
    const stream = endpoint.open({
      version: DATA_PLANE_VERSION,
      method: "protocol.identity",
      metadata: null,
      bodyLength: 0,
      timeoutMs: 10_000,
    });
    const operation = (async () => {
      await stream.finish();
      const head = await stream.responseHead;
      if (head.status === 404) {
        throw new PeerAuthenticationError("目标 daemon 不支持当前业务协议，请升级后重连");
      }
      if (head.error) throw new ProtocolError_(head.error);
      if (head.status !== 200) {
        throw new PeerAuthenticationError(`protocol.identity failed (${head.status})`);
      }
      const value = await collectBody(stream.body(), 8 * 1024);
      const identity = JSON.parse(decoder.decode(value)) as { webProtocol?: unknown };
      if (
        typeof identity.webProtocol !== "number" ||
        !Number.isSafeInteger(identity.webProtocol) ||
        identity.webProtocol <= 0
      ) {
        throw new PeerAuthenticationError("daemon 返回了无效的业务协议版本");
      }
      return identity.webProtocol;
    })();
    return withTimeout(operation, 10_000, "protocol.identity 超时", () =>
      stream.reset(DataReset.Timeout),
    );
  }

  private closeLive(sessionId: string): void {
    const stream = this.liveStreams.get(sessionId);
    this.liveStreams.delete(sessionId);
    stream?.reset(DataReset.Cancelled);
  }

  private async openLive(
    endpoint: DataEndpoint,
    query: Extract<Request, { type: "subscribe" }>["payload"],
    budget: number,
  ): Promise<Reply> {
    const { sessionId } = query;
    this.closeLive(sessionId);
    const body = encoder.encode(JSON.stringify(query));
    const stream = endpoint.open({
      version: DATA_PLANE_VERSION, method: "live", metadata: null, bodyLength: body.byteLength,
    });
    this.liveStreams.set(sessionId, stream);
    const current = () => this.liveStreams.get(sessionId) === stream && !this.stopped;
    const operation = async (): Promise<Reply> => {
      await stream.write(body);
      await stream.finish();
      const head = await stream.responseHead;
      if (head.error) throw new ProtocolError_(head.error);
      if (head.status !== 200 || asRecord(head.metadata).codec !== "json-u32be") {
        throw new DataPlaneError("invalid live response");
      }
      const messages = readMessages(stream.body(), MAX_SYNC_MESSAGE_BYTES);
      const first = await messages.next();
      const checkpoint = first.done ? null : JSON.parse(decoder.decode(first.value)) as LiveFrame;
      if (!current() || checkpoint?.type !== "checkpoint") throw new DataPlaneError("live checkpoint missing");
      const { snapshot, replayed, reset } = checkpoint;

      // The owner applies the returned checkpoint before this stream delivers
      // any newer live event. Returning a checkpoint is the publication boundary.
      setTimeout(() => {
        if (current()) void this.consumeLive(sessionId, stream, messages);
      }, 0);
      return { type: "subscribed", data: { snapshot, replayed, reset } };
    };
    try {
      return await withTimeout(operation(), budget, "live checkpoint timed out", () => stream.reset(DataReset.Timeout));
    } catch (error) {
      if (this.liveStreams.get(sessionId) === stream) this.closeLive(sessionId);
      throw error;
    }
  }

  private async consumeLive(
    sessionId: string,
    stream: DataStream,
    messages: AsyncGenerator<Uint8Array>,
  ): Promise<void> {
    try {
      for await (const bytes of messages) {
        if (this.liveStreams.get(sessionId) !== stream || this.stopped) return;
        const frame = JSON.parse(decoder.decode(bytes)) as LiveFrame;
        if (frame.type === "gap") break;
        if (frame.type !== "event" || frame.event.sessionId !== sessionId) throw new DataPlaneError("invalid live event");
        this.receiveSessionEvent(sessionId, frame.event);
      }
    } catch (error) {
      if (this.liveStreams.get(sessionId) === stream && !this.stopped) this.report(error);
    } finally {
      if (this.liveStreams.get(sessionId) === stream) {
        this.closeLive(sessionId);
        if (!this.stopped && this.state === "ready") void this.fillGap(sessionId);
      }
    }
  }

  private receiveSessionEvent(sessionId: string, event: SequencedEvent): void {
    const subscription = this.subscriptions.get(sessionId);
    if (!subscription || event.seq <= subscription.seq) return;
    if (subscription.initializing || subscription.resync || subscription.needsResync || event.seq !== subscription.seq + 1) {
      void this.fillGap(sessionId);
      return;
    }
    subscription.seq = event.seq;
    this.callListener(() => subscription.onEvent(event));
  }

  private notifyTerminal(ptyId: string, data: string | null): void {
    for (const listener of this.ptyListeners) this.callListener(() => listener(ptyId, data));
  }

  private async terminalCall(endpoint: DataEndpoint, request: TerminalRequest, budget: number): Promise<Reply> {
    if (request.type === "pty.open") {
      const opened = this.openTerminalStream(endpoint, { type: "open", ...request.payload }, budget);
      return { type: "pty", data: { ptyId: await opened.ready } };
    }
    const { ptyId } = request.payload;
    const dimensions = request.type === "pty.resize" ? [request.payload.cols, request.payload.rows] : [];
    if (typeof ptyId !== "string" ||
        (request.type === "pty.write" && typeof request.payload.data !== "string") ||
        dimensions.some(value => !Number.isInteger(value) || value < 1 || value > 1000)) {
      throw new ProtocolError_({ code: "badRequest", message: "invalid terminal input" });
    }
    if (request.type === "pty.close" && !this.terminals.has(ptyId)) return { type: "ack" };
    if (request.type !== "pty.attach" && !this.terminals.has(ptyId)) {
      throw new ProtocolError_({ code: "notFound", message: "terminal is not attached" });
    }

    const active = this.attachTerminal(endpoint, ptyId, budget);
    await active.ready;
    if (request.type === "pty.attach") return { type: "pty", data: { ptyId } };

    const id = ++active.sequence;
    let message: PtyInput;
    switch (request.type) {
      case "pty.write": message = { type: "write", id, data: request.payload.data }; break;
      case "pty.resize": message = { type: "resize", id, cols: request.payload.cols, rows: request.payload.rows }; break;
      case "pty.close": message = { type: "close", id }; break;
    }
    const data = encoder.encode(JSON.stringify(message));
    if (data.byteLength > MAX_RPC_BODY_BYTES) throw new ClientRequestTooLargeError();
    const packet = new Uint8Array(data.byteLength + 4);
    new DataView(packet.buffer).setUint32(0, data.byteLength);
    packet.set(data, 4);
    try {
      const answer = new Promise<void>((resolve, reject) => active.answers.set(id, { resolve, reject }));
      await withTimeout(
        Promise.all([answer, active.stream.write(packet)]),
        budget,
        "terminal input was not acknowledged",
        () => {},
      );
    } finally {
      active.answers.delete(id);
    }
    if (request.type === "pty.close") {
      this.terminals.delete(ptyId);
      active.stream.reset(DataReset.Cancelled);
    }
    return { type: "ack" };
  }

  private attachTerminal(endpoint: DataEndpoint, ptyId: string, budget: number): TerminalStream {
    const current = this.terminals.get(ptyId);
    if (current?.endpoint === endpoint && !current.ended) return current;
    current?.stream.reset(DataReset.Cancelled);
    return this.openTerminalStream(endpoint, { type: "resume", ptyId }, budget);
  }

  private openTerminalStream(endpoint: DataEndpoint, attach: PtyAttach, budget: number): TerminalStream {
    const stream = endpoint.open({ version: DATA_PLANE_VERSION, method: "pty", metadata: attach });
    const ready = async (): Promise<string> => {
      const head = await stream.responseHead;
      if (head.error) throw new ProtocolError_(head.error);
      const { codec, ptyId } = asRecord(head.metadata);
      if (head.status !== 200 || codec !== "json-u32be" || typeof ptyId !== "string" ||
          (attach.type === "resume" && ptyId !== attach.ptyId)) {
        throw new DataPlaneError("invalid terminal response");
      }
      if (this.stopped || (attach.type === "resume" && this.terminals.get(ptyId) !== active)) {
        throw new DataPlaneError("terminal attachment was replaced");
      }
      this.terminals.set(ptyId, active);
      // The panel stores the returned id before receiving the shell prompt.
      setTimeout(() => void this.consumeTerminal(ptyId, active), 0);
      return ptyId;
    };
    const active: TerminalStream = {
      endpoint, stream, answers: new Map(), ended: false, sequence: 0,
      ready: withTimeout(ready(), budget, "terminal attachment timed out", () => stream.reset(DataReset.Timeout)),
    };
    if (attach.type === "resume") this.terminals.set(attach.ptyId, active);
    void active.ready.catch(error => {
      active.ended = true;
      stream.reset(DataReset.Cancelled);
      if (attach.type === "resume" && this.terminals.get(attach.ptyId) === active &&
          error instanceof ProtocolError_ && error.detail.code === "notFound") {
        this.terminals.delete(attach.ptyId);
        this.notifyTerminal(attach.ptyId, null);
      }
    });
    return active;
  }

  private async consumeTerminal(ptyId: string, active: TerminalStream): Promise<void> {
    const current = () => this.terminals.get(ptyId) === active;
    let problem: unknown = new DataPlaneError("terminal stream ended before acknowledging input");
    try {
      for await (const bytes of readMessages(active.stream.body(), 2 * 1024 * 1024)) {
        if (!current()) break;
        const frame = JSON.parse(decoder.decode(bytes)) as PtyFrame;
        switch (frame.type) {
          case "output": this.notifyTerminal(ptyId, frame.data); break;
          case "gap": this.notifyTerminal(ptyId, "\r\n[终端输出过快，部分输出没有送达本窗口]\r\n"); break;
          case "answer": {
            const pending = active.answers.get(frame.id);
            if (frame.error) pending?.reject(new ProtocolError_(frame.error));
            else pending?.resolve();
            break;
          }
          case "closed":
            this.terminals.delete(ptyId);
            this.notifyTerminal(ptyId, null);
            return;
        }
      }
    } catch (error) {
      problem = error;
    } finally {
      active.ended = true;
      for (const pending of active.answers.values()) pending.reject(problem);
      active.answers.clear();
      active.stream.reset(DataReset.Cancelled);
    }
  }

  private async resubscribe(): Promise<void> {
    void this.repairCatalog();
    await Promise.allSettled([...this.subscriptions.keys()].map(sessionId => this.fillGap(sessionId)));
  }

  private async fillGap(sessionId: string): Promise<void> {
    const subscription = this.subscriptions.get(sessionId);
    if (!subscription) return;
    subscription.needsResync = true;
    if (subscription.initializing || this.stopped) return;
    if (subscription.resync) return subscription.resync;
    if (subscription.retry !== null) clearTimeout(subscription.retry);
    subscription.retry = null;
    const repair = (async () => {
      while (this.subscriptions.get(sessionId) === subscription && subscription.needsResync) {
        subscription.needsResync = false;
        const connection = this.connectionEpoch;
        const reply = await this.call({
          type: "subscribe",
          payload: {
            sessionId,
            expandLastRound: subscription.expandLastRound,
            recentRounds: subscription.recentRounds,
          },
        }).catch(() => undefined);
        if (this.subscriptions.get(sessionId) !== subscription || this.stopped) return;
        if (reply?.type !== "subscribed" || connection !== this.connectionEpoch) {
          subscription.needsResync = true;
          return;
        }
        this.acceptCheckpoint(subscription, reply.data);
        subscription.retryDelay = 250;
        this.callListener(() =>
          subscription.onResync(reply.data.snapshot, reply.data.replayed, reply.data.reset),
        );
      }
    })();
    subscription.resync = repair;
    try {
      await repair;
    } finally {
      if (subscription.resync === repair) subscription.resync = null;
      if (subscription.needsResync) this.retrySubscription(sessionId, subscription);
    }
  }

  private acceptCheckpoint(subscription: Subscription, data: { snapshot: unknown; replayed: SequencedEvent[]; reset: boolean }): void {
    const seq = (data.snapshot as { seq?: number } | null)?.seq;
    // A daemon restart restarts its sequence. The snapshot is the boundary,
    // including when it moves backwards; replay alone cannot describe it.
    if (typeof seq === "number" && Number.isSafeInteger(seq) && seq >= 0) {
      subscription.seq = seq;
    } else {
      if (data.reset) subscription.seq = 0;
      for (const event of data.replayed) subscription.seq = Math.max(subscription.seq, event.seq);
    }
  }

  private retrySubscription(sessionId: string, subscription: Subscription, delay = subscription.retryDelay): void {
    this.retryRecovery(subscription, () => this.subscriptions.get(sessionId) === subscription,
      () => {void this.fillGap(sessionId);}, delay);
  }

  private retryRecovery(subscription: Recovery, current: () => boolean, repair: () => void, delay = subscription.retryDelay): void {
    if (this.stopped || !current() || subscription.retry !== null) return;
    subscription.retry = setTimeout(() => {
      subscription.retry = null;
      if (current()) repair();
    }, delay);
    subscription.retryDelay = Math.min(5_000, subscription.retryDelay * 2);
  }

  private canStartCall(pending: PendingCall): boolean {
    const request = pending.request;

    if (request.type === "subscribe" || request.type === "unsubscribe") {
      const sessionId = request.payload.sessionId;
      const sameSession = (other: PendingCall) => {
        const next = other.request;
        return (next.type === "subscribe" || next.type === "unsubscribe") && next.payload.sessionId === sessionId;
      };
      // These RPCs change one server-side consumer. Await its previous reply
      // before canceling or replacing it; independent streams can otherwise
      // register an old subscription after its cancellation has completed.
      if ([...this.active].some(sameSession)) return false;
      for (const queued of this.queue) {
        if (queued === pending) break;
        if (sameSession(queued)) return false;
      }
    }
    return true;
  }

  private flushQueue(_endpoint: DataEndpoint, epoch: symbol): void {
    while (this.queue.length && this.state === "ready" && this.epoch === epoch) {
      const endpoint = this.requestEndpoint();
      if (!endpoint) return;
      const index = this.queue.findIndex(pending => this.canStartCall(pending));
      if (index < 0) return;
      const [pending] = this.queue.splice(index, 1);
      this.startCall(pending!, endpoint, epoch);
    }
  }

  private dropped(
    socket: WebSocketLike,
    epoch: symbol,
    close?: CloseReason,
  ): void {
    if (!this.isCurrent(socket, epoch) || this.stopped) return;
    this.droppedTransport(epoch, close);
  }

  private droppedTransport(epoch: symbol, close?: CloseReason): void {
    if (!this.isCurrentEpoch(epoch)) return;
    this.renewalAbort?.abort();
    this.renewalAbort = null;
    this.lastClose = close;
    // An invite is a one-use bootstrap opportunity, not a reconnectable
    // credential. Replaying the same URL after a timeout/close is both futile
    // and misleading, so pairing terminates on the first carrier loss.
    if (this.options.inviteCredential) {
      this.failure = {
        code: "unauthorized",
        message: "连接这台机器超时，或配对链接已过期",
      };
      this.close();
      return;
    }
    this.clearConnectTimer();
    this.clearHeartbeat();
    const socket = this.socket, fabric = this.fabricLink?.fabric;
    this.socket = null;
    this.fabricLink = null;
    socket?.close();
    fabric?.close();
    this.discardLogicalPeer("carrier ended; in-flight outcomes may be unknown");
    this.setState("reconnecting");
    this.scheduleReconnect();
  }

  private discardLogicalPeer(reason: string): void {
    this.endpointLifecycleCleanup?.(); this.endpointLifecycleCleanup = null;
    this.endpoint?.close(reason);
    this.endpoint = null;
    this.epoch = null;
    this.closeRtc();
    if (this.rtcEnabled) this.setRtcState("standby");
  }

  private dropSocket(socket: WebSocketLike, epoch: symbol): void {
    if (!this.isCurrent(socket, epoch)) return;
    socket.onopen = null;
    socket.onclose = null;
    socket.onerror = null;
    socket.onmessage = null;
    socket.close();
    this.dropped(socket, epoch);
  }

  private redial(): void {
    const redial = this.options.redial;
    if (!redial) return;
    this.redialing = true;
    const generation = ++this.redialGeneration;
    const controller = new AbortController();
    this.redialAbort = controller;
    this.redialTimer = setTimeout(() => controller.abort(), this.options.redialTimeoutMs ?? 10_000);
    void redial(controller.signal).then(
      (fresh) => {
        if (this.stopped || generation !== this.redialGeneration) return;
        this.finishRedial();
        const dial = typeof fresh === "string" ? { url: fresh } : { ...fresh };
        if (typeof dial.url === "string") dial.fabricRouteTicket ??= embeddedFabricRoute(dial.url);
        if (!validDial(dial)) {
          this.failClosed("the control plane returned an invalid peer route");
          return;
        }
        if (
          (this.activeChannelCredential && !dial.channelCredential) ||
          (this.activeLocalServerProof && !dial.localServerProof) ||
          (this.activeFabricRouteTicket && !dial.fabricRouteTicket)
        ) {
          this.failClosed("the refreshed route omitted its one-use E2EE credential");
          return;
        }
        this.dial(dial);
      },
      (error: unknown) => {
        if (this.stopped || generation !== this.redialGeneration) return;
        this.finishRedial();
        const status = error && typeof error === "object" && "status" in error ? error.status : undefined;
        if (status === 401 || status === 403) {
          this.failClosed("the control plane denied renewed access");
          return;
        }
        this.scheduleReconnect();
      },
    );
  }

  private finishRedial(): void {
    if (this.redialTimer !== null) clearTimeout(this.redialTimer);
    this.redialTimer = null;
    this.redialAbort = null;
    this.redialing = false;
  }

  private scheduleReconnect(): void {
    if (
      this.stopped ||
      this.socket ||
      this.fabricLink ||
      this.dialingTransport ||
      this.retryTimer !== null ||
      this.redialing
    ) return;
    if (!this.endpoint) this.setState("reconnecting");
    const now = this.now();
    if (
      (this.readyAt !== null && now - this.readyAt >= STABLE_AFTER_MS) ||
      (this.revivedAt !== null && now - this.revivedAt <= REVIVE_GRACE_MS)
    ) {
      this.attempt = 0;
    }
    this.readyAt = null;
    this.revivedAt = null;
    const backoff =
      this.options.backoffMs ?? ((attempt: number) => Math.min(1000 * 2 ** attempt, 15_000));
    const base = backoff(this.attempt++);
    // A shared relay restart should not bring every browser back in lockstep.
    const delay = this.options.backoffMs
      ? base
      : Math.round(base * (0.75 + Math.random() * 0.5));
    this.diagnostic("connection", {
      state: "reconnecting",
      phase: "retry-scheduled",
      delayMs: delay,
      attempt: Math.max(0, this.attempt - 1),
    });
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      this.connect();
    }, delay);
  }

  private scheduleHeartbeat(): void {
    this.clearHeartbeat();
    const interval = this.options.heartbeatMs ?? HEARTBEAT_MS;
    if (interval <= 0) return;
    this.heartbeatTimer = setTimeout(() => {
      this.heartbeatTimer = null;
      void this.heartbeat();
    }, interval);
  }

  private clearHeartbeat(): void {
    if (this.heartbeatTimer !== null) clearTimeout(this.heartbeatTimer);
    this.heartbeatTimer = null;
  }

  /**
   * One cheap authenticated round trip. A suspended-then-resumed page keeps
   * its JavaScript state but loses the carrier underneath it, often without a
   * close frame; this is the only way that loss is noticed while the page is
   * otherwise idle.
   */
  private async heartbeat(): Promise<void> {
    if (this.heartbeatInFlight) return;
    if (this.stopped || this.state !== "ready") return;
    const epoch = this.epoch;
    // Each v4 channel now probes itself independently. This application RPC
    // checks responsiveness on the normal request path.
    const endpoint = this.requestEndpoint();
    if (!epoch || !endpoint) return;
    this.heartbeatInFlight = true;
    try {
      await this.rpc(
        endpoint,
        { type: "connection.identity" },
        this.options.heartbeatTimeoutMs ?? HEARTBEAT_TIMEOUT_MS,
      );
      if (this.epoch === epoch && this.state === "ready" && !this.stopped) {
        this.scheduleHeartbeat();
      }
    } catch (error) {
      if (this.epoch !== epoch || this.stopped) return;
      this.report(error);
      if (error instanceof ClientRequestTimeoutError) {
        // An application response can wait behind DATA or receive custody.
        // Authenticated per-channel probes own physical liveness; an RPC
        // deadline alone must not dismantle a carrier that still progresses.
        this.diagnostic("connection", { state: this.state, phase: "application-heartbeat-delayed" });
        if (this.state === "ready") this.scheduleHeartbeat();
        return;
      }
      // Fail this endpoint. A later dial authenticates a new connection;
      // the framework does not replay pending calls.
      endpoint.failActivePath(error);
      if (this.state === "ready") this.scheduleHeartbeat();
    } finally {
      this.heartbeatInFlight = false;
    }
  }


  /**
   * Browsers tell us directly when the page comes back from suspension or the
   * radio comes back: the right response is an immediate liveness check or
   * redial, not whatever remained of a backoff schedule computed before sleep.
   */
  private attachLifecycle(): void {
    if (this.lifecycleCleanup) return;
    const cleanups: Array<() => void> = [];
    if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
      const onVisible = () => {
        if (document.visibilityState === "visible") this.revive();
      };
      document.addEventListener("visibilitychange", onVisible);
      cleanups.push(() => document.removeEventListener("visibilitychange", onVisible));
    }
    if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
      const onOnline = () => this.revive();
      window.addEventListener("online", onOnline);
      window.addEventListener("pageshow", onOnline);
      cleanups.push(() => {
        window.removeEventListener("online", onOnline);
        window.removeEventListener("pageshow", onOnline);
      });
    }
    this.lifecycleCleanup = () => {
      for (const cleanup of cleanups) cleanup();
    };
  }

  private detachLifecycle(): void {
    this.lifecycleCleanup?.();
    this.lifecycleCleanup = null;
  }

  private revive(): void {
    if (this.stopped) return;
    this.reconnectCause = "page-resume";
    this.revivedAt = this.now();
    if (this.rtcPaused) {
      this.rtcPaused = false;
      this.rtcFailures = 0;
      this.rtcRetryDelay = 1000;
      if (this.state === "ready" && this.endpoint && this.epoch && !this.rtcNegotiating) {
        this.scheduleRtcRetry();
      }
    }
    if (this.state === "reconnecting") {
      this.attempt = 0;
      this.clearRetryTimer();
      this.connect();
      return;
    }
    if (this.state === "ready" && !this.heartbeatInFlight) {
      this.clearHeartbeat();
      void this.heartbeat();
    }
  }

  private requireReadyEndpoint(): DataEndpoint {
    const endpoint = this.state === "ready" ? this.requestEndpoint() : null;
    if (!endpoint) {
      throw new DataPlaneError("the peer is not ready");
    }
    return endpoint;
  }

  private requestEndpoint(): DataEndpoint | null {
    return this.endpoint?.state === "open" ? this.endpoint : null;
  }

  private async switchEndpoint(next: DataEndpoint, base: DataEndpoint, epoch: symbol): Promise<boolean> {
    if (next === base) throw new DataPlaneError("RTC provider must create a fresh endpoint");
    await next.ready();
    const identity = await this.rpc(next, { type: "connection.identity" });
    if (identity?.type !== "hello" || identity.data.machineId !== this.identity?.machineId ||
        identity.data.fingerprint !== this.identity.fingerprint) throw new PeerAuthenticationError("replacement connection identity mismatch");
    if (this.stopped || this.endpoint !== base || this.epoch !== epoch) return false;
    // Read-only observers can reopen on the authenticated replacement.
    // Finish in-flight commands and finite transfers before switching paths.
    if (this.active.size > 0 || base.hasOpenExchange(head =>
      head.method !== "live" && head.method !== "pty" &&
      !(head.method === "sync" && asRecord(head.metadata).watch === true),
    )) return false;
    const socket = this.socket, fabric = this.fabricLink;
    this.endpointLifecycleCleanup?.(); this.endpointLifecycleCleanup = null;
    const nextEpoch = Symbol("new-carrier-endpoint");
    this.endpoint = next; this.epoch = nextEpoch; this.connectionEpoch++;
    this.socket = null; this.fabricLink = null;
    this.bindEndpoint(next, nextEpoch);
    this.setState("connecting");
    base.close("connection path replaced; business subscriptions will rebuild");
    socket?.close(); fabric?.fabric.close();
    await this.activateEndpoint(next, nextEpoch);
    return true;
  }

  private async startRtc(base: DataEndpoint, epoch: symbol): Promise<void> {
    if (this.rtcNegotiating || this.rtcPaused || this.stopped) return;
    if (!this.rtcEnabled) { this.setRtcState("disabled"); return; }
    if (!this.identity?.rtcSupported || !rtcAvailableHere()) { this.setRtcState("unavailable"); return; }
    if (base.activePath === "rtc") { this.setRtcState("connected"); return; }
    if (this.identity.transport === "loopback") { this.setRtcState("standby"); return; }
    const generation = ++this.rtcGeneration;
    this.rtcNegotiating = true; this.setRtcState("connecting");
    const started = this.now(), requestId = diagnosticId("rtc");
    let outcome = "deferred";
    this.diagnostic("operation", { operation: "rtc.negotiate", requestId, phase: "start" });
    let link: RtcDataLink | undefined;
    try {
      const factory = this.options.rtcFactory ?? openRtcDataLink;
      link = await factory(base, requestId, detail => this.diagnostic("rtc", detail), { policy: "relay-allowed" });
      if (generation !== this.rtcGeneration || !await this.switchEndpoint(link.endpoint, base, epoch)) {
        link.close();
        if (this.rtcEnabled && !this.stopped && this.endpoint === base) this.scheduleRtcRetry();
        return;
      }
      this.rtcLink?.close(); this.rtcLink = link;
      this.rtcFailure_ = null; this.rtcFailures = 0; this.rtcPaused = false; this.rtcRetryDelay = 1000;
      this.setRtcState("connected"); outcome = "ok";
    } catch (error) {
      link?.close();
      if (generation !== this.rtcGeneration || this.stopped) return;
      this.report(error);
      this.rtcFailure_ = { phase: rtcPhaseOf(error), message: error instanceof Error ? error.message : String(error), durationMs: Math.round(this.now() - started) };
      this.setRtcState("failed");
      outcome = errorName(error);
      if (++this.rtcFailures >= 3) {
        this.rtcPaused = true;
        this.diagnostic("rtc", { phase: "paused", failures: this.rtcFailures });
      } else this.scheduleRtcRetry();
    } finally {
      this.diagnostic("operation", { operation: "rtc.negotiate", requestId, phase: "finish", outcome, durationMs: Math.round(this.now() - started) });
      if (generation === this.rtcGeneration) this.rtcNegotiating = false;
    }
  }

  private scheduleRtcRetry(): void {
    if (this.rtcPaused || this.rtcRetryTimer !== null || !this.rtcEnabled || this.stopped) return;
    const delay = this.rtcRetryDelay;
    this.rtcRetryDelay = Math.min(30_000, delay * 2);
    this.rtcRetryTimer = setTimeout(() => {
      this.rtcRetryTimer = null;
      if (!this.rtcEnabled || this.stopped || this.state !== "ready" || !this.endpoint || !this.epoch) return;
      if (this.renewalAbort || this.rtcNegotiating) {
        this.scheduleRtcRetry(); return;
      }
      if (this.endpoint.activePath === "rtc" && this.rtcLink?.endpoint.state === "open") return;
      void this.startRtc(this.endpoint, this.epoch);
    }, delay);
  }

  private closeRtc(increment = true): void {
    if (this.rtcRetryTimer !== null) clearTimeout(this.rtcRetryTimer);
    this.rtcRetryTimer = null;
    if (increment) { this.rtcGeneration += 1; this.rtcNegotiating = false; }
    const link = this.rtcLink;
    this.rtcLink = null;
    link?.endpoint.close("RTC disabled or client closed");
    link?.close();
  }

  private release(pending: PendingCall): void {
    if (pending.bytes === 0) return;
    this.pendingBytes = Math.max(0, this.pendingBytes - pending.bytes);
    pending.bytes = 0;
  }

  private rejectQueued(error: Error): void {
    for (const pending of this.queue.splice(0)) {
      if (pending.queueTimer !== null) clearTimeout(pending.queueTimer);
      this.release(pending);
      pending.reject(error);
    }
  }

  private failClosed(message: string): void {
    this.failure = { code: "unauthorized", message };
    this.close();
  }

  private isCurrent(socket: WebSocketLike, epoch: symbol): boolean {
    return !this.stopped && this.socket === socket && this.epoch === epoch;
  }

  private isCurrentEpoch(epoch: symbol): boolean {
    return !this.stopped && this.epoch === epoch;
  }

  private scheduleAuthorizationRenewal(retryMs?: number): void {
    if (this.authorizationTimer !== null) clearTimeout(this.authorizationTimer);
    this.authorizationTimer = null;
    if (this.stopped || this.state !== "ready" || !this.activeChannelCredential || !this.options.redial) return;
    const delay = retryMs ?? authorizationRenewalDelay(this.authorizationExpiresAt);
    this.authorizationTimer = setTimeout(() => {
      this.authorizationTimer = null;
      void this.renewAuthorization();
    }, delay);
  }

  /** Prepare authenticated replacement admission while the current path keeps serving.
   * Only a successfully authenticated replacement retires the previous carrier. */
  private async renewAuthorization(): Promise<void> {
    const endpoint = this.endpoint, epoch = this.epoch, redial = this.options.redial;
    if (!endpoint || !epoch || !redial || this.stopped || this.state !== "ready") return;
    // Renew one physical connection at a time; do not race an RTC upgrade.
    if (this.renewalAbort || this.redialing || this.rtcNegotiating) {
      this.scheduleAuthorizationRenewal(1000); return;
    }
    const controller = new AbortController();
    this.renewalAbort = controller;
    const timer = setTimeout(() => controller.abort(), this.options.redialTimeoutMs ?? 10_000);
    const current = () => !this.stopped && this.epoch === epoch && this.endpoint === endpoint
      && this.renewalAbort === controller && !controller.signal.aborted;
    try {
      const fresh = await new Promise<string | ProtocolDial>((resolve, reject) => {
        const abort = () => reject(new Error("authorization renewal timed out or was cancelled"));
        controller.signal.addEventListener("abort", abort, { once: true });
        Promise.resolve().then(() => redial(controller.signal)).then(resolve, reject)
          .finally(() => controller.signal.removeEventListener("abort", abort));
      });
      if (!current()) return;
      const dial = typeof fresh === "string" ? { url: fresh } : { ...fresh };
      if (typeof dial.url === "string") dial.fabricRouteTicket ??= embeddedFabricRoute(dial.url);
      if (!validDial(dial) || !dial.channelCredential || !dial.fabricRouteTicket) {
        this.failClosed("the renewed Hosted route omitted valid admission"); return;
      }
      const previous = this.fabricLink;
      const link = await openFabricDataLink({
        url: dial.url, routeTicket: dial.fabricRouteTicket,
        credential: { kind: "hosted", ...dial.channelCredential },
        clientName: this.options.clientName, rtcSupported: this.rtcEnabled && rtcAvailableHere(),
        signal: controller.signal,
        ...(this.options.socketFactory ? { socketFactory: this.options.socketFactory as unknown as (url: string) => import("../fabric").FabricSocketLike } : {}),
        onError: error => this.report(error),
      });
      if (!current()) { link.close(); return; }
      if (!await this.switchEndpoint(link.endpoint, endpoint, epoch)) {
        link.close();
        // Keep serving busy work under its original server-enforced lease.
        // No credential/expiry mutation until the replacement is accepted.
        this.scheduleAuthorizationRenewal(1000);
        return;
      }
      this.activeChannelCredential = dial.channelCredential;
      this.activeFabricRouteTicket = dial.fabricRouteTicket;
      this.authorizationExpiresAt = dial.fabricAuthorizationExpiresAt;
      this.fabricLink = link;
      previous?.close();
      this.rtcLink?.close(); this.rtcLink = null;
      this.scheduleAuthorizationRenewal();
    } catch (error) {
      if (this.stopped || this.endpoint !== endpoint || this.epoch !== epoch) return;
      const status = error && typeof error === "object" && "status" in error ? error.status : undefined;
      if (status === 401 || status === 403 || fatalConnectionError(error)) {
        this.failClosed("the control plane denied renewed access"); return;
      }
      this.report(error);
      // The server still enforces the original lease while admission is unavailable.
      if (this.state === "ready") this.scheduleAuthorizationRenewal(2000);
    } finally {
      clearTimeout(timer);
      if (this.renewalAbort === controller) this.renewalAbort = null;
    }
  }

  private setState(state: ConnectionState): void {
    if (this.state === state) return;
    this.state = state;
    if (state !== "ready" && this.catalog) {
      const active = this.catalog.stream;
      this.catalog.stream = null;
      active?.reset(DataReset.Cancelled);
      this.catalog.reject?.(new Error("directory connection interrupted"));
      this.callListener(() => this.catalog?.handlers.onUnavailable());
    }
    if (this.authorizationTimer !== null) clearTimeout(this.authorizationTimer);
    this.authorizationTimer = null;
    if (state === "ready") this.scheduleAuthorizationRenewal();
    this.diagnostic("connection", {
      state,
      closeCode: this.lastClose?.code ?? null,
      closeReason: this.reconnectCause,
    });
    for (const listener of this.stateListeners) this.callListener(() => listener(state));
  }

  private setRtcState(state: RtcState): void {
    if (this.rtcState_ === state) return;
    this.rtcState_ = state;
    this.diagnostic("rtc", { state });
    for (const listener of this.rtcListeners) this.callListener(() => listener(state));
  }

  private callListener(listener: () => void): void {
    try {
      listener();
    } catch (error) {
      this.report(error);
    }
  }

  private report(error: unknown): void {
    this.diagnostic("error", {
      errorName: errorName(error),
      closeCode: this.lastClose?.code ?? null,
      hasCloseReason: Boolean(this.lastClose?.reason),
    });
    try {
      this.options.onError?.(error);
    } catch {
      // Observability never owns transport state.
    }
  }

  private diagnostic(kind: ClientDiagnosticKind, detail: ClientDiagnosticDetail): void {
    try {
      this.options.onDiagnostic?.({
        at: new Date(this.now()).toISOString(),
        kind,
        detail: {
          connectionEpoch: this.connectionEpoch,
          connectionAttemptId: this.connectionAttemptId,
          carrier: this.carrier,
          ...detail,
        },
      });
    } catch {
      // Diagnostics are one-way evidence and never own client state.
    }
  }

  private transportFor(endpoint: DataEndpoint): "websocket" | "fabric" | "rtc" {
    if (endpoint.activePath === "rtc" || this.rtcLink?.endpoint === endpoint) return "rtc";
    return this.carrier ?? "websocket";
  }

  private now(): number {
    return this.options.now?.() ?? Date.now();
  }

  private clearConnectTimer(): void {
    if (this.connectTimer !== null) clearTimeout(this.connectTimer);
    this.connectTimer = null;
  }

  private clearRetryTimer(): void {
    if (this.retryTimer !== null) clearTimeout(this.retryTimer);
    this.retryTimer = null;
  }

  private clearTimers(): void {
    this.clearConnectTimer();
    this.clearRetryTimer();
    this.readyAt = null;
    if (this.redialTimer !== null) clearTimeout(this.redialTimer);
    this.redialTimer = null;
  }
}

/** Self-hosted pairing links carry their reusable opaque route beside the
 * endpoint admission so a freshly paired browser needs no server directory.
 * Hosted routes remain explicit, short-lived fields returned by Control. */
function embeddedFabricRoute(value: string): string | undefined {
  try {
    const url = new URL(value);
    if (url.pathname !== "/fabric/v2") return undefined;
    const route = url.searchParams.get("route");
    return route && route.length <= 4096 ? route : undefined;
  } catch {
    return undefined;
  }
}

class PeerAuthenticationError extends Error {
  constructor(message: string, options: { cause?: unknown } = {}) {
    super(message, options);
    this.name = "PeerAuthenticationError";
  }
}

function fatalConnectionError(
  error: unknown,
): error is PeerAuthenticationError | UnsupportedBusinessProtocolError {
  return (
    error instanceof PeerAuthenticationError ||
    error instanceof UnsupportedBusinessProtocolError
  );
}

function nextBinaryMessage(socket: WebSocketLike, timeoutMs: number): Promise<Uint8Array> {
  return new Promise((resolve, reject) => {
    let settled = false;
    const finish = (action: () => void) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      action();
    };
    const timer = setTimeout(
      () => finish(() => reject(new ClientRequestTimeoutError("peer handshake timed out"))),
      timeoutMs,
    );
    socket.onmessage = (event) => {
      void binaryMessage(event.data).then(
        (bytes) =>
          finish(() => {
            if (bytes.byteLength > 8 * 1024) reject(new Error("peer welcome is too large"));
            else resolve(bytes);
          }),
        (error: unknown) => finish(() => reject(error)),
      );
    };
    socket.onerror = (error) => finish(() => reject(error));
    socket.onclose = (event) => finish(() => reject(new Error(`peer closed during handshake${describeClose(asCloseReason(event))}`)));
  });
}

function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  message: string,
  expired?: () => void,
): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      expired?.();
      reject(new ClientRequestTimeoutError(message));
    }, timeoutMs);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error: unknown) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function diagnosticId(prefix: string): string {
  try {
    return `${prefix}_${crypto.randomUUID()}`;
  } catch {
    return `${prefix}_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 12)}`;
  }
}

function rtcPhaseOf(error: unknown): RtcFailure["phase"] {
  if (error instanceof RtcUpgradeError) return error.phase;
  if (error && typeof error === "object" && "phase" in error) {
    const phase = (error as { phase?: unknown }).phase;
    if (
      phase === "gather" ||
      phase === "signal" ||
      phase === "channel" ||
      phase === "handshake" ||
      phase === "identity"
    ) {
      return phase;
    }
  }
  return "upgrade";
}

function errorName(error: unknown): string {
  if (error instanceof ProtocolError_) return `protocol.${error.detail.code}`;
  if (error instanceof AssetPreviewError_) return `preview.${error.detail}`;
  if (error instanceof Error && error.name) return error.name.slice(0, 80);
  return "Error";
}

/** Only stable opaque ids and workspace-relative paths leave request payloads. */
function isTerminalRequest(request: ClientRequest): request is TerminalRequest {
  return request.type.startsWith("pty.");
}

function diagnosticContext(request: ClientRequest): ClientDiagnosticDetail {
  switch (request.type) {
    case "subscribe":
    case "unsubscribe":
      return { sessionId: request.payload.sessionId };
    case "file.tree":
    case "file.write":
    case "git.diff":
      return {
        workspaceId: request.payload.workspaceId,
        path: request.payload.path ?? null,
      };
    case "git.status":
    case "git.commit":
    case "pty.open":
    case "workspace.rename":
    case "workspace.remove":
    case "session.create":
      return { workspaceId: request.payload.workspaceId };
    default:
      return {};
  }
}

function validLocalServerProof(value: LocalServerProof, now: number): boolean {
  return (
    /^[0-9a-f]{64}$/.test(value.proof) &&
    /^[0-9a-f]{64}$/.test(value.challenge) &&
    Number.isSafeInteger(value.pid) &&
    value.pid > 0 &&
    value.machineId.length > 0 &&
    value.machineId.length <= 256 &&
    value.fingerprint.length > 0 &&
    value.fingerprint.length <= 256 &&
    Number.isSafeInteger(value.expiresAt) &&
    value.expiresAt * 1000 > now
  );
}

function validPeerCredential(value: PeerCredential): boolean {
  if (!value.secret || value.secret.length > 512) return false;
  switch (value.kind) {
    case "loopback":
      return /^[0-9a-f]{64}$/.test(value.secret);
    case "device":
      return value.deviceId.length > 0 && value.deviceId.length <= 256;
    case "hosted":
      return value.capabilityId.length > 0 && value.capabilityId.length <= 256;
    case "invite":
      return /^inv_[0-9a-f]{32}$/.test(value.inviteId);
  }
}

function validDial(value: unknown): value is ProtocolDial {
  if (!value || typeof value !== "object") return false;
  const dial = value as ProtocolDial;
  return typeof dial.url === "string" && dial.url.length > 0 && dial.url.length <= 8192;
}

function asCloseReason(event: unknown): CloseReason | undefined {
  if (!event || typeof event !== "object") return undefined;
  const value = event as { code?: unknown; reason?: unknown };
  return {
    ...(typeof value.code === "number" ? { code: value.code } : {}),
    ...(typeof value.reason === "string" ? { reason: value.reason.slice(0, 200) } : {}),
  };
}

function closeReasonFromUnknown(value: unknown, depth = 0): CloseReason | undefined {
  if (!value || typeof value !== "object" || depth > 4) return undefined;
  const record = value as { code?: unknown; reason?: unknown; cause?: unknown };
  if (typeof record.code === "number" || typeof record.reason === "string") {
    return asCloseReason(record);
  }
  return closeReasonFromUnknown(record.cause, depth + 1);
}

function describeClose(close?: CloseReason): string {
  const detail = [close?.code, close?.reason?.trim()].filter(Boolean).join(" ");
  return detail ? `（${detail}）` : "";
}

function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function previewError(value: unknown): AssetPreviewError {
  return value === "notFound" ||
    value === "forbidden" ||
    value === "unsupported" ||
    value === "tooLarge" ||
    value === "sourceChanged" ||
    value === "busy"
    ? value
    : "sourceChanged";
}

function previewMetadata(value: unknown): AssetPreviewMetadata {
  const metadata = asRecord(value);
  if (
    (metadata.kind !== "image" &&
      metadata.kind !== "markdown" &&
      metadata.kind !== "text" &&
      metadata.kind !== "html" &&
      metadata.kind !== "video" &&
      metadata.kind !== "wasm" &&
      metadata.kind !== "binary") ||
    typeof metadata.mediaType !== "string" ||
    typeof metadata.sourceBytes !== "number" ||
    !Number.isSafeInteger(metadata.sourceBytes) ||
    metadata.sourceBytes < 0 ||
    metadata.sourceBytes > MAX_PREVIEW_BYTES ||
    typeof metadata.version !== "string" ||
    !/^[0-9a-f]{32}$/.test(metadata.version) ||
    !previewMediaMatches(metadata.kind, metadata.mediaType)
  ) {
    throw new DataPlaneError("the daemon returned invalid preview metadata");
  }
  return metadata as unknown as AssetPreviewMetadata;
}

function previewMediaMatches(kind: unknown, mediaType: unknown): boolean {
  if (typeof mediaType !== "string") return false;
  switch (kind) {
    case "image":
      return ["image/png", "image/jpeg", "image/gif", "image/webp"].includes(mediaType);
    case "markdown":
      return mediaType === "text/markdown";
    case "text":
      return mediaType === "text/plain";
    case "html":
      return mediaType === "text/html";
    case "video":
      return mediaType === "video/mp4" || mediaType === "video/webm";
    case "wasm":
      return mediaType === "application/wasm";
    case "binary":
      return mediaType === "application/octet-stream";
    default:
      return false;
  }
}

function previewErrorMessage(error: AssetPreviewError, sourceBytes?: number): string {
  switch (error) {
    case "notFound":
      return "找不到这个文件";
    case "forbidden":
      return "当前连接的可访问目录或分享授权不包含这个文件";
    case "unsupported":
      return "这种文件暂不支持预览";
    case "tooLarge":
      return `文件超过 64 MiB，暂不支持预览${sourceBytes ? `（${sourceBytes} bytes）` : ""}`;
    case "sourceChanged":
      return "读取时文件发生了变化，请重试";
    case "busy":
      return "图片处理繁忙，请稍后重试";
  }
}

function rtcAvailableHere(): boolean {
  return typeof globalThis.RTCPeerConnection === "function";
}

function isMachinePath(path: string): boolean { return path.startsWith("/") || /^[A-Za-z]:[\\/]/.test(path); }
