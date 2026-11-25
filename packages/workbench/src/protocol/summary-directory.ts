import type { CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SessionPageRequest, SessionPageResult, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Target } from "./target";
import { type Client, type ClientOptions } from "./client";
import { MachineConnections, accessDenied, sameMachine, withDeadline, type MachineRetireReason, type MachineSource } from "./machine-connections";
import { readPages, readSessionPages } from "./scopes";
import { forgetScope, onScopeCachesCleared, persistScope, restoreScope, scopeCacheEpoch, scopeCacheKey, type ScopeCache, type ScopeObjects } from "./scope-cache";

export type SummarySource = MachineSource;
export type SummaryState = "deferred" | "waiting" | "loading" | "ready" | "offline" | "denied" | "timeout" | "unavailable" | "notChecked" | "partial" | "rateLimited";
export interface MachineSummary {
  catalogRevision?: number;
  catalogGeneration?: number;
  daemonInstanceId?: string;
  cached?: boolean;
  catalogErrors?: CatalogScopeError[];
  target: Target;
  version?: string;
  nextCursor?: string | null;
  projectPages?: Record<string, { nextCursor: string | null; error?: string | null }>;
  state: SummaryState;
  /** Refresh progress is independent of the last confirmed source state. */
  refreshing?: boolean;
  stateSource: "directory" | "daemon" | "request";
  observedAt: string;
  updatedAt: string | null;
  sessions: SessionSummary[];
  /** A complete current-work set; history paging is independent. */
  activeSessionKeys?: ReadonlySet<string>;
  activityComplete?: boolean;
  workspaces: WorkspaceInfo[];
}
export const machineReady = (row: MachineSummary) => row.state === "ready" || row.state === "partial";
export interface SummaryDirectory {
  sources: MachineSummary[];
  complete: boolean;
  checked: number;
}
// References/listeners only: the directory remains the sole row owner. The
// body store reads this view instead of running another summary synchronizer.
interface CatalogSource {
  read(): MachineSummary | undefined;
  history(workspaceId: string, complete: boolean, signal: AbortSignal): Promise<void>;
}
const clientSources = new WeakMap<Client, CatalogSource>();
export const bindCatalogSource = (client: Client, source: CatalogSource) => clientSources.set(client, source);
const sourceReaders = new WeakMap<Client, Set<(row: MachineSummary) => void>>();
export const catalogSourceSnapshot = (client: Client | null) => client && clientSources.get(client)?.read();
export function notifyCatalogSource(client: Client, row: MachineSummary, failed?: () => void) {
  for (const read of sourceReaders.get(client) ?? []) try { read(row); } catch { failed?.(); }
}
export function observeCatalogSource(client: Client, reader: (row: MachineSummary) => void): () => void {
  let readers = sourceReaders.get(client);
  if (!readers) {readers=new Set(); sourceReaders.set(client,readers);}
  readers.add(reader);
  const row = catalogSourceSnapshot(client); if (row) reader(row);
  return () => readers!.delete(reader);
}
export function readCatalogSource(client: Client): Promise<MachineSummary> {
  const current = catalogSourceSnapshot(client);
  if (current?.catalogRevision !== undefined && machineReady(current) && !current.refreshing) return Promise.resolve(current);
  return new Promise((resolve,reject) => {
    let stop = () => {};
    const timer = setTimeout(() => {stop(); reject(new Error("目录尚未就绪，请重试。"));}, 45_000);
    stop = observeCatalogSource(client, row => {
      if (row.catalogRevision !== undefined && machineReady(row) && !row.refreshing) {clearTimeout(timer); queueMicrotask(() => stop()); resolve(row);}
      else if (["denied","offline","timeout","unavailable"].includes(row.state)) {clearTimeout(timer); queueMicrotask(() => stop()); reject(new Error("目录读取未完成，请重试。"));}
    });
  });
}
/** Load history into the directory already used by the source's Workbench. */
export async function readWorkspaceHistory(client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
  await readCatalogSource(client);
  signal.throwIfAborted();
  const source = clientSources.get(client);
  if (!source) throw new Error("目录连接尚未恢复。");
  await source.history(workspaceId, complete, signal);
}

