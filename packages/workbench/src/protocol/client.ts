import { clearSourceScopeCache, compatible, confirmScopeOps, identifySourceScopeCache, retireScopeReads, scopeQueryCursor, scopeReadFence, sourceScopeCache, updateScopeObjects, type ScopeCache } from "./scope-cache";
import { cachedRecovery, memoScopeProjection, retainScopeObservation, retryScopeSource, scopeQueryKey } from "./sync";
import { historyPrefix, confirmLiveHistory, confirmLiveUpdate, type TimelineExecution } from "./history-cache";
import { accessDenied } from "./target";
import type {
  BlobPayload,
  BlobRead,
  ExchangeRequestHead,
  ForkRead,
  ForkTransfer,
  HelloResult,
  LiveOpen,
  SessionSnapshot,
  ProtocolError,
  NativeAction,
  SessionEvent,
  SyncRead,
  SyncBatch,
} from "@genehub/proto";
import type { RegisteredActionResults, RegisteredRawScope, RegisteredViews } from "@genehub/proto/sync-types";
import registry from "@genehub/proto/sync-registry" with { type: "json" };

import {
  DATA_PLANE_VERSION,
  DataEndpoint,
  DataPlaneError,
  DataReset,
  DataStreamResetError,
  openFabricDataLink,
  WebSocketRecordCarrier,
  binaryMessage,
  collectBody,
  finishRequest,
  readMessages,
  openRtcDataLink,
  decodePeerWelcome,
  preparePeerHandshake,
  type DataStream,
  type FabricDataLink,
  type PeerCredential,
  type RtcDataLink,
  type RtcPhase,
} from "../dataplane";
import { deferred, raceDeadline } from "../dataplane/deferred";
import type { BinaryWebSocketLike } from "../dataplane/websocket";
import { applySyncPart, confirmSyncBase, decodeSyncBatch, isBulkRead, MAX_SYNC_MESSAGE_BYTES, scopeValue } from "./sync";
import {
  CALL_METHOD,
  actionCall,
  UnsupportedBusinessProtocolError,
  decodeReply,
  requireProtocolVersion,
} from "./codec";

export { WEB_PROTOCOL_VERSION } from "./codec";
export const MAX_RPC_BODY_BYTES = 2_900_000;
const MAX_SYNC_READ_BYTES = 64 * 1024 * 1024;
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const scopeReadBody = (scope: string, query: unknown, watch?: Pick<SyncRead, "known" | "knownItems">) =>
  encoder.encode(JSON.stringify({ scope, query, watch: watch !== undefined, known: null, ...watch } satisfies SyncRead));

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