interface SourceRow extends MachineSummary {
  cache?: ScopeCache;
  attempted?: boolean;
  retry?: { at: number; step: number };
  hydrated?: boolean;
  dirty?: boolean;
  watch?: {
    client: Client;
    ready: Promise<void>;
    stop(): void;
    refresh(): Promise<void>;
    pass?: number;
  };
}

function summaryOf({ cache: _cache, watch: _watch, retry: _retry, attempted: _attempted, hydrated: _hydrated, dirty: _dirty, ...row }: SourceRow): MachineSummary {
  return row;
}
export const sessionObject = (workspace: string, session: string) => JSON.stringify(["session", workspace, session]);
const workspaceObject = (workspace: string) => JSON.stringify(["workspace", workspace]);
const errorsObject = JSON.stringify(["errors"]);
const pageObject = JSON.stringify(["page"]);

function cacheOf(row: SourceRow): ScopeCache {
  return row.cache ??= { objects: new Map(), recoverObjects: true };
}

type CacheRows = Pick<MachineSummary, "updatedAt"> & {
  objects: Array<[string, CatalogSessionRow | CatalogWorkspaceRow]>;
};

function matchesObject(key: string, value: unknown): boolean {
  if (key === errorsObject) return Array.isArray(value);
  if (key === pageObject) return value === null || typeof value === "string";
  if (!value || typeof value !== "object") return false;
  if ("summary" in value) {
    const row = (value as CatalogSessionRow).summary;
    return typeof row?.id === "string" && typeof row.workspaceId === "string" && key === sessionObject(row.workspaceId, row.id);
  }
  const row = (value as CatalogWorkspaceRow).workspace;
  return typeof row?.id === "string" && key === workspaceObject(row.id);
}

function validRows(row: CacheRows): boolean {
  if (!row || !Array.isArray(row.objects) || row.objects.length > 16_096) return false;
  let sessions = 0, workspaces = 0;
  return row.objects.every(entry => {
    if (!Array.isArray(entry) || entry.length !== 2 || entry[0] === errorsObject || !matchesObject(entry[0], entry[1])) return false;
    const value = entry[1];
    return "summary" in value
      ? ++sessions <= 12_000 && typeof value.summary.agentId === "string" &&
        typeof value.summary.status === "string" && Number.isFinite(value.summary.updatedAtMs)
      : ++workspaces <= 4096 && typeof value.workspace.name === "string" && typeof value.workspace.root === "string";
  });
}

function trimRows(row: CacheRows): CacheRows | null {
  if (!row.objects.length) return null;
  const sessionCount = row.objects.filter(([, value]) => "summary" in value).length;
  const halveSessions = sessionCount >= row.objects.length - sessionCount;
  let keep = Math.floor(Math.max(sessionCount, row.objects.length - sessionCount) / 2);
  return { ...row, objects: row.objects.filter(([, value]) => ("summary" in value) !== halveSessions || keep-- > 0) };
}

function cacheRows(row: SourceRow): CacheRows {
  const recent = [...row.sessions].sort((a, b) => b.updatedAtMs - a.updatedAtMs).slice(0, 500);
  const selected = new Set([...recent.map(s => sessionObject(s.workspaceId, s.id)), ...row.activeSessionKeys ?? []]);
  const keys = [...[...selected].slice(0, 12_000), ...row.workspaces.slice(0, 4096).map(w => workspaceObject(w.id))];
  const source = cacheOf(row).objects;
  const objects: CacheRows["objects"] = [];
  for (const key of keys) {
    const value = source.get(key) as CatalogSessionRow | CatalogWorkspaceRow | undefined;
    if (value) objects.push([key, value]);
  }
  return { objects, updatedAt: row.updatedAt };
}