export class ProtocolError_ extends Error {
  constructor(public readonly detail: ProtocolError) {
    super(detail.message);
    this.name = "ProtocolError";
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

type ScopeData<Name extends string> = Name extends keyof RegisteredViews
  ? RegisteredViews[Name]["value"] : Name extends RegisteredRawScope ? ReadonlyMap<string, unknown> : unknown;
type ScopeChange<T = unknown> = (value: T, initial: boolean, objects: ScopeCache["objects"]) => void;
type ScopeOptions = {
  query?: unknown;
  cache?: ScopeCache;
  recoverObjects?: boolean;
  onUnavailable?(error?: unknown): void;
  onPublication?(part: SyncPart, initial: boolean, requestId: string): ClientDiagnosticDetail | void;
  operation?: string;
  queryCursor?: { key: string; objectKey: string };
  onError?(problem: string): void;
};
type ScopeListener = {
  change: ScopeChange;
  error?: ScopeOptions["onError"];
  unavailable?: ScopeOptions["onUnavailable"];
};
const directoryRow = (key: string) => key.startsWith('["session",') || key.startsWith('["workspace",');
const scopeSelections = memoScopeProjection<{ rows: ScopeCache["objects"]; value(): unknown }>();
const scopedKey = (entry: ScopeWatch, scope: string, key: string) =>
  scope === "directory" && directorySeed(key) ? key : JSON.stringify(["watch", entry.key, key]);
const directorySeed = (key: string) => directoryRow(key) || key === '["page"]' || key === '["errors"]';
type ScopeWatch = {
  key: string;
  listeners: Set<ScopeListener>;
  cache: ScopeCache;
  keys: Set<string>;
  valid: () => boolean;
  version: string | null;
  published?: boolean;
  confirmed?: boolean;
  watch?: SyncWatch;
};

type SyncPart = { batch: SyncBatch; bytes: number; first: boolean; initial: boolean; confirmed?: Map<string, unknown> };
type SyncBase = {
  version: string | null;
  recovering: boolean;
  objects(initial: boolean): Iterable<readonly [string, unknown]>;
};
type SyncWatch = {
  ready: Promise<void>;
  refresh(): Promise<void>;
  stop(): void;
};

interface Subscription {
  owned(): boolean;
  pendingRead?: "initial" | "recovery";
  retry: ReturnType<typeof retryScopeSource>;
  streams?: { updates: DataStream; history: DataStream; current(): boolean };
  historyCache: ScopeCache;
  onEvent(event: TimelineUpdate, before?: TimelineExecution): void;
  executionModel?(): string | null;
  onSnapshot?(snapshot: TimelineSnapshot, initial: boolean): void;
  stopViews?: () => void;
  query: TimelineStreamRequest["timeline"];
  stop(): void;
}

export type TimelineEvent = Exclude<SessionEvent, {
  type: "titleChanged" | "modelChanged" | "modeChanged" | "effortChanged" | "fastChanged" | "runtimeAxisChanged";
}> & { turnModelId?: string | null };
export type TimelineSnapshot = SessionSnapshot & { source?: string; observation?: unknown };
export type TimelineUpdate = { seq: number; sessionId: string; event: TimelineEvent };


export type TimelineStreamRequest = {
  method: "live";
  timeline: LiveOpen & { recentRounds?: number };
  signal?: AbortSignal;
  observeViews?(source: Client): () => void;
} & Pick<Subscription, "onEvent" | "onSnapshot" | "executionModel">;

type FiniteTransfer = Omit<ExchangeRequestHead, "version" | "bodyLength"> & { body: Uint8Array; response?: "json" };
export type RegisteredAction = keyof RegisteredActionResults;
export type ActionArgs<Name extends RegisteredAction> = Extract<NativeAction, { type: Name }>["payload"];
type CallOptions = { timeoutMs?: number };
export type StreamObservation = {
  transport: "websocket" | "fabric" | "rtc";
  now(): number;
  report(detail: ClientDiagnosticDetail): void;
};

interface PendingCall {
  queuedAt: number;
  context: ClientDiagnosticDetail & { operation: string; requestId: string; requestBytes: number };
  execute(endpoint: DataEndpoint, budget: number, id: string): Promise<unknown>;
  resolve(value: unknown): void;
  reject(error: unknown): void;
  queueTimer: ReturnType<typeof setTimeout> | null;
  deadline?: number;
}

/**
 * Business client over protocol v3. WebSocket/Fabric/RTC are only carriers;
 * RPC, events and Preview each use independent E2EE logical streams.
 */
export class Client {
  private requiredMachine?: Pick<HelloResult, "machineId" | "fingerprint">;
  private bulkDial: ProtocolDial | undefined;
  private dataChannelEnabled: boolean;
  private bulkClient: Client | null = null;
  private bulkReady: Promise<Client | null> | null = null;
  private bulkRetryAt = 0;
  private releaseCarrier?: (code?: number, reason?: string) => void;
  private endpoint: DataEndpoint | null = null;
  private endpointLifecycleCleanup: (() => void) | null = null;
  private epoch: symbol | null = null;
  private admission: ProtocolDial;
  private readonly queue: PendingCall[] = [];
  private readonly active = new Set<PendingCall>();
  private pendingBytes = 0;
  private readonly subscriptions = new Map<string, Subscription>();
  private readonly stateListeners = new Set<(state: ConnectionState) => void>();
  private readonly rtcListeners = new Set<(state: RtcState) => void>();
  private readonly scopes = new Map<string, ScopeWatch>();
  private state: ConnectionState = "connecting";
  private stopped = false;
  private attempt = 0;
  private connectTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly reconnect = retryScopeSource(() => this.connect());
  private readyAt: number | null = null;
  private revivedAt: number | null = null;
  private readonly authorizationRenewal = retryScopeSource(() => void this.renewAuthorization());
  private routeAdmission: AbortController | null = null;
  private heartbeatTimer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatInFlight = false;
  private lifecycleCleanup: (() => void) | null = null;
  private lastClose: CloseReason | undefined;
  private rtcEnabled: boolean;
  private rtcState_: RtcState;
  private rtcFailure_: RtcFailure | null = null;
  private rtcLink: RtcDataLink | null = null;
  private readonly rtcRetry = retryScopeSource(() => this.retryRtc(), 1_000, 30_000);
  private rtcFailures = 0;
  private rtcPaused = false;
  private reconnectCause: "page-resume" | null = null;
  private rtcGeneration = 0;
  private rtcNegotiating = false;
  private connectionEpoch = 0;
  private connectionAttemptId: string | null = null;
  private carrier: "websocket" | "fabric" | null = null;

  failure: ProtocolError | null = null;
  identity: HelloResult | null = null;

  constructor(private readonly options: ClientOptions) {
    this.dataChannelEnabled = options.separateDataChannel !== false;
    this.bulkDial = options.separateDataChannel === false ? undefined : options.bulk;
    const { url, channelCredential, localServerProof, fabricRouteTicket, fabricAuthorizationExpiresAt } = options;
    this.admission = {
      url, channelCredential, localServerProof, fabricAuthorizationExpiresAt,
      fabricRouteTicket: fabricRouteTicket ?? embeddedFabricRoute(url),
    };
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
    this.rtcRetry.resetBackoff();
    this.setRtcState("standby");
    if (this.endpoint && this.epoch && this.identity && this.state === "ready") {
      void this.startRtc(this.endpoint, this.epoch);
    }
  }

  /** Share the published objects and transport across all consumers of this query. */
  watchScope<Name extends string>(scope: Name, options?: ScopeOptions) {
    const key = scopeQueryKey(scope, options?.query);
    return {
      snapshot: () => this.stopped ? undefined : this.scopeSnapshot(scope, this.scopes.get(key)) as ScopeData<Name> | undefined,
      confirmed: () => this.state === "ready" && this.scopes.get(key)?.confirmed === true,
      ready: () => this.scopes.get(key)?.watch?.ready ?? Promise.resolve(),
      refresh: () => this.scopes.get(key)?.watch?.refresh() ?? Promise.resolve(),
      subscribe: (change: ScopeChange<ScopeData<Name>>) => {
        const listener: ScopeListener = {
          error: options?.onError, change: change as ScopeChange, unavailable: options?.onUnavailable,
        };
        const existing = this.scopes.get(key);
        const cache = sourceScopeCache(this, scope === "directory" ? options?.cache : undefined);
        const entry: ScopeWatch = existing ?? {
          key, cache, listeners: new Set(), version: null, valid: scopeReadFence(cache, ""),
          keys: new Set(scope === "directory" ? [...cache.objects.keys()].filter(directorySeed) : []),
        };
        entry.listeners.add(listener);
        if (!existing) {
          this.scopes.set(key, entry);
          entry.watch = this.runScope(scope, entry, options);
        } else if (entry.confirmed && this.state === "ready") {
          this.publishScope(scope, entry, true, [listener]);
        }
        return () => {
          if (!entry.listeners.delete(listener) || entry.listeners.size) return;
          this.scopes.delete(key);
          entry.watch?.stop();
          if (scope !== "directory" && !this.scopes.has(key)) {
            updateScopeObjects(entry.cache, [], [...entry.keys].map(row => scopedKey(entry, scope, row)));
          }
        };
      },
    };
  }

  readScope<Name extends keyof RegisteredViews>(
    scope: Name, query?: RegisteredViews[Name]["query"], options?: CallOptions,
  ): Promise<RegisteredViews[Name]["value"]>;
  readScope<T>(scope: keyof typeof registry.nativeKeys, query?: unknown, options?: CallOptions): Promise<T>;
  readScope(scope: RegisteredRawScope, query?: unknown, options?: CallOptions): Promise<ReadonlyMap<string, unknown>>;
  async readScope(scope: string, query?: unknown, options?: CallOptions): Promise<unknown> {
    const payload = scopeReadBody(scope, query);
    let current = () => false;
    const value = await this.exchange("sync", scope.replace("-", "."), payload, async (stream, body) => {
      current = scopeReadFence(sourceScopeCache(this), "", this.identity?.daemonInstanceId, () => this.epoch ?? false);
      return scopeValue(scope, await this.readSnapshot(stream, body, scope));
    }, options ?? {}, objectContext(query));
    if (!current()) throw new ConnectionOutcomeUnknownError(this.lastClose);
    return value;
  }

  private selectScopeView(scope: string, entry: ScopeWatch) {
    return scopeSelections.read(entry, entry.cache.objects, prior => {
      const rows = new Map<string, unknown>();
      if (entry.valid()) for (const key of entry.keys) {
        const stored = scopedKey(entry, scope, key);
        if (entry.cache.objects.has(stored)) rows.set(key, entry.cache.objects.get(stored));
      }
      if (prior && rows.size === prior.rows.size &&
          [...rows].every(([key, value]) => prior.rows.has(key) && prior.rows.get(key) === value)) return prior;
      let projected: { value: unknown } | undefined;
      return { rows, value: () => (projected ??= { value: rows.has("error") ? undefined : scopeValue(scope, rows) }).value };
    }, entry.keys);
  }

  private scopeSnapshot(scope: string, entry?: ScopeWatch): unknown {
    if (entry?.published && entry.valid() && entry.version !== null) return this.selectScopeView(scope, entry).value();
  }

  private publishScope(
    scope: string, entry: ScopeWatch, initial: boolean,
    listeners: Iterable<ScopeListener> = entry.listeners,
  ) {
    const selection = this.selectScopeView(scope, entry);
    const { rows } = selection, value = selection.value();
    const problem = rows.get("error") as ProtocolError | undefined;
    const version = entry.version;
    const current = scopeReadFence(entry.cache, entry.key, undefined,
      () => this.state === "ready" ? this.epoch ?? false : false);
    entry.published = true;
    for (const listener of [...listeners]) {
      if (!current() || entry.version !== version) return;
      if (entry.listeners.has(listener)) this.callListener(() => {
        if (problem) listener.error?.(problem.message);
        else listener.change(value, initial, rows);
      });
    }
  }

  private runScope(scope: string, entry: ScopeWatch, options?: ScopeOptions): SyncWatch {
    const operation = options?.operation ?? "sync.watch";
    const retireContinuation = () => {
      if (options?.queryCursor) retireScopeReads(entry.cache, options.queryCursor.key);
    };
    const unavailable = (error?: unknown) => {
      retireContinuation();
      entry.confirmed = false;
      let handled = false;
      for (const { unavailable } of [...entry.listeners]) if (unavailable) {
        handled = true;
        this.callListener(() => unavailable(error));
      }
      if (!error) return;
      if (!handled) this.report(error);
      const problem = error instanceof Error ? error.message : String(error);
      for (const observer of entry.listeners) this.callListener(() => observer.error?.(problem));
    };
    let active: { stop(error: Error): void; pending: Promise<void> | null } | undefined;
    const retry = retryScopeSource(() => connect());
    const ready = deferred<void>();
    void ready.promise.catch(() => {});
    const disconnect = (error: Error) => {
      retry.cancel();
      const old = active;
      active = undefined;
      old?.stop(error);
    };
    const connect = () => {
      if (active || this.stopped || this.state !== "ready" || !this.identity) return;
      retry.cancel();
      const requestId = diagnosticId(operation);
      const controller = new AbortController();
      const pending = deferred<void>();
      void pending.promise.catch(() => {});
      let started = false;
      const finish = (outcome: string) => {
        if (!started) return;
        started = false;
        this.diagnostic("operation", { operation, requestId, phase: "finish", outcome });
      };
      const attempt = {
        stop(error: Error) {
          finish("cancelled");
          pending.reject(error);
          controller.abort(error);
        },
        pending: pending.promise as Promise<void> | null,
      };
      active = attempt;
      this.callListener(unavailable);
      if (active !== attempt) return;
      const current = scopeReadFence(entry.cache, entry.key, undefined,
        () => active === attempt ? this.epoch ?? false : false);
      const admit = () => {
        controller.signal.throwIfAborted();
        if (!current()) throw new DataPlaneError("sync source invalidated");
      };
      const run = async () => {
        if (!entry.valid()) {
          entry.keys = new Set();
          entry.version = null;
          entry.valid = scopeReadFence(entry.cache, "");
        }
        const known = entry.version;
        const cached = this.selectScopeView(scope, entry).rows;
        // Recovery hints describe a query's source cache policy; they are not
        // inherited by other views that share the canonical object map.
        const recovery = options?.recoverObjects ? cachedRecovery(cached, scope === "directory" ? directoryRow : undefined) : undefined;
        const body = scopeReadBody(scope, options?.query, { known: recovery ? null : known, knownItems: recovery?.known });
        if (body.byteLength > MAX_SYNC_MESSAGE_BYTES) throw new ClientRequestTooLargeError();
        const stream = this.requireReadyEndpoint().open({
          version: DATA_PLANE_VERSION, method: "sync", metadata: { watch: true }, bodyLength: body.byteLength,
        });
        const cancel = () => stream.reset(DataReset.Cancelled);
        controller.signal.addEventListener("abort", cancel, { once: true });
        const base = { version: known, recovering: !!recovery, objects: (initial: boolean) =>
          initial ? recovery?.rows() ?? cached : this.selectScopeView(scope, entry).rows };
        const expire = (reason: string) => {
          const error = new ClientRequestTimeoutError(reason);
          controller.abort(error);
        };
        let idle: ReturnType<typeof setTimeout> | undefined;
        const total = setTimeout(() => expire("sync snapshot exceeded total budget"), 180_000);
        const progress = () => {
          clearTimeout(idle);
          idle = setTimeout(() => expire("sync snapshot stopped making progress"), 45_000);
        };
        progress();
        started = true;
        this.diagnostic("operation", { operation, requestId, phase: "start", requestBytes: body.byteLength });
        let expectedCursor: string | null | undefined;
        try {
          for await (const part of this.readSync(stream, body, scope, base)) {
            admit();
            const { batch, bytes, confirmed, initial } = part;
            if (initial) progress();
            if (part.first && options?.queryCursor) {
              expectedCursor = scopeQueryCursor(entry.cache, options.queryCursor.key) ?? null;
            }
            const trace = options?.onPublication?.(part, initial, requestId);
            if (trace) this.diagnostic("operation", trace);
            else if (operation === "sync.watch") this.diagnostic("operation", {
              operation: "sync.receive", phase: "finish", scope, version: batch.version,
              baseVersion: batch.baseVersion ?? null, complete: batch.complete, responseBytes: bytes,
            });
            if (confirmed) {
              const cache = entry.cache;
              const query = options?.queryCursor;
              const next = query && confirmed.get(query.objectKey);
              const cursor = query && (part.first || expectedCursor === (scopeQueryCursor(cache, query.key) ?? null))
                ? { key: query.key, nextCursor: typeof next === "string" ? next : null } : undefined;
              const keys = new Set(confirmed.keys()), removals = [];
              for (const key of entry.keys) {
                if (keys.has(key)) continue;
                const stored = scopedKey(entry, scope, key), observation = cache.observed?.get(stored);
                if (observation && observation.revision > Number(batch.version)) keys.add(key);
                else if (scope !== "directory" || ![...this.scopes.values()].some(
                  other => other !== entry && other.valid() && other.keys.has(key) && scopedKey(other, scope, key) === stored,
                )) removals.push(stored);
              }
              admit();
              const versionChanged = query && cache.version !== batch.version;
              entry.keys = keys;
              entry.version = batch.version;
              if (query) cache.version = batch.version;
              confirmScopeOps(cache, [...confirmed].map(([key, value]) => [scopedKey(entry, scope, key), value]),
                Number(batch.version), "watch", removals, cursor, versionChanged);
              admit();
              if (initial) retireContinuation();
              entry.confirmed = true;
              this.publishScope(scope, entry, initial);
            }
            admit();
            if (initial && confirmed) {
              clearTimeout(idle);
              clearTimeout(total);
              retry.confirmed();
              attempt.pending = null;
              finish("ok");
              pending.resolve();
              ready.resolve();
            }
          }
          throw new DataPlaneError("sync stream ended");
        } finally {
          clearTimeout(idle);
          clearTimeout(total);
          controller.signal.removeEventListener("abort", cancel);
          stream.reset(DataReset.Cancelled);
        }
      };
      void run().catch((failure: unknown) => {
        if (active !== attempt) return;
        const error = controller.signal.reason ?? failure;
        active = undefined;
        pending.reject(error);
        finish(errorName(error));
        const retryable = !(error instanceof ClientRequestTooLargeError) &&
          (!(error instanceof ProtocolError_) || error.detail.code === "internal");
        if (retryable && !this.stopped && !this.failure && this.state === "ready") {
          retry.schedule();
        } else {
          ready.reject(error);
        }
        this.callListener(() => unavailable(error));
      });
    };
    const unbind = this.onStateChange(state => {
      if (state === "ready") connect();
      else {
        disconnect(new Error("sync connection interrupted"));
        this.callListener(unavailable);
      }
    });
    connect();
    return {
      ready: ready.promise,
      refresh: async () => {
        if (!active?.pending) {
          disconnect(new Error("sync refreshed"));
          connect();
        }
        await active?.pending;
      },
      stop: () => {
        unbind();
        const error = new DOMException("Cancelled", "AbortError");
        disconnect(error);
        ready.reject(error);
        this.diagnostic("operation", { operation, phase: "stop" });
      },
    };
  }

  connect(): void {
    if (this.stopped || this.epoch || this.routeAdmission) return;
    this.attachLifecycle();
    this.reconnect.cancel();
    // `attempt` is reset after a healthy grace period, so it cannot tell an
    // initial dial from a later carrier loss. A restarted local daemon needs
    // a newly issued endpoint proof on its very first reconnect too.
    if (this.connectionEpoch === 0 || !this.options.redial) {
      this.dial(this.admission);
      return;
    }
    void this.redial();
  }

  close(reason?: "denied"): void {
    const denied = reason === "denied" || accessDenied(this.failure);
    if (this.stopped && this.state === "closed") {
      if (reason === "denied") this.callListener(() => clearSourceScopeCache(this));
      return;
    }
    this.stopped = true;
    this.bulkClient?.close(denied ? "denied" : undefined);
    this.bulkClient = null;
    this.reconnect.cancel();
    this.readyAt = null;
    for (const subscription of this.subscriptions.values()) subscription.stop();
    this.detachLifecycle();
    this.discardLogicalPeer("client closed", 1000);
    this.rejectQueued(new Error("the connection was closed"));
    if (denied) this.callListener(() => clearSourceScopeCache(this));
    this.setState("closed");
  }

  async act<Name extends RegisteredAction>(name: Name, args: ActionArgs<Name>, options: CallOptions = {}): Promise<RegisteredActionResults[Name]> {
    const client = name === "session.import" && this.dataChannelEnabled && this.bulkDial
      ? await this.prepareDataChannel() : this;
    const call = actionCall(name, args);
    const body = encoder.encode(JSON.stringify(call));
    const { workspaceId } = asRecord(call.args);
    return client.exchange(CALL_METHOD, name, body, async (stream, bytes) => {
      const value = await this.readExchangeBody(stream, bytes);
      if (!value.byteLength) throw new DataPlaneError("invalid action result");
      const reply = decodeReply(value);
      if (reply?.type !== "action") throw new DataPlaneError("invalid action result");
      return reply.data as RegisteredActionResults[Name];
    }, options, typeof workspaceId === "string" ? { workspaceId } : {});
  }

  private async submit<T>(
    operation: string, bytes: number, context: ClientDiagnosticDetail, options: CallOptions,
    prepare: () => (endpoint: DataEndpoint, budget: number, id: string) => Promise<T>,
  ): Promise<T> {
    if (options.timeoutMs !== undefined && (!Number.isFinite(options.timeoutMs) || options.timeoutMs <= 0)) throw new Error("request deadline must be positive");
    const request = { operation, requestId: diagnosticId("op"), requestBytes: bytes };
    const queuedAt = this.now();
    const refuse = (outcome: string, error: Error): never => {
      this.diagnostic("operation", { ...request, phase: "rejected", outcome });
      throw error;
    };
    if (bytes > MAX_RPC_BODY_BYTES) {
      refuse("too-large", new ClientRequestTooLargeError());
    }
    if (
      this.queue.length + this.active.size >= (this.options.maxPendingRequests ?? 128) ||
      this.pendingBytes + bytes > (this.options.maxPendingBytes ?? 16 * 1024 * 1024) ||
      (!this.endpoint && this.queue.length >= (this.options.maxQueuedRequests ?? 128))
    ) {
      refuse("queue-full", new ClientQueueFullError());
    }
    return new Promise<T>((resolve, reject) => {
      const pending: PendingCall = {
        queuedAt,
        context: { ...context, ...request },
        execute: prepare(),
        resolve: value => resolve(value as T),
        reject,
        queueTimer: null,
        deadline: options.timeoutMs === undefined ? undefined : queuedAt + options.timeoutMs,
      };
      this.pendingBytes += bytes;
      const endpoint = this.state === "ready" ? this.requestEndpoint() : null;
      const epoch = endpoint ? this.epoch : null;
      if (endpoint && epoch) {
        this.startCall(pending, endpoint, epoch);
      } else {
        pending.queueTimer = setTimeout(() => {
          const index = this.queue.indexOf(pending);
          if (index < 0) return;
          this.queue.splice(index, 1);
          this.release(pending);
          this.diagnostic("operation", {
            ...request,
            phase: "finish",
            outcome: "queue-timeout",
            queueMs: Math.round(this.now() - queuedAt),
          });
          reject(new ClientRequestTimeoutError("the request waited too long for admission"));
        }, Math.min(options.timeoutMs ?? Infinity, this.options.maxQueueAgeMs ?? 30_000));
        this.queue.push(pending);
      }
    });
  }

  stream(request: TimelineStreamRequest): Promise<TimelineSnapshot>;
  stream(request: FiniteTransfer & { response: "json" }): Promise<unknown>;
  stream(request: FiniteTransfer & { response?: undefined }): Promise<void>;
  stream(
    request: Omit<ExchangeRequestHead, "version">,
    route?: "control" | "bulk" | "direct",
    observe?: (observation: StreamObservation) => void,
  ): DataStream;
  stream(
    request: Omit<ExchangeRequestHead, "version"> | FiniteTransfer | TimelineStreamRequest,
    route: "control" | "bulk" | "direct" = "control",
    observe?: (observation: StreamObservation) => void,
  ): DataStream | Promise<unknown> {
    if ("timeline" in request) return this.followTimeline(request);
    if ("body" in request) return this.transfer(request);
    const client = route === "bulk" && this.bulkClient?.state === "ready" ? this.bulkClient : this;
    const endpoint = route === "direct" && this.identity?.transport !== "loopback"
      ? this.rtcLink?.endpoint
      : client.requireReadyEndpoint();
    if (endpoint?.state !== "open" || (route === "direct" && this.state !== "ready")) {
      throw new DataPlaneError("the service requires an available direct connection");
    }
    observe?.({
      transport: this.transportFor(endpoint),
      now: () => this.now(),
      report: detail => this.diagnostic("operation", detail),
    });
    return endpoint.open({ ...request, version: DATA_PLANE_VERSION });
  }

  private async transfer(request: FiniteTransfer): Promise<unknown> {
    // Freeze queued input and transport metadata before handing over.
    const { method, response, timeoutMs } = request;
    const body = request.body;
    const metadata = JSON.stringify(request.metadata);
    const frozen = metadata === undefined ? undefined : JSON.parse(metadata);
    const client = !response && this.dataChannelEnabled && this.bulkDial
      ? await this.prepareDataChannel() : this;
    return client.exchange(method, method, body, async (stream, bytes) => {
      const value = await this.readExchangeBody(stream, bytes);
      if (!value.byteLength) {
        if (response) throw new DataPlaneError("content response is missing");
        return;
      }
      if (!response) throw new DataPlaneError("upload returned an unexpected body");
      return JSON.parse(decoder.decode(value));
    }, { timeoutMs }, objectContext(frozen), frozen, encoder.encode(metadata).byteLength, true);
  }

  private async followTimeline(request: TimelineStreamRequest, historyCache = sourceScopeCache(this)): Promise<TimelineSnapshot> {
    const { signal, timeline, onEvent, onSnapshot, observeViews, executionModel } = request;
    const { sessionId } = timeline;
    signal?.throwIfAborted();
    const owner = this.subscriptions.has(sessionId) ? this : this.bulkClient?.subscriptions.has(sessionId)
      ? this.bulkClient : await this.prepareDataChannel();
    if (owner !== this) {
      if (compatible(historyCache, owner.identity?.daemonInstanceId)) return owner.followTimeline(request, historyCache);
      owner.subscriptions.get(sessionId)?.stop();
    }
    signal?.throwIfAborted();
    this.subscriptions.get(sessionId)?.stop();
    const subscription: Subscription = {
      onEvent, onSnapshot, executionModel,
      owned: () => this.subscriptions.get(sessionId) === subscription,
      retry: retryScopeSource(() => void this.fillGap(subscription)),
      query: timeline, historyCache,
      stop: () => {
        if (!subscription.owned()) return;
        this.subscriptions.delete(sessionId);
        signal?.removeEventListener("abort", subscription.stop);
        subscription.retry.cancel();
        subscription.stopViews?.();
        this.closeLive(subscription);
        this.diagnostic("operation", { operation: "live", phase: "stop", sessionId });
      },
    };
    this.subscriptions.set(sessionId, subscription);
    signal?.addEventListener("abort", subscription.stop, { once: true });
    try {
      const snapshot = await this.readTimeline(subscription, "initial");
      if (!subscription.streams?.current()) subscription.retry.schedule(0);
      if (observeViews) subscription.stopViews = retainScopeObservation(subscription.owned, () => observeViews(this));
      signal?.throwIfAborted();
      if (!subscription.owned()) throw new DOMException("Cancelled", "AbortError");
      return snapshot;
    } catch (error) {
      subscription.stop();
      throw error;
    }
  }

  private readTimeline(subscription: Subscription, phase: NonNullable<Subscription["pendingRead"]>): Promise<TimelineSnapshot> {
    const { sessionId } = subscription.query;
    const prefix = historyPrefix(sessionId);
    const queued = scopeReadFence(subscription.historyCache, prefix, undefined, subscription.owned);
    const bytes = encoder.encode(JSON.stringify(subscription.query)).byteLength;
    let current = () => false;
    subscription.pendingRead = phase;
    return this.submit<TimelineSnapshot>("live", bytes, { sessionId }, {}, () => (endpoint, budget) => {
      if (!subscription.owned()) throw new DOMException("Cancelled", "AbortError");
      if (!queued()) throw new DataPlaneError("live history invalidated during read");
      const source = this.identity?.daemonInstanceId;
      current = scopeReadFence(subscription.historyCache, prefix, source,
        () => subscription.owned() ? this.epoch ?? false : false);
      if (!current()) throw new DataPlaneError("live history invalidated during read");
      return this.openLive(endpoint, subscription, budget, source, current);
    }).then(snapshot => {
      if (!current()) throw new DataPlaneError("live stream admission was superseded");
      return snapshot;
    }).finally(() => { subscription.pendingRead = undefined; });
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
    child.requiredMachine = this.identity;
    this.bulkClient = child;
    this.bulkReady = waitForReady(child, 3000, "data channel admission timed out", "data channel closed")
      .then(() => true).catch(() => false).then(admitted => {
        if (admitted && this.bulkClient === child && !this.stopped) return child;
        child.close();
        if (this.bulkClient === child) this.bulkClient = null;
        if (!this.stopped && this.dataChannelEnabled) {
          this.bulkRetryAt = this.now() + 60_000;
          this.diagnostic("transport", { phase: "data-fallback", cause: "admission-unavailable" });
        }
        return null;
      });
    child.connect();
    try { return (await this.bulkReady) ?? this; }
    finally { this.bulkReady = null; }
  }

  private dial(dial: ProtocolDial): void {
    const epoch = this.epoch = Symbol("data-plane-peer");
    const { bulk, ...admission } = dial;
    if (Object.hasOwn(dial, "bulk") && this.options.separateDataChannel !== false) this.bulkDial = bulk;
    this.admission = admission;
    this.connectionEpoch += 1;
    this.connectionAttemptId = diagnosticId("conn");
    this.carrier = dial.fabricRouteTicket ? "fabric" : "websocket";
    this.diagnostic("transport", {
      phase: "dial",
      transport: this.carrier,
      attempt: this.attempt,
    });
    if (dial.fabricRouteTicket) {
      this.dialFabric(dial, epoch);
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
      if (this.isCurrentEpoch(epoch)) {
        this.epoch = null;
        this.scheduleReconnect();
      }
      return;
    }
    if (!this.isCurrentEpoch(epoch)) {
      socket.close();
      return;
    }
    if ("binaryType" in socket) socket.binaryType = "arraybuffer";
    this.releaseCarrier = (code, reason) => socket.close(code, reason);
    this.connectTimer = setTimeout(
      () => this.droppedTransport(epoch),
      this.options.connectTimeoutMs ?? 5_000,
    );
    socket.onopen = () => {
      if (!this.isCurrentEpoch(epoch)) return;
      this.clearConnectTimer();
      void this.establish(socket, epoch).catch(error => this.failedAdmission(epoch, error));
    };
    socket.onclose = (event) => this.droppedTransport(epoch, asCloseReason(event));
    socket.onerror = () => this.droppedTransport(epoch);
  }

  private dialFabric(dial: ProtocolDial, epoch: symbol): void {
    let credential: PeerCredential;
    try {
      credential = this.peerCredential();
    } catch (error) {
      if (error instanceof PeerAuthenticationError) {
        this.failClosed(error.message);
      } else {
        this.report(error);
        this.droppedTransport(epoch);
      }
      return;
    }
    void this.openFabric(dial, credential).then(
      async (link) => {
        if (!this.isCurrentEpoch(epoch)) {
          link.close();
          return;
        }
        this.ownFabric(link);
        await this.admitEndpoint(link.endpoint, epoch).catch(error => this.failedAdmission(epoch, error));
      },
      (error: unknown) => {
        if (!this.isCurrentEpoch(epoch)) return;
        this.report(error);
        // No stream exists yet; report the admission failure and redial.
        this.droppedTransport(epoch);
      },
    );
  }

  private openFabric(dial: ProtocolDial, credential: PeerCredential, signal?: AbortSignal) {
    return openFabricDataLink({
      url: dial.url,
      routeTicket: dial.fabricRouteTicket!,
      credential,
      clientName: this.options.clientName,
      rtcSupported: this.rtcEnabled && rtcAvailableHere(),
      ...(this.options.socketFactory
        ? { socketFactory: this.options.socketFactory as unknown as (url: string) => import("../fabric").FabricSocketLike }
        : {}),
      onError: (error) => this.report(error),
      signal,
      onDiagnostic: !signal && this.options.onDiagnostic ? detail => this.diagnostic("transport", detail) : undefined,
    });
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
    socket.send(prepared.helloBytes);
    const welcomeWire = await welcomeBytes;
    let welcome: ReturnType<typeof decodePeerWelcome>;
    try {
      welcome = decodePeerWelcome(welcomeWire);
    } catch (cause) {
      throw new PeerAuthenticationError("the daemon returned an invalid peer welcome", { cause });
    }
    let handshake;
    try {
      handshake = await prepared.complete(welcome);
    } catch (cause) {
      throw new PeerAuthenticationError("对面没有通过端到端身份验证，连接已中止", { cause });
    }
    if (!this.isCurrentEpoch(epoch)) return;

    const carrier = new WebSocketRecordCarrier(socket);
    const endpoint = new DataEndpoint({
      role: "client",
      carrier,
      key: handshake.key,
      maxReceiveBytesPerStream: 64 * 1024 * 1024,
      onError: (error) => this.report(error),
      onDiagnostic: this.options.onDiagnostic ? detail => this.diagnostic("transport", detail) : undefined,
    });
    await this.admitEndpoint(endpoint, epoch);
  }

  private async admitEndpoint(endpoint: DataEndpoint, epoch: symbol): Promise<void> {
    this.endpoint = endpoint;
    this.bindEndpoint(endpoint, epoch);
    await endpoint.ready();
    if (this.isCurrentEpoch(epoch)) await this.activateEndpoint(endpoint, epoch);
  }

  private failedAdmission(epoch: symbol, error: unknown): void {
    if (!this.isCurrentEpoch(epoch)) return;
    if (fatalConnectionError(error)) this.failClosed(error.message);
    else {
      this.report(error);
      this.droppedTransport(epoch);
    }
  }

  private bindEndpoint(endpoint: DataEndpoint, epoch: symbol): void {
    this.endpointLifecycleCleanup?.();
    this.endpointLifecycleCleanup = endpoint.onClose((reason) => {
      if (this.endpoint !== endpoint || this.epoch !== epoch) return;
      this.report(reason);
      this.droppedTransport(epoch, closeReasonFromUnknown(reason) ?? this.lastClose);
    });
  }

  private async activateEndpoint(endpoint: DataEndpoint, epoch: symbol, verified?: HelloResult): Promise<void> {
    // Pairing is a deliberately tiny bootstrap session. The daemon permits
    // exactly one encrypted device.claim RPC and reveals identity in that
    // reply, so opening the normal identity stream here would widen
    // the invitation's authority for no product benefit.
    if (this.options.inviteCredential) {
      this.failure = null;
      this.attempt = 0;
      this.setState("ready");
      this.flushQueue(epoch);
      return;
    }

    const identity = verified ?? await this.identityOn(endpoint);
    if (!this.isCurrentEpoch(epoch) || this.endpoint !== endpoint) return;
    this.identity = identity;
    identifySourceScopeCache(this, identity.daemonInstanceId);
    if (!this.bulkDial && identity.transport === "forwarded" && this.options.credential && identity.dataChannelUrl && this.options.separateDataChannel !== false) {
      this.bulkDial = { url: identity.dataChannelUrl };
    }
    this.failure = null;
    // Completing E2EE proves identity, but not that the carrier is healthy.
    // A relay that kills every fresh channel must keep escalating backoff
    // instead of returning to a one-second reconnect loop after each Hello.
    this.readyAt = this.now();
    this.setState("ready");
    void this.prepareDataChannel();
    this.scheduleHeartbeat();
    this.flushQueue(epoch);
    void Promise.allSettled([...this.subscriptions.values()].map(subscription => this.fillGap(subscription)));
    void this.startRtc(endpoint, epoch);
  }

  private peerCredential(): PeerCredential {
    const candidates: PeerCredential[] = [];
    if (this.options.credential) {
      candidates.push({ kind: "device", ...this.options.credential });
    }
    if (this.admission.channelCredential) {
      candidates.push({ kind: "hosted", ...this.admission.channelCredential });
    }
    if (this.admission.localServerProof) {
      if (!validLocalServerProof(this.admission.localServerProof, this.options.now?.() ?? Date.now())) {
        throw new PeerAuthenticationError("本地 daemon 的一次性连接凭证已失效");
      }
      candidates.push({ kind: "loopback", secret: this.admission.localServerProof.proof });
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
    const expected = this.admission.localServerProof;
    if (
      expected &&
      (identity.transport !== "loopback" ||
        identity.machineId !== expected.machineId ||
        identity.fingerprint !== expected.fingerprint)
    ) {
      throw new PeerAuthenticationError("本地端口返回了不匹配的 daemon 身份");
    }
    const admitted = this.requiredMachine ?? this.identity;
    if (admitted && (identity.machineId !== admitted.machineId || identity.fingerprint !== admitted.fingerprint)) {
      throw new PeerAuthenticationError("replacement connection identity mismatch");
    }
  }

  private startCall(pending: PendingCall, endpoint: DataEndpoint, epoch: symbol): void {
    if (pending.queueTimer !== null) clearTimeout(pending.queueTimer);
    pending.queueTimer = null;
    this.active.add(pending);
    const started = this.now();
    const context = { ...pending.context, transport: this.transportFor(endpoint) };
    this.diagnostic("operation", {
      ...context,
      phase: "start",
      queueMs: Math.round(started - pending.queuedAt),
    });
    const budget = pending.deadline === undefined ? this.options.requestTimeoutMs ?? 60_000
      : Math.max(1, pending.deadline - started);
    void (async () => pending.execute(endpoint, budget, context.requestId))().then((reply) => {
        const pages = context.operation === "session.page"
          ? reply as import("@genehub/proto").SessionPageResult[] : undefined;
        this.diagnostic("operation", {
          ...context,
          phase: "finish",
          outcome: "ok",
          ...(Array.isArray(pages) ? {
            summaryRows: pages.reduce((count, page) => count + page.rows.length, 0),
            unchangedPages: pages.filter(page => page.notModified).length,
          } : {}),
          durationMs: Math.round(this.now() - started),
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
          ...context,
          phase: "finish",
          outcome: errorName(rejected),
          ...(rejected instanceof DataStreamResetError ? { streamResetCode: rejected.code } : {}),
          durationMs: Math.round(this.now() - started),
          closeCode: this.lastClose?.code ?? null,
          hasCloseReason: Boolean(this.lastClose?.reason),
        });
        if (rejected instanceof ConnectionOutcomeUnknownError) {
          this.diagnostic("error", {
            errorName: errorName(rejected),
            operation: context.operation,
            requestId: context.requestId,
            closeCode: this.lastClose?.code ?? null,
            hasCloseReason: Boolean(this.lastClose?.reason),
          });
        }
        pending.reject(rejected);
      })
      .finally(() => {
        this.active.delete(pending);
        this.release(pending);
        if (this.epoch) this.flushQueue(this.epoch);
      });
  }

  private async responseHead(stream: DataStream, body: Uint8Array) {
    const head = await finishRequest(stream, body);
    if (head.error) throw new ProtocolError_(head.error);
    return head;
  }

  private async *readSync(stream: DataStream, body: Uint8Array, scope: string, base?: SyncBase): AsyncGenerator<SyncPart> {
    const head = await this.responseHead(stream, body);
    if (head.status !== 200 || asRecord(head.metadata).codec !== "json-u32be") {
      throw new DataPlaneError("invalid sync response");
    }
    const maximum = isBulkRead(scope) ? MAX_SYNC_READ_BYTES : MAX_SYNC_MESSAGE_BYTES;
    let pending: Pick<SyncBatch, "version" | "baseVersion" | "reset"> | undefined;
    let staged = new Map<string, unknown>();
    let initial = true, version = base?.version ?? null, remaining = MAX_SYNC_READ_BYTES;
    for await (const bytes of readMessages(stream.body(), maximum)) {
      if (!base && !initial) throw new DataPlaneError("multiple publications in a one-shot state view");
      const batch = decodeSyncBatch(bytes);
      remaining -= bytes.byteLength;
      if (remaining < 0) throw new DataPlaneError("sync publication exceeds byte budget");
      const first = pending === undefined;
      if (pending && (batch.version !== pending.version || batch.baseVersion !== pending.baseVersion || batch.reset !== pending.reset)) {
        throw new DataPlaneError("sync publication changed before completion");
      }
      confirmSyncBase(batch, initial, version, base?.recovering ?? false);
      if (first) staged = new Map(batch.reset ? undefined : base?.objects(initial));
      applySyncPart(staged, batch);
      if (batch.complete) {
        pending = undefined;
        version = batch.version;
        remaining = MAX_SYNC_READ_BYTES;
      } else {
        if (!batch.ops.length) throw new DataPlaneError("empty sync publication part");
        pending ??= { version: batch.version, baseVersion: batch.baseVersion, reset: batch.reset };
      }
      yield { batch, bytes: bytes.byteLength, first, initial, confirmed: batch.complete ? staged : undefined };
      if (batch.complete) initial = false;
    }
    if (pending || initial && !base) throw new DataPlaneError("incomplete sync publication");
  }

  private async readSnapshot(stream: DataStream, body: Uint8Array, scope: string) {
    let rows: ReadonlyMap<string, unknown> | undefined;
    for await (const part of this.readSync(stream, body, scope)) rows = part.confirmed;
    if (!rows) throw new DataPlaneError("sync snapshot is missing");
    return rows;
  }

  private exchange<T>(
    method: string, operation: string, body: Uint8Array, read: (stream: DataStream, body: Uint8Array) => Promise<T>,
    options: CallOptions, context: ClientDiagnosticDetail, metadata?: unknown, metadataBytes = 0, borrowBody = false,
  ): Promise<T> {
    return this.submit(operation, body.byteLength + metadataBytes, context, options, () => {
      const payload = borrowBody ? Uint8Array.from(body) : body;
      return (endpoint, budget, diagnosticId) => {
        const stream = endpoint.open({
          version: DATA_PLANE_VERSION, method, metadata: { ...asRecord(metadata), diagnosticId, operation },
          bodyLength: payload.byteLength, timeoutMs: budget,
        });
        return withTimeout(read(stream, payload), budget, "the daemon did not answer the request before its deadline",
          () => stream.reset(DataReset.Timeout));
      };
    });
  }

  private async readExchangeBody(stream: DataStream, body: Uint8Array): Promise<Uint8Array> {
    const head = await this.responseHead(stream, body);
    if (head.status !== 200) throw new ProtocolError_({ code: "internal", message: `RPC failed (${head.status})` });
    if (typeof head.bodyLength === "number" && head.bodyLength > MAX_RPC_BODY_BYTES) {
      stream.reset(DataReset.TooLarge);
      throw new ClientRequestTooLargeError();
    }
    return collectBody(stream.body(), MAX_RPC_BODY_BYTES);
  }

  private async identityOn(endpoint: DataEndpoint, timeoutMs = 10_000): Promise<HelloResult> {
    const stream = endpoint.open({
      version: DATA_PLANE_VERSION,
      method: "protocol.identity",
      metadata: null,
      bodyLength: 0,
      timeoutMs,
    });
    const operation = (async () => {
      const head = await finishRequest(stream);
      if (head.status === 404) {
        throw new PeerAuthenticationError("目标 daemon 不支持当前业务协议，请升级后重连");
      }
      if (head.error) throw new ProtocolError_(head.error);
      if (head.status !== 200) {
        throw new PeerAuthenticationError(`protocol.identity failed (${head.status})`);
      }
      const value = await collectBody(stream.body(), 8 * 1024);
      const identity = JSON.parse(decoder.decode(value)) as HelloResult;
      if (
        typeof identity.webProtocol !== "number" ||
        !Number.isSafeInteger(identity.webProtocol) ||
        identity.webProtocol <= 0
      ) {
        throw new PeerAuthenticationError("daemon 返回了无效的业务协议版本");
      }
      requireProtocolVersion(identity.webProtocol);
      this.verifyIdentity(identity);
      return identity;
    })();
    return withTimeout(operation, timeoutMs, "protocol.identity 超时", () =>
      stream.reset(DataReset.Timeout),
    );
  }

  private closeLive(subscription: Subscription): void {
    const streams = subscription.streams;
    subscription.streams = undefined;
    streams?.updates.reset(DataReset.Cancelled);
    streams?.history.reset(DataReset.Cancelled);
  }

  private async openLive(
    endpoint: DataEndpoint,
    subscription: Subscription,
    budget: number,
    source: string | undefined,
    sourceCurrent: () => boolean,
  ): Promise<TimelineSnapshot> {
    const query = subscription.query;
    const { sessionId } = query;
    this.closeLive(subscription);
    const full = () => new ProtocolError_({ code: "conflict", message: "live stream capacity reached" });
    if (!endpoint.hasStreamCapacity(2)) throw full();
    const body = encoder.encode(JSON.stringify({ sessionId } satisfies LiveOpen));
    const stream = endpoint.open({
      version: DATA_PLANE_VERSION, method: "live", metadata: null, bodyLength: body.byteLength,
    });
    // Claim both slots before yielding. The sync body waits for live
    // admission so history cannot miss an update between the two opens.
    const history = scopeReadBody("session.history", query);
    const snapshotStream = endpoint.open({
      version: DATA_PLANE_VERSION, method: "sync", metadata: null, bodyLength: history.byteLength, timeoutMs: budget,
    });
    const ownsStream = () => !this.stopped && subscription.streams?.updates === stream;
    const current = () => ownsStream() && sourceCurrent();
    subscription.streams = { updates: stream, history: snapshotStream, current };
    const operation = async (): Promise<TimelineSnapshot> => {
      const head = await this.responseHead(stream, body);
      const { codec, sessionId: owner, baseRevision } = asRecord(head.metadata);
      if (head.status !== 200 || codec !== "json-u32be" || owner !== sessionId ||
          typeof baseRevision !== "number" || !Number.isSafeInteger(baseRevision) || baseRevision < 0) {
        throw new DataPlaneError("invalid live response");
      }
      const objects = await this.readSnapshot(snapshotStream, history, "session.history");
      if (!current()) throw new DataPlaneError("live history invalidated during read");
      const snapshot = scopeValue("session.history", objects) as SessionSnapshot;
      if (snapshot.summary?.id !== sessionId || !Number.isSafeInteger(snapshot.seq) || snapshot.seq < baseRevision) {
        throw new DataPlaneError("invalid live history revision");
      }
      const confirmed = { ...snapshot, source, observation: objects.get("catalog.revision") };
      confirmLiveHistory(subscription.historyCache, sessionId, confirmed);
      if (!current()) throw new DataPlaneError("live history invalidated during confirmation");
      this.callListener(() => subscription.onSnapshot?.(confirmed, subscription.pendingRead === "initial"));
      if (!current()) throw new DataPlaneError("live history invalidated during publication");
      const model = subscription.executionModel ?? (() => confirmed.summary.modelId ?? null);
      void this.consumeLive(subscription, stream, baseRevision, snapshot.seq, current, ownsStream, model);
      return confirmed;
    };
    try {
      return await withTimeout(operation(), budget, "live history timed out", () => stream.reset(DataReset.Timeout));
    } catch (error) {
      if (ownsStream()) this.closeLive(subscription);
      throw error instanceof DataStreamResetError && error.code === DataReset.Refused ? full() : error;
    }
  }

  private async consumeLive(
    subscription: Subscription, stream: DataStream, revision: number, snapshotRevision: number,
    current: () => boolean, ownsStream: () => boolean, model: () => string | null,
  ): Promise<void> {
    const { sessionId } = subscription.query;
    try {
      for await (const bytes of readMessages(stream.body(), MAX_SYNC_MESSAGE_BYTES)) {
        if (!current()) return;
        const event = JSON.parse(decoder.decode(bytes)) as TimelineEvent;
        if (typeof event?.type !== "string") throw new DataPlaneError("invalid live update");
        const seq = ++revision;
        if (seq <= snapshotRevision) continue;
        confirmLiveUpdate(subscription.historyCache, sessionId, event, model, before => {
          if (current()) this.callListener(() => subscription.onEvent({ seq, sessionId, event }, before));
        });
      }
    } catch (error) {
      if (ownsStream()) this.report(error);
    } finally {
      if (ownsStream()) {
        this.closeLive(subscription);
        if (this.state === "ready") void this.fillGap(subscription);
      }
    }
  }

  private async fillGap(subscription: Subscription): Promise<void> {
    const needsRead = () => subscription.owned() && this.state === "ready" && !subscription.streams?.current();
    if (!needsRead() || subscription.pendingRead) return;
    subscription.retry.cancel();
    if (await this.readTimeline(subscription, "recovery").catch(() => null)) subscription.retry.confirmed();
    if (needsRead()) subscription.retry.schedule();
  }

  private flushQueue(epoch: symbol): void {
    while (this.queue.length && this.state === "ready" && this.epoch === epoch) {
      const endpoint = this.requestEndpoint();
      if (!endpoint) return;
      this.startCall(this.queue.shift()!, endpoint, epoch);
    }
  }

  private droppedTransport(epoch: symbol, close?: CloseReason): void {
    if (!this.isCurrentEpoch(epoch)) return;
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
    this.discardLogicalPeer("carrier ended; in-flight outcomes may be unknown");
    if (this.rtcEnabled) this.setRtcState("standby");
    this.setState("reconnecting");
    this.scheduleReconnect();
  }

  private ownFabric(link: FabricDataLink): void {
    this.releaseCarrier = code => {
      if (code === undefined) link.fabric.close();
      else link.close();
    };
  }

  private takeCarrier() {
    const close = this.releaseCarrier;
    this.releaseCarrier = undefined;
    return close;
  }

  private discardLogicalPeer(reason: string, closeCode?: number): void {
    this.clearConnectTimer();
    this.clearHeartbeat();
    const releaseCarrier = this.takeCarrier();
    const admission = this.routeAdmission;
    this.routeAdmission = null;
    admission?.abort();
    this.endpointLifecycleCleanup?.();
    this.endpointLifecycleCleanup = null;
    const endpoint = this.endpoint;
    this.endpoint = null;
    this.epoch = null;
    endpoint?.close(reason);
    this.closeRtc();
    if (closeCode === undefined) releaseCarrier?.();
    else if (!endpoint) releaseCarrier?.(closeCode, reason);
  }

  private async refreshRoute(redial: NonNullable<ClientOptions["redial"]>, signal: AbortSignal) {
    const fresh = await abortable(Promise.resolve().then(() => {
      signal.throwIfAborted();
      return redial(signal);
    }), signal);
    const dial = typeof fresh === "string" ? { url: fresh } : { ...fresh };
    if (!validDial(dial)) return null;
    dial.fabricRouteTicket ??= embeddedFabricRoute(dial.url);
    return dial;
  }

  private beginRouteAdmission(reason?: Error) {
    const controller = this.routeAdmission = new AbortController();
    const timer = setTimeout(() => controller.abort(reason), this.options.redialTimeoutMs ?? 10_000);
    const finish = () => {
      clearTimeout(timer);
      if (this.routeAdmission !== controller) return false;
      this.routeAdmission = null;
      return true;
    };
    return { signal: controller.signal, finish };
  }

  private async redial(): Promise<void> {
    const redial = this.options.redial;
    if (!redial) return;
    const { signal, finish } = this.beginRouteAdmission();
    const result = await this.refreshRoute(redial, signal).then(
      dial => ({ dial }), error => ({ error: error as unknown }),
    );
    if (!finish() || this.stopped) return;
    if ("error" in result) {
      if (accessDenied(result.error)) this.failClosed("the control plane denied renewed access");
      else this.scheduleReconnect();
      return;
    }
    const { dial } = result;
    if (!dial) {
      this.failClosed("the control plane returned an invalid peer route");
      return;
    }
    if (
      (this.admission.channelCredential && !dial.channelCredential) ||
      (this.admission.localServerProof && !dial.localServerProof) ||
      (this.admission.fabricRouteTicket && !dial.fabricRouteTicket)
    ) {
      this.failClosed("the refreshed route omitted its one-use E2EE credential");
      return;
    }
    this.dial(dial);
  }

  private scheduleReconnect(): void {
    if (
      this.stopped ||
      this.epoch ||
      this.reconnect.pending() ||
      this.routeAdmission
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
    this.reconnect.schedule(delay);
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
      await this.identityOn(endpoint, this.options.heartbeatTimeoutMs ?? HEARTBEAT_TIMEOUT_MS);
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
      this.rtcRetry.resetBackoff();
      if (this.state === "ready" && this.endpoint && this.epoch && !this.rtcNegotiating) {
        this.scheduleRtcRetry();
      }
    }
    if (this.state === "reconnecting") {
      this.attempt = 0;
      this.reconnect.cancel();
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

  private async switchEndpoint(
    link: Pick<RtcDataLink, "endpoint" | "close">, base: DataEndpoint, epoch: symbol, wanted: () => boolean,
  ): Promise<boolean> {
    const next = link.endpoint;
    if (next === base || next === this.endpoint) throw new DataPlaneError("RTC provider must create a fresh endpoint");
    const current = () => this.isCurrentEpoch(epoch) && this.endpoint === base && wanted();
    try {
      if (!current()) return false;
      await next.ready();
      const identity = await this.identityOn(next);
      if (!current()) return false;
      // Read-only observers can reopen on the authenticated replacement.
      // Finish in-flight commands and finite transfers before switching paths.
      if (this.active.size > 0 || base.hasOpenExchange(head =>
        head.method !== "live" && head.method !== "pty" &&
        !(head.method === "sync" && asRecord(head.metadata).watch === true),
      )) return false;
      const releaseCarrier = this.takeCarrier();
      const nextEpoch = Symbol("new-carrier-endpoint");
      this.endpoint = next; this.epoch = nextEpoch; this.connectionEpoch++;
      this.bindEndpoint(next, nextEpoch);
      base.close("connection path replaced; business subscriptions will rebuild");
      releaseCarrier?.();
      await this.activateEndpoint(next, nextEpoch, identity);
      return this.isCurrentEpoch(nextEpoch) && this.endpoint === next;
    } finally {
      if (this.endpoint !== next) link.close();
    }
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
    try {
      const factory = this.options.rtcFactory ?? openRtcDataLink;
      const link = await factory(base, requestId, detail => this.diagnostic("rtc", detail), { policy: "relay-allowed" });
      if (!await this.switchEndpoint(link, base, epoch, () => generation === this.rtcGeneration)) {
        if (this.rtcEnabled && !this.stopped && this.endpoint === base) this.scheduleRtcRetry();
        return;
      }
      this.rtcLink?.close(); this.rtcLink = link;
      this.rtcFailure_ = null; this.rtcFailures = 0; this.rtcPaused = false; this.rtcRetry.resetBackoff();
      this.setRtcState("connected"); outcome = "ok";
    } catch (error) {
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
    if (!this.rtcPaused && this.rtcEnabled && !this.stopped) this.rtcRetry.schedule();
  }

  private retryRtc(): void {
    if (!this.rtcEnabled || this.stopped || this.state !== "ready" || !this.endpoint || !this.epoch) return;
    if (this.routeAdmission || this.rtcNegotiating) {
      this.scheduleRtcRetry(); return;
    }
    if (this.endpoint.activePath === "rtc" && this.rtcLink?.endpoint.state === "open") return;
    void this.startRtc(this.endpoint, this.epoch);
  }

  private closeRtc(): void {
    this.rtcRetry.cancel();
    this.rtcGeneration += 1;
    this.rtcNegotiating = false;
    const link = this.rtcLink;
    this.rtcLink = null;
    link?.endpoint.close("RTC disabled or client closed");
    link?.close();
  }

  private release(pending: PendingCall): void {
    const { requestBytes } = pending.context;
    if (requestBytes === 0) return;
    this.pendingBytes = Math.max(0, this.pendingBytes - requestBytes);
    pending.context.requestBytes = 0;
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

  private isCurrentEpoch(epoch: symbol): boolean {
    return !this.stopped && this.epoch === epoch;
  }

  private scheduleAuthorizationRenewal(retryMs?: number): void {
    this.authorizationRenewal.cancel();
    if (this.stopped || this.state !== "ready" || !this.admission.channelCredential || !this.options.redial) return;
    const delay = retryMs ?? authorizationRenewalDelay(this.admission.fabricAuthorizationExpiresAt);
    this.authorizationRenewal.schedule(delay);
  }

  /** Prepare authenticated replacement admission while the current path keeps serving.
   * Only a successfully authenticated replacement retires the previous carrier. */
  private async renewAuthorization(): Promise<void> {
    const endpoint = this.endpoint, epoch = this.epoch, redial = this.options.redial;
    if (!endpoint || !epoch || !redial || this.stopped || this.state !== "ready") return;
    // Renew one physical connection at a time; do not race an RTC upgrade.
    if (this.routeAdmission || this.rtcNegotiating) {
      this.scheduleAuthorizationRenewal(1000); return;
    }
    const { signal, finish } = this.beginRouteAdmission(new Error("authorization renewal timed out or was cancelled"));
    const current = () => this.isCurrentEpoch(epoch) && this.endpoint === endpoint && !signal.aborted;
    try {
      const dial = await this.refreshRoute(redial, signal);
      if (!current()) return;
      if (!dial?.channelCredential || !dial.fabricRouteTicket) {
        this.failClosed("the renewed Hosted route omitted valid admission"); return;
      }
      const link = await this.openFabric(
        dial, { kind: "hosted", ...dial.channelCredential }, signal,
      );
      if (!await this.switchEndpoint(link, endpoint, epoch, () => !signal.aborted)) {
        // Keep serving busy work under its original server-enforced lease.
        // No credential/expiry mutation until the replacement is accepted.
        if (current()) this.scheduleAuthorizationRenewal(1000);
        return;
      }
      const { channelCredential, fabricRouteTicket, fabricAuthorizationExpiresAt } = dial;
      this.admission = { ...this.admission, channelCredential, fabricRouteTicket, fabricAuthorizationExpiresAt };
      this.ownFabric(link);
      this.rtcLink?.close(); this.rtcLink = null;
      this.scheduleAuthorizationRenewal();
    } catch (error) {
      if (this.stopped || this.endpoint !== endpoint || this.epoch !== epoch) return;
      if (accessDenied(error) || fatalConnectionError(error)) {
        this.failClosed("the control plane denied renewed access"); return;
      }
      this.report(error);
      // The server still enforces the original lease while admission is unavailable.
      if (this.state === "ready") this.scheduleAuthorizationRenewal(2000);
    } finally {
      finish();
    }
  }

  private setState(state: ConnectionState): void {
    if (this.state === state) return;
    this.state = state;
    if (state === "ready") this.scheduleAuthorizationRenewal();
    else this.authorizationRenewal.cancel();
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

/** Await admission without extending the lifetime of the connection. */
export function waitForReady(
  client: Client, timeoutMs: number, timeout: string | (() => Error), closed: string | (() => Error),
): Promise<void> {
  const closedError = () => typeof closed === "string" ? new Error(client.failure?.message ?? closed) : closed();
  if (client.connectionState === "ready") return Promise.resolve();
  if (client.connectionState === "closed") return Promise.reject(closedError());
  let stop: () => void;
  const ready = new Promise<void>((resolve, reject) => {
    stop = client.onStateChange(state => {
      if (state === "ready") resolve();
      else if (state === "closed") reject(closedError());
    });
  });
  return raceDeadline(ready, timeoutMs, timeout).finally(() => stop());
}

export function abortable<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return promise;
  return new Promise((resolve, reject) => {
    const cancel = () => reject(signal.reason ?? new DOMException("Cancelled", "AbortError"));
    if (signal.aborted) cancel();
    else signal.addEventListener("abort", cancel, { once: true });
    void promise.then(resolve, reject).finally(() => signal.removeEventListener("abort", cancel));
  });
}

export function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  message: string,
  expired?: () => void,
): Promise<T> {
  return raceDeadline(promise, timeoutMs, () => new ClientRequestTimeoutError(message), expired);
}

export function diagnosticId(prefix: string): string {
  try {
    return `${prefix}_${crypto.randomUUID()}`;
  } catch {
    return `${prefix}_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 12)}`;
  }
}

function rtcPhaseOf(error: unknown): RtcFailure["phase"] {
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

async function readContent(client: Client, method: string, args: BlobRead | ForkRead): Promise<unknown> {
  const body = encoder.encode(JSON.stringify(args));
  return client.stream({ method, metadata: null, body, response: "json" });
}

export async function exportFork(client: Client, args: ForkRead): Promise<ForkTransfer> {
  const value = await readContent(client, "session.forkExport", args) as ForkTransfer;
  if (!Array.isArray(value?.items)) throw new DataPlaneError("源机器没有返回可迁移的 Fork 历史。");
  return value;
}

export async function readBlobs(client: Client, sessionId: string, blobs: BlobRead["blobs"]): Promise<BlobPayload[]> {
  const rows = await readContent(client, "blob.read", { sessionId, blobs });
  if (!Array.isArray(rows) || rows.length !== blobs.length ||
      rows.some((row, index) => row?.id !== blobs[index]?.id || !Object.hasOwn(row, "value"))) {
    throw new DataPlaneError("the daemon did not return the requested blob payloads");
  }
  return rows;
}

export function errorName(error: unknown): string {
  if (error instanceof ProtocolError_) return `protocol.${error.detail.code}`;
  if (error instanceof Error && error.name) return error.name.slice(0, 80);
  return "Error";
}

function objectContext(value: unknown): ClientDiagnosticDetail {
  const { workspaceId, path } = asRecord(value);
  return {
    workspaceId: typeof workspaceId === "string" ? workspaceId : null,
    path: typeof path === "string" ? path : null,
  };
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

export function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function rtcAvailableHere(): boolean {
  return typeof globalThis.RTCPeerConnection === "function";
}