function useObjects(row: SourceRow, objects: ScopeObjects): void {
  const sessions: SessionSummary[] = [], workspaces: WorkspaceInfo[] = [];
  const activeSessionKeys = new Set<string>();
  for (const [key, value] of objects) {
    if (!value || typeof value !== "object") continue;
    if ("summary" in value) {
      const item = value as CatalogSessionRow;
      sessions.push(item.summary);
      if (item.active) activeSessionKeys.add(key);
    } else if ("workspace" in value) {
      const item = value as CatalogWorkspaceRow;
      workspaces.push(item.workspace);
    }
  }
  Object.assign(row, { sessions, activeSessionKeys,
    workspaces: workspaces.length === row.workspaces.length && workspaces.every((value, index) => value === row.workspaces[index]) ? row.workspaces : workspaces,
    catalogErrors: objects.get(errorsObject) ?? [],
  });
  cacheOf(row).objects = objects;
}

const MAX_SOURCES = 32;
const MAX_ITEMS_PER_SOURCE = 500;
const CONCURRENCY = 2;
// A cold large metadata catalog can take seconds in the guest. Background
// reads remain bounded and leave foreground connection capacity available.
const SOURCE_TIMEOUT_MS = 45_000;
// Background refreshes do not redial a source that just timed out or was
// unreachable; an explicit or preferred refresh always retries it.
const RETRY_BACKOFF_MS = [60_000, 120_000, 300_000];

/** The bounded directory view for each authenticated source. */
export class MachineSummaryDirectory {
  private connections: MachineConnections;
  private ownsConnections: boolean;
  private stopInvalidation: () => void;
  private controller: AbortController | null = null;
  private disposed = false;
  private directoryDenied = false;
  private rows: SourceRow[] = [];
  private rotation = 0;
  private preferredIds = new Set<string>();
  /** Sources the user is looking at: read first, retried immediately and displaced last. */
  prefer(ids: Iterable<string>): void { this.preferredIds = new Set(ids); }
  private observers = new Set<(value: SummaryDirectory) => void>();
  private cacheScope = "";
  private cacheEpoch = scopeCacheEpoch();
  private stopCacheClear: () => void;
  private persistTimer: ReturnType<typeof setTimeout> | undefined;
  nextRetry(): number | undefined {
    let next = Infinity;
    for (const row of this.rows) {
      if (row.refreshing || row.target.online === false || !["timeout", "unavailable"].includes(row.state)) continue;
      next = Math.min(next, row.retry?.at ?? Infinity);
    }
    return Number.isFinite(next) ? next : undefined;
  }
  get value(): SummaryDirectory {return this.snapshot();}
  subscribe(observer: (value: SummaryDirectory) => void): () => void {
    this.observers.add(observer); observer(this.snapshot()); return () => this.observers.delete(observer);
  }
  constructor(source: SummarySource | MachineConnections, private options: Pick<ClientOptions, "socketFactory" | "onDiagnostic"> & { cacheScope?: () => Promise<string | null>; includeArchived?: boolean } = {}) {
    this.ownsConnections = !(source instanceof MachineConnections);
    this.connections = source instanceof MachineConnections ? source : new MachineConnections(source, options);
    this.stopCacheClear=onScopeCachesCleared(() => {
      for (const row of this.rows) this.deny(row);
      this.connections.invalidateAll(); this.emit();
    });
    this.stopInvalidation = this.connections.onInvalidated(target => {
      for (const row of this.rows) if (row.target.id === target.id || target.deviceHandle && row.target.deviceHandle === target.deviceHandle) {
        this.deny(row);
      }
      this.emit();
    });
  }

  async refresh({ signal, sourceIds, force = false }: { signal?: AbortSignal; sourceIds?: ReadonlySet<string>; force?: boolean } = {}): Promise<SummaryDirectory> {
    if (this.disposed) throw new Error("summary directory is closed");
    this.controller?.abort();
    const controller = new AbortController();
    this.controller = controller;
    const abort = () => controller.abort(signal?.reason);
    if (signal?.aborted) abort();
    else signal?.addEventListener("abort", abort, { once: true });
    try {
      const targets = await withDeadline(() => this.connections.targets(), SOURCE_TIMEOUT_MS, "machine directory timed out", controller.signal);
      controller.signal.throwIfAborted();
      this.directoryDenied = false;
      let scope=this.cacheScope;
      try {scope=await this.options.cacheScope?.() ?? "";} catch {/* A transient discovery error is not an identity change. */}
      if (this.cacheScope && scope !== this.cacheScope) {
        this.stopWatching(false);
        this.rows = [];
      }
      this.cacheScope = scope;
      // An omitted selection preserves the public bulk-directory API. The UI
      // supplies its expanded sources, including an empty set on first open.
      const eligible = targets.filter(target => !sourceIds || sourceIds.has(target.id));
      const start = this.rotation % Math.max(eligible.length, 1);
      const scheduled = [...eligible.slice(start), ...eligible.slice(0, start)].slice(0, MAX_SOURCES);
      this.rotation = (start + scheduled.length) % Math.max(eligible.length, 1);
      const activeKeys = new Set(scheduled.map(target => target.id));
      for (const row of this.rows) if (!targets.some(target => sameMachine(target,row.target))) this.deny(row);
      const prior = new Map<string, Pick<MachineSummary, "state" | "stateSource" | "observedAt">>();
      const rows = targets.map((target): SourceRow => {
        // Retain the most recent outcome, including a failed read. A retry must
        // not resurrect an older healthy state before the source answers.
        const previous = this.source(target);
        if (previous && previous.target.id !== target.id) {
          this.stopWatch(previous);
          previous.hydrated = true;
          previous.attempted = false;
          previous.retry = undefined;
        }
        const checking = activeKeys.has(target.id) && target.online !== false;
        if (previous) prior.set(target.id, {state: previous.state, stateSource: previous.stateSource, observedAt: previous.observedAt});
        if (checking && previous && previous.target.id === target.id && !force && !this.preferredIds.has(target.id) && (previous.retry?.at ?? 0) > Date.now()) {
          return Object.assign(previous, {target, refreshing: false});
        }
        const row: SourceRow = previous ?? {
          target, updatedAt: null, sessions: [], workspaces: [],
          state: "waiting", stateSource: "directory", observedAt: new Date().toISOString(),
        };
        row.target = target;
        row.refreshing = checking;
        if (!checking || !machineReady(row)) {
          row.state = sourceIds && !sourceIds.has(target.id) ? "deferred"
            : !activeKeys.has(target.id) ? "notChecked" : target.online === false ? "offline" : "waiting";
          row.stateSource = "directory";
          row.observedAt = new Date().toISOString();
          row.activityComplete = false;
        }
        return row;
      });
      const pendingRows = rows.filter(row => row.refreshing);
      this.rows = rows;
      if (scope) await Promise.all(rows.filter(row => !row.hydrated).map(async row => {
        row.hydrated = true;
        const cached = await restoreScope(scopeCacheKey(scope, row.target), validRows);
        if (cached && row.catalogRevision === undefined && !controller.signal.aborted && this.canPublish(row)) {
          useObjects(row, new Map(cached.objects));
          Object.assign(row, { cached: true, activityComplete: false, updatedAt: cached.updatedAt });
        }
      }));
      const emit = () => { if (!controller.signal.aborted) this.emit(); };
      const rank = (row: MachineSummary) => (this.preferredIds.has(row.target.id) ? 2 : 0) + (this.connections.hasReady(row.target) ? 1 : 0);
      pendingRows.sort((a,b) => rank(b) - rank(a));
      let index = 0;
      emit();
      await Promise.all(Array.from({ length: CONCURRENCY }, async () => {
        while (!controller.signal.aborted) {
          const current = index++;
          if (current >= pendingRows.length) return;
          const row = pendingRows[current]!;
          if (row.state === "offline") continue;
          if (row.state === "waiting") row.state = "loading";
          emit();
          const id = row.target.id;
          // Every source gets one read; afterwards only the user's sources may
          // close another source's live subscription to make room.
          const displace = force || this.preferredIds.has(id) || !row.attempted;
          row.attempted = true;
          try {
            await withDeadline(
              signal => this.connections.use(row.target, client => this.follow(row.target, client, force), signal, true, displace),
              SOURCE_TIMEOUT_MS, "summary source timed out", controller.signal,
            );
            if (controller.signal.aborted) return;
            if (!this.canPublish(row)) { emit(); continue; }
            row.retry = undefined;
            row.refreshing = false;
          } catch (error) {
            this.diagnostic("summary.read", classify(error), row.target.deviceHandle ?? id);
            if (controller.signal.aborted) return;
            if (!this.canPublish(row)) { emit(); continue; }
            if ((error as {code?: string})?.code === "capacity") {
              // Not a source failure: the last confirmed state remains.
              row.retry = undefined;
              Object.assign(row, prior.get(id) ?? {state: "notChecked"}, {refreshing: false});
              emit(); continue;
            }
            row.refreshing = false; row.activityComplete = false; row.state = classify(error); row.stateSource = "request"; row.observedAt = new Date().toISOString();
            if (row.state === "timeout" || row.state === "unavailable") {
              const step = Math.min((row.retry?.step ?? -1) + 1, RETRY_BACKOFF_MS.length - 1);
              row.retry = {step, at: Date.now() + RETRY_BACKOFF_MS[step]!};
            }
            // An authority rejection invalidates cached content immediately.
            if (row.state === "denied") { this.deny(row); }
          }
          emit();
        }
      }));
      if (controller.signal.aborted) throw new DOMException("Cancelled", "AbortError");
      return this.emit();
    } catch (error) {
      if (classify(error) === "denied" && !controller.signal.aborted) {
        this.directoryDenied = true;
        for (const row of this.rows) this.deny(row);
        this.connections.invalidateAll();
        this.diagnostic("summary.directory", "denied");
        return this.emit();
      }
      throw error;
    } finally { signal?.removeEventListener("abort", abort); if (this.controller === controller) this.controller = null; }
  }

  /** Drop demand without discarding the last confirmed view. */
  suspend(): void {
    if (this.disposed) return;
    this.stopWatching();
    for (const row of this.rows) {
      this.freeze(row);
      if (machineReady(row)) row.state = "deferred";
    }
    this.emit();
  }

  close(): void {
    this.disposed = true; this.observers.clear();
    this.stopWatching();
    this.rows = [];
    clearTimeout(this.persistTimer);
    this.stopInvalidation(); this.stopCacheClear();
    if (this.ownsConnections) this.connections.close();
  }

  private stopWatching(cancelRefresh = true): void {
    if (cancelRefresh) {
      this.controller?.abort();
      this.controller = null;
    }
    for (const row of this.rows) this.stopWatch(row);
  }

  private stopWatch(row: SourceRow): Client | undefined {
    const watch = row.watch;
    row.watch = undefined;
    if (watch) {
      clientSources.delete(watch.client);
      watch.stop();
      return watch.client;
    }
  }

  private freeze(row: MachineSummary, refreshing = false): void {
    row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
    row.refreshing = refreshing;
    row.cached = Boolean(row.updatedAt);
    row.activityComplete = false;
  }

  private source(target: Target): SourceRow | undefined {
    return this.rows.find(row => sameMachine(row.target, target));
  }

  private canPublish(row: SourceRow): boolean {
    return !this.disposed && !this.directoryDenied && row.state !== "denied" && this.rows.includes(row);
  }
  private snapshot(): SummaryDirectory {
    return { sources: this.rows.map(summaryOf), complete: !this.directoryDenied && this.rows.every(row => row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete === true)), checked: this.rows.filter(row => !row.refreshing && !["deferred","waiting","loading","notChecked"].includes(row.state)).length };
  }
  private emit(): SummaryDirectory {
    const value = this.snapshot();
    if (this.disposed) return value;
    for (const observer of [...this.observers]) {
      try {observer(value);} catch {this.diagnostic("summary.observer", "failed");}
    }
    for (const row of this.rows) {
      if (row.watch) notifyCatalogSource(row.watch.client, summaryOf(row), () => this.diagnostic("summary.reader", "failed"));
    }
    if (this.cacheScope && !this.persistTimer && this.rows.some(row => row.dirty)) {
      this.persistTimer = setTimeout(() => {
        this.persistTimer = undefined;
        for (const row of this.rows) if (row.dirty) {
          row.dirty = false;
          if (this.canPublish(row) && row.activityComplete) {
            void persistScope(scopeCacheKey(this.cacheScope, row.target), this.cacheEpoch, cacheRows(row), trimRows);
          }
        }
      }, 300);
    }
    return value;
  }
  private diagnostic(operation: string, outcome: string, sourceId?: string): void {
    try { this.options.onDiagnostic?.({ at: new Date().toISOString(), kind: "operation", detail: { operation, phase: "failure", outcome, sourceId: sourceId ?? null } }); } catch { /* observation cannot own a source connection */ }
  }
  private deny(row: SourceRow): void {
    const client = this.stopWatch(row);
    row.cache = undefined;
    row.dirty = false;
    void forgetScope(scopeCacheKey(this.cacheScope, row.target));
    Object.assign(row, {state:"denied",refreshing:false,stateSource:"request",observedAt:new Date().toISOString(),sessions:[],activeSessionKeys:undefined,activityComplete:false,workspaces:[],projectPages:undefined,updatedAt:null,nextCursor:null,version:undefined,catalogRevision:undefined,cached:false});
    if (client) notifyCatalogSource(client, summaryOf(row), () => this.diagnostic("summary.reader", "failed"));
  }
  async workspacePage(target: Target, workspaceId: string, cursor: string | null = null) {
    const row = this.source(target);
    const page = await this.useSource(target, client => this.currentPage(target, client, workspaceId, cursor, 10));
    if (row) this.installProjectPages(row, [page]);
    return page;
  }

  private installProjectPages(row: MachineSummary, pages: Pick<SessionPageResult, "workspaceId" | "nextCursor" | "error">[]) {
    if (!this.canPublish(row)) return;
    row.projectPages = { ...row.projectPages, ...Object.fromEntries(
      pages.map(({ workspaceId, nextCursor, error }) => [workspaceId!, { nextCursor, error }]),
    ) };
    this.emit();
  }

  private async history(row: SourceRow, client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
    const wanted = () => !signal.aborted && row.watch?.client === client;
    for await (const _page of readPages(cursor => this.currentPage(row.target, client, workspaceId, cursor, complete ? 100 : 10, wanted))) {
      this.emit();
      if (!complete || !wanted()) return;
    }
  }

  /** Continue a source's history without redialing or re-reading earlier pages. */
  async loadMore(target: Target, signal?: AbortSignal): Promise<void> {
    const row = this.source(target);
    if (!row?.nextCursor || !this.canPublish(row)) return;
    const cursor = row.nextCursor;
    const page = await this.useSource(target, client => this.currentPage(target,client,null,cursor,100), signal);
    if (signal?.aborted || !this.canPublish(row) || row.nextCursor !== cursor) return;
    row.nextCursor = page.nextCursor;
    row.state = page.nextCursor ? "partial" : "ready";
    this.emit();
  }
  private useSource<T>(target: Target, action: (client: Client) => Promise<T>, signal?: AbortSignal): Promise<T> {
    return this.connections.use(target, async client => {
      // A page read still answers from the source if the directory topic is recovering.
      try { await this.follow(target, client, false); }
      catch (error) { if (accessDenied(error)) throw error; }
      return action(client);
    }, signal, true);
  }
  /** The pool is closing this source's client; keep its last state as a snapshot. */
  private retire(row: SourceRow, client: Client, reason: MachineRetireReason): void {
    if (row.watch?.client !== client || reason === "denied") return;
    this.stopWatch(row);
    if (!this.canPublish(row) || reason === "disposed") return;
    // An interrupted first read has no prior snapshot to label as cached.
    this.freeze(row);
    this.diagnostic("summary.source", `retired-${reason}`, row.target.deviceHandle ?? row.target.id);
    this.emit();
  }
  private async follow(target: Target, client: Client, force: boolean): Promise<void> {
    const row = this.source(target);
    if (!row || !this.canPublish(row)) throw new DOMException("Cancelled", "AbortError");
    row.target.deviceHandle ??= client.identity?.machineId;
    row.target.fingerprint ??= client.identity?.fingerprint;
    const watch = row.watch;
    if (watch?.client === client) {
      if (client.connectionState !== "ready") throw new Error("目录连接尚未恢复，上次状态仍保留。 ");
      if (force || row.cached) await watch.refresh();
      else await watch.ready;
      if (row.cached) throw new Error("目录尚未恢复，上次状态仍保留。");
      return;
    }
    this.stopWatch(row);
    bindCatalogSource(client, {
      read: () => this.canPublish(row) ? summaryOf(row) : undefined,
      history: (id, complete, signal) => this.history(row, client, id, complete, signal),
    });
    const changedInstance = row.daemonInstanceId && row.daemonInstanceId !== client.identity?.daemonInstanceId;
    row.daemonInstanceId = client.identity?.daemonInstanceId;
    row.version = client.identity?.daemonVersion;
    if (changedInstance) {row.nextCursor=null; row.projectPages=undefined;}
    let removedWorkspaces = false;
    let revision = 0, previousPage: unknown;
    const cache = cacheOf(row);
    const scope = client.watchScope("directory", {
      query: this.options.includeArchived ?? false,
      cache,
      operation: "catalog.sync",
      onPublication: ({batch, bytes, first}, initial, requestId) => {
        for (const op of batch.ops) {
          if (op.op === "put" && !matchesObject(op.key, op.value)) throw new Error("invalid summary object identity");
        }
        if (first) {
          previousPage = cache.objects.get(pageObject);
          removedWorkspaces = false;
        }
        const removed = batch.ops.filter(op => op.op === "remove");
        removedWorkspaces ||= removed.some(op => op.key.startsWith('["workspace",'));
        revision = Number(batch.version);
        return {
          operation: "catalog.receive", requestId, phase: "finish", outcome: "ok", snapshot: initial,
          complete: batch.complete, revision, previousRevision: initial ? revision : Number(batch.baseVersion),
          summaryRows: batch.ops.filter(op => op.op === "put" && op.key.startsWith('["session",')).length,
          workspaceRows: batch.ops.filter(op => op.op === "put" && op.key.startsWith('["workspace",')).length,
          removedRows: removed.filter(op => op.key.startsWith('["session",')).length, responseBytes: bytes,
        };
      },
      onUnavailable: error => {
        if (!this.canPublish(row) || row.watch && row.watch.client !== client) return;
        if (error && accessDenied(error)) {
          this.deny(row);
          this.emit();
          return;
        }
        this.freeze(row, !error && client.connectionState === "ready");
        if (error && client.connectionState === "ready") row.state=classify(error);
        this.emit();
      },
    });
    const stop = scope.subscribe((objects, initial) => {
      if (!this.canPublish(row) || row.watch?.client !== client) return;
      if (initial) row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
      row.catalogRevision = revision;
      const page = objects.get(pageObject);
      if (initial || row.nextCursor === (previousPage ?? null)) {
        row.nextCursor = typeof page === "string" ? page : null;
      }
      useObjects(row, objects);
      row.activityComplete = !row.catalogErrors?.length;
      row.updatedAt = new Date().toISOString();
      row.dirty = true;
      if (initial || !row.cached) {
        row.state = row.nextCursor || row.workspaces.length > MAX_ITEMS_PER_SOURCE || row.catalogErrors?.length ? "partial" : "ready";
        Object.assign(row, { cached: false, refreshing: false, stateSource: "daemon", observedAt: row.updatedAt, retry: undefined });
      }
      if (initial || removedWorkspaces) this.repairVisible(target, client);
      this.emit();
    });
    const release = this.connections.retain(client, {
      retired: reason => this.retire(row, client, reason),
      preferred: () => this.preferredIds.has(target.id),
    });
    const followed = row.watch = {client, ready: scope.ready(), refresh: scope.refresh, stop: () => {stop(); release?.();}};
    try { await followed.ready; }
    catch (error) {
      if (client.connectionState === "closed" && row.watch === followed) this.stopWatch(row);
      throw error;
    }
  }

  private async currentPage(target: Target, client: Client, workspaceId: string | null, cursor: string | null, limit: number, wanted?: () => boolean) {
    const [page] = await this.currentPages(target, client, [{ workspaceId, cursor, limit }], wanted);
    if (!page || page.error) throw new Error(page?.error ?? "目标机器没有返回会话页。");
    return page;
  }

  private async currentPages(target: Target, client: Client, requests: SessionPageRequest[], wanted: () => boolean = () => true) {
    for (let attempt = 0; attempt < 3; attempt++) {
      const row = this.source(target);
      if (!row || !this.canPublish(row) || !wanted()) throw new DOMException("Cancelled", "AbortError");
      const generation = row.catalogGeneration, revision = row.catalogRevision;
      const cache = cacheOf(row);
      const views = requests.map(({ workspaceId, cursor, limit }) => {
        const key = JSON.stringify([workspaceId, cursor, limit, this.options.includeArchived ?? false]);
        const cached = cache.confirmedReads?.[key];
        const known = cached?.keys.every(key => cache.objects.has(key)) ? cached : undefined;
        return { key, known };
      });
      const pages = await readSessionPages(client, requests.map((request, index) => {
        const view = views[index]?.known;
        return view ? { ...request, ifNoneMatch: view.version } : request;
      }), this.options.includeArchived ?? false);
      if (!this.canPublish(row) || !wanted()) throw new DOMException("Cancelled", "AbortError");
      if (generation !== row.catalogGeneration || revision !== row.catalogRevision ||
          pages.some(page => !page.error && (page.catalogRevision ?? -1) < (revision ?? 0))) continue;

      const objects = new Map(cache.objects);
      const confirmedReads = { ...cache.confirmedReads };
      for (const [index, page] of pages.entries()) {
        if (page.error) continue;
        const keys = page.rows.map(item => {
          const key = sessionObject(item.summary.workspaceId, item.summary.id);
          objects.set(key, item);
          return key;
        });
        const { key, known } = views[index]!;
        if (page.notModified && !known) throw new Error("会话页缺少已确认的缓存。");
        if (page.etag) confirmedReads[key] = {
          version: page.etag,
          keys: page.notModified ? known!.keys : keys,
        };
      }
      useObjects(row, objects);
      cache.confirmedReads = confirmedReads;
      row.dirty = true;
      return pages;
    }
    throw new Error("目录正在变化，请重试此页。");
  }

  /** Load only previews needed by the project list. */
  private repairVisible(target: Target, client: Client): void {
    const row = this.source(target);
    const watch = row?.watch;
    if (!row || watch?.client !== client || !this.canPublish(row)) return;
    const pass = watch.pass = (watch.pass ?? 0) + 1;
    const live = () => this.canPublish(row) && row.watch === watch && watch.pass === pass;
    const fail = (error: unknown) => {
      if (!live()) return;
      if (classify(error) === "denied") {this.deny(row); this.emit();}
      else this.diagnostic("summary.repair", classify(error), target.deviceHandle ?? target.id);
    };
    void (async () => {
      const bad = new Set(row.catalogErrors?.map(e => e.workspaceId));
      const scopes=row.workspaces.filter(w => !bad.has(w.id) && (row.catalogErrors?.length || row.projectPages?.[w.id] || !w.agentSpace?.parentWorkspaceId && row.workspaces.some(c => c.agentSpace?.parentWorkspaceId === w.id))).slice(0,32);
      // First history stays independent. Project previews share bounded batches
      // of at most 10 scopes and 100 rows, so each group needs a single RTT.
      for (let offset = 0; offset < scopes.length; offset += 10) {
        if (!live()) return;
        const group = scopes.slice(offset, offset + 10);
        const pages = await this.currentPages(target, client, group.map(workspace => ({
          workspaceId: workspace.id, cursor: null, limit: row.projectPages?.[workspace.id] ? 10 : 5,
        })), live).catch(error => {
          if (accessDenied(error) || (error as Error)?.name === "AbortError") throw error;
          return group.map(({ id }) => ({
            workspaceId: id, nextCursor: row.projectPages?.[id]?.nextCursor ?? null, error: String(error instanceof Error ? error.message : error),
          }));
        });
        if (!live()) return;
        this.installProjectPages(row, pages);
      }
    })().catch(fail);
  }


}
function classify(error: unknown): SummaryState {
  const value = error as { status?: number; code?: string; detail?: { code?: string } };
  const code = value?.code ?? value?.detail?.code;
  if (accessDenied(error)) return "denied";
  if (value?.status === 429) return "rateLimited";
  if (value?.status === 409 || code === "machineOffline") return "offline";
  if ([408,504].includes(value?.status ?? 0) || code === "timeout" || (error instanceof Error && error.name === "ClientRequestTimeoutError")) return "timeout";
  return "unavailable";
}
