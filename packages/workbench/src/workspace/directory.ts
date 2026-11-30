import type { CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Target } from "../protocol/target";
import type { Client, ClientOptions } from "../protocol/client";
import { MachineConnections, accessDenied, sameMachine, withDeadline, type MachineSource, type MachineRetireReason } from "../protocol/machine-connections";
import { catalogSources, readSessionPage, readSessionPages, sessionObject, type CatalogSource } from "../protocol/scopes";
import { batchScopePublication, confirmedScopeReadKeys, linkScopeCache, notifyScopeCache, readPages, seedScopeObjects, sourceScopeCache, subscribeScopeCache } from "../protocol/scope-cache";
export { sessionObject } from "../protocol/scopes";
import { beginScopeRead, clearScopeQueryState, confirmScopeObject, forgetScope, invalidateScopeReads, memoScopeProjection, onScopeCachesCleared, restoreScope, scheduleScopePersistence, scopeCacheEpoch, scopeCacheKey, scopeQueryCursor, type ScopeCache } from "../protocol/scope-cache";

export type SummarySource = MachineSource;
export type SummaryState = "deferred" | "waiting" | "loading" | "ready" | "offline" | "denied" | "timeout" | "unavailable" | "notChecked" | "partial" | "rateLimited";
interface SourceStatus {
  target: Target;
  state: SummaryState;
  stateSource: "directory" | "daemon" | "request";
  observedAt: string;
  refreshing?: boolean;
  cached?: boolean;
}
type ScopeSubscription = {
  binding: CatalogSource;
  confirmed(): boolean;
  ready(): Promise<void>;
  stop(): void;
  refresh(): Promise<void>;
};
export const machineReady = ({ state }: SourceStatus) => state === "ready" || state === "partial";
const timedOut = (state: SummaryState) => state === "timeout" || state === "unavailable";
const TIMEOUT_MS = 45_000;
const RETRY_MS = [60_000, 120_000, 300_000];

function classify(error: unknown): SummaryState {
  const value = error as { status?: number; code?: string; detail?: { code?: string } };
  const code = value?.code ?? value?.detail?.code;
  if (accessDenied(error)) return "denied";
  if (value?.status === 429) return "rateLimited";
  if (value?.status === 409 || code === "machineOffline") return "offline";
  if ([408, 504].includes(value?.status ?? 0) || code === "timeout" || (error instanceof Error && error.name === "ClientRequestTimeoutError")) return "timeout";
  return "unavailable";
}

export interface MachineSummary extends SourceStatus {
  catalogRevision?: number;
  catalogErrors?: CatalogScopeError[];
  version?: string;
  nextCursor?: string | null;
  updatedAt: string | null;
  sessions: SessionSummary[];
  /** A complete current-work set; history paging is independent. */
  activeSessionKeys?: ReadonlySet<string>;
  pointChecks?: ScopeCache["observed"];
  activityComplete?: boolean;
  workspaces: WorkspaceInfo[];
}
export interface SummaryDirectory {
  sources: MachineSummary[];
  complete: boolean;
  checked: number;
}
export const catalogSourceSnapshot = (client: Client | null) => client && catalogSources.get(client)?.current;
type SessionIndex = { byId: Map<string, SessionSummary>; byWorkspace: Map<string, SessionSummary[]> };
const sessionIndexes = new WeakMap<SessionSummary[], SessionIndex>();
function sessionIndex(sessions: SessionSummary[]): SessionIndex {
  const existing = sessionIndexes.get(sessions);
  if (existing) return existing;
  const byId = new Map<string, SessionSummary>(), byWorkspace = new Map<string, SessionSummary[]>();
  for (const session of sessions) {
    if (!byId.has(session.id)) byId.set(session.id, session);
    const group = byWorkspace.get(session.workspaceId);
    if (group) group.push(session);
    else byWorkspace.set(session.workspaceId, [session]);
  }
  const index = { byId, byWorkspace };
  sessionIndexes.set(sessions, index);
  return index;
}
export function catalogWorkspaceSessions(sessions: SessionSummary[] | undefined, workspaceId?: string): readonly SessionSummary[] {
  return (sessions && workspaceId !== undefined ? sessionIndex(sessions).byWorkspace.get(workspaceId) : undefined) ?? [];
}
export function selectCatalogSession(sessions: SessionSummary[] | undefined, id: string | null, workspaceId?: string): SessionSummary | undefined {
  if (!id || !sessions) return;
  const index = sessionIndex(sessions);
  const indexed = index.byId.get(id);
  return workspaceId === undefined || indexed?.workspaceId === workspaceId
    ? indexed : index.byWorkspace.get(workspaceId)?.find(session => session.id === id);
}
export const catalogSession = (client: Client | null, id: string | null, workspaceId?: string) =>
  selectCatalogSession(catalogSourceSnapshot(client)?.sessions, id, workspaceId);
export function confirmSessionObservation(client: Client, summary: SessionSummary, observation: unknown) {
  if (Array.isArray(observation) && Number.isSafeInteger(observation[0]) && observation[0] >= 0
      && typeof observation[1] === "string" && /^[0-9a-f]{64}:[01]$/.test(observation[1])) {
    return catalogSources.get(client)?.confirm?.(summary, observation[0], observation[1]);
  }
}
export function notifyCatalogSource(client: Client, row: MachineSummary, failed?: () => void) {
  const source = row.state === "denied" ? {} : catalogSources.get(client) ?? {};
  source.current = row;
  source.onReaderError = failed;
  catalogSources.set(client, source);
  notifyScopeCache(sourceScopeCache(client));
}
export function observeCatalogSource(client: Client, reader: (row: MachineSummary) => void): () => void {
  let last = catalogSourceSnapshot(client);
  const stop = subscribeScopeCache(sourceScopeCache(client), () => {
    const source = catalogSources.get(client);
    if (last === source?.current) return;
    last = source?.current;
    if (last) try { reader(last); } catch { source?.onReaderError?.(); }
  });
  if (last) reader(last);
  return stop;
}
function awaitCatalogSource(client: Client, signal?: AbortSignal) {
  let stop = () => {};
  return withDeadline(() => new Promise<{ row: MachineSummary; source: CatalogSource }>((resolve, reject) => {
    stop = observeCatalogSource(client, row => {
      const source = catalogSources.get(client);
      if (source?.current === row && row.catalogRevision !== undefined && machineReady(row) && !row.refreshing) resolve({ row, source });
      else if (["denied", "offline", "timeout", "unavailable"].includes(row.state)) reject(new Error("目录读取未完成，请重试。"));
    });
  }), 45_000, "目录尚未就绪，请重试。", signal).finally(() => stop());
}
export function readCatalogSource(client: Client, signal?: AbortSignal): Promise<MachineSummary> {
  return awaitCatalogSource(client, signal).then(({ row }) => row);
}
/** Load history into the directory already used by the source's Workbench. */
export async function readWorkspaceHistory(client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
  const { source } = await awaitCatalogSource(client, signal);
  signal.throwIfAborted();
  const wanted = () => !signal.aborted && catalogSources.get(client) === source;
  if (!wanted()) throw new DOMException("Cancelled", "AbortError");
  const archived = source.includeArchived;
  if (archived === undefined) return;
  for await (const _page of readPages(cursor => readSessionPage(client,
    { workspaceId, cursor, limit: complete ? 100 : 10 }, archived, wanted))) {
    if (!complete || !wanted()) return;
  }
}

type DirectoryViewFields = Pick<MachineSummary, "sessions" | "workspaces" | "activeSessionKeys" | "catalogErrors">;

interface SourceRow extends Omit<MachineSummary, keyof DirectoryViewFields | "pointChecks" | "nextCursor" | "catalogRevision" | "activityComplete"> {
  watch?: ScopeSubscription & { client: Client };
  attempted?: boolean;
  retry?: { at: number; step: number };
  hydrated?: boolean;
  cache?: ScopeCache;
  dirty?: boolean;
}

function summaryOf({ cache, watch, retry: _retry, attempted: _attempted, hydrated: _hydrated, dirty: _dirty, ...row }: SourceRow): MachineSummary {
  const objects = directoryObjects(cache);
  return {
    ...row, ...objects,
    activityComplete: machineReady(row) && watch?.confirmed() === true && !objects.catalogErrors?.length,
    nextCursor: cache ? directoryCursor(cache) : null, pointChecks: cache?.observed,
    catalogRevision: cache?.version === undefined ? undefined : Number(cache.version),
  };
}
export const pointCheckedAt = (source: MachineSummary | null, session: SessionSummary) =>
  source?.pointChecks?.get(sessionObject(session.workspaceId, session.id))?.at ?? 0;
const workspaceObject = (workspace: string) => JSON.stringify(["workspace", workspace]);
const errorsObject = JSON.stringify(["errors"]);
const pageObject = JSON.stringify(["page"]);
const directoryPageQuery = "directory.page";

function directoryCursor(cache: ScopeCache): string | null {
  return scopeQueryCursor(cache, directoryPageQuery) ?? null;
}

function cacheOf(row: SourceRow): ScopeCache {
  return row.cache ??= { objects: new Map() };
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
    if (!Array.isArray(entry) || entry.length !== 2 || (entry[0] === errorsObject || entry[0] === pageObject) || !matchesObject(entry[0], entry[1])) return false;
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
  const cache = cacheOf(row);
  const { sessions, workspaces, activeSessionKeys } = directoryObjects(cache);
  const keys = new Set([...sessions].sort((a, b) => b.updatedAtMs - a.updatedAtMs).slice(0, 500)
    .map(s => sessionObject(s.workspaceId, s.id)));
  for (const key of activeSessionKeys ?? []) if (keys.size < 12_000) keys.add(key);
  for (const workspace of workspaces.slice(0, 4096)) keys.add(workspaceObject(workspace.id));
  const objects = [...keys].flatMap<CacheRows["objects"][number]>(key => {
    const value = cache.objects.get(key) as CatalogSessionRow | CatalogWorkspaceRow | undefined;
    return value ? [[key, value]] : [];
  });
  return { objects, updatedAt: row.updatedAt };
}

const emptyDirectory: DirectoryViewFields = { sessions: [], workspaces: [] };
const directorySelections = memoScopeProjection<DirectoryViewFields>();
const directoryObjects = (cache?: ScopeCache): DirectoryViewFields => {
  if (!cache) return emptyDirectory;
  const { objects } = cache;
  return directorySelections.read(cache, objects, previous => {
    const sessions: SessionSummary[] = [], workspaces: WorkspaceInfo[] = [];
    const activeSessionKeys = new Set<string>();
    for (const [key, value] of objects) {
      if (!value || typeof value !== "object") continue;
      if (key.startsWith('["session",') && "summary" in value) {
        const item = value as CatalogSessionRow;
        sessions.push(item.summary);
        if (item.active) activeSessionKeys.add(key);
      } else if (key.startsWith('["workspace",') && "workspace" in value) {
        workspaces.push((value as CatalogWorkspaceRow).workspace);
      }
    }
    return {
      sessions, activeSessionKeys, catalogErrors: (objects.get(errorsObject) ?? []) as CatalogScopeError[],
      workspaces: previous?.workspaces.length === workspaces.length &&
        workspaces.every((workspace, index) => workspace === previous.workspaces[index]) ? previous.workspaces : workspaces,
    };
  });
};

const MAX_ITEMS_PER_SOURCE = 500;

function directoryState(cache: ScopeCache): "partial" | "ready" {
  const { catalogErrors, workspaces } = directoryObjects(cache);
  return directoryCursor(cache) || workspaces.length > MAX_ITEMS_PER_SOURCE || catalogErrors?.length ? "partial" : "ready";
}

type CatalogOptions = Pick<ClientOptions, "socketFactory" | "onDiagnostic"> & {
  cacheScope?: () => Promise<string | null>;
  includeArchived?: boolean;
};

/** The directory selects session and workspace objects from each observed source. */
export class MachineSummaryDirectory {
  private readonly connections: MachineConnections;
  private rows: SourceRow[] = [];
  private owner = "";
  private directoryDenied = false;
  private readonly ownsConnections: boolean;
  private readonly unbind: () => void;
  private controller?: AbortController;
  private disposed = false;
  private rotation = 0;
  private preferred = new Set<string>();
  private observers = new Set<(view: SummaryDirectory) => void>();
  private publishedView?: SummaryDirectory;

  private cacheEpoch = scopeCacheEpoch();
  private readonly stopCacheClear: () => void;

  constructor(source: SummarySource | MachineConnections, private readonly options: CatalogOptions = {}) {
    this.ownsConnections = !(source instanceof MachineConnections);
    this.connections = source instanceof MachineConnections ? source : new MachineConnections(source, options);
    this.unbind = this.connections.onInvalidated(target => {
      let changed = false;
      for (const row of this.rows) {
        if (row.target.id === target.id || target.deviceHandle && row.target.deviceHandle === target.deviceHandle) {
          changed = this.deny(row) || changed;
        }
      }
      if (changed) this.emit();
    });
    this.stopCacheClear = onScopeCachesCleared(() => this.revoke());
  }

  snapshot = (): SummaryDirectory => this.publishedView ??= this.view();
  get value(): SummaryDirectory { return this.snapshot(); }
  prefer(ids: Iterable<string>): void { this.preferred = new Set(ids); }

  subscribe = (observer: (value: SummaryDirectory) => void): (() => void) => {
    this.observers.add(observer);
    observer(this.snapshot());
    return () => this.observers.delete(observer);
  };
  nextRetry(): number | undefined {
    let next: number | undefined;
    for (const row of this.rows) {
      if (row.retry && !row.refreshing && row.target.online !== false && timedOut(row.state)) {
        next = Math.min(next ?? row.retry.at, row.retry.at);
      }
    }
    return next;
  }
  private source(target: Target): SourceRow | undefined { return this.rows.find(row => sameMachine(row.target, target)); }
  private canPublish(row: SourceRow): boolean {
    return !this.disposed && !this.directoryDenied && row.state !== "denied" && this.rows.includes(row);
  }
  private stop(row: SourceRow): Client | undefined {
    if (row.cache) invalidateScopeReads(row.cache, directoryPageQuery);
    const watch = row.watch;
    row.watch = undefined;
    if (!watch) return;
    const owned = catalogSources.get(watch.client) === watch.binding;
    if (owned) catalogSources.delete(watch.client);
    watch.stop();
    if (owned) return watch.client;
  }

  private retired(row: SourceRow, client: Client, reason: MachineRetireReason): void {
    if (row.watch?.client !== client || reason === "denied") return;
    this.stop(row);
    if (this.canPublish(row) && reason !== "disposed") {
      this.freeze(row);
      this.diagnostic("summary.source", `retired-${reason}`, row.target.deviceHandle ?? row.target.id);
      this.emit();
    }
  }

  private async follow(row: SourceRow, client: Client, force: boolean): Promise<void> {
    if (!this.canPublish(row)) throw new DOMException("Cancelled", "AbortError");
    row.target.deviceHandle ??= client.identity?.machineId;
    row.target.fingerprint ??= client.identity?.fingerprint;
    const watch = row.watch;
    if (watch?.client === client) {
      if (client.connectionState !== "ready") throw new Error("目录连接尚未恢复，上次状态仍保留。 ");
      await (force || row.cached ? watch.refresh() : watch.ready());
      if (row.cached) throw new Error("目录尚未恢复，上次状态仍保留。");
      return;
    }

    this.stop(row);
    const observed = this.observe(row, client);
    const release = this.connections.retain(client, {
      retired: reason => this.retired(row, client, reason),
      preferred: () => this.preferred.has(row.target.id),
    });
    let stop: (() => void) | undefined;
    const followed = row.watch = {
      client, binding: observed.binding, confirmed: observed.confirmed, ready: observed.ready, refresh: observed.refresh,
      stop: () => { stop?.(); release?.(); },
    };
    const unsubscribe = observed.subscribe();
    if (row.watch === followed) stop = unsubscribe;
    else unsubscribe();
    try { await followed.ready(); }
    catch (error) {
      if (client.connectionState === "closed" && row.watch === followed) this.stop(row);
      throw error;
    }
  }

  private emit(): SummaryDirectory {
    const value = this.publishedView = this.view();
    if (this.disposed) return value;
    for (const observer of [...this.observers]) {
      try { observer(value); } catch { this.diagnostic("summary.observer", "failed"); }
      if (this.publishedView !== value) return this.publishedView ?? value;
    }
    for (const [index, row] of this.rows.entries()) {
      const source = value.sources[index]!;
      const watch = row.watch;
      if (watch && catalogSources.get(watch.client) === watch.binding) {
        notifyCatalogSource(watch.client, source, () => this.diagnostic("summary.reader", "failed"));
        if (this.publishedView !== value) return this.publishedView ?? value;
      }
      if (!this.owner || !row.dirty) continue;
      row.dirty = false;
      if (this.canPublish(row) && source.activityComplete) {
        scheduleScopePersistence(scopeCacheKey(this.owner, row.target), this.cacheEpoch, cacheRows(row), trimRows);
      }
    }
    return value;
  }
  private diagnostic(operation: string, outcome: string, sourceId?: string): void {
    try {
      this.options.onDiagnostic?.({ at: new Date().toISOString(), kind: "operation",
        detail: { operation, phase: "failure", outcome, sourceId: sourceId ?? null } });
    } catch { /* Observation cannot own the lease. */ }
  }

  suspend(): void {
    if (this.disposed) return;
    this.controller?.abort();
    for (const row of this.rows) {
      this.stop(row);
      this.freeze(row);
      if (machineReady(row)) row.state = "deferred";
    }
    this.emit();
  }
  close(): void {
    this.stopCacheClear();
    this.disposed = true;
    this.controller?.abort();
    this.observers.clear();
    for (const row of this.rows) this.stop(row);
    this.rows = [];
    this.publishedView = undefined;
    this.unbind();
    if (this.ownsConnections) this.connections.close();
  }
  private revoke(): void {
    for (const row of this.rows) this.deny(row);
    this.connections.invalidateAll();
    this.emit();
  }

  async refresh({ signal, sourceIds, force = false }: { signal?: AbortSignal; sourceIds?: ReadonlySet<string>; force?: boolean } = {}): Promise<SummaryDirectory> {
    if (this.disposed) throw new Error("summary directory is closed");
    this.controller?.abort();
    const controller = this.controller = new AbortController();
    const abort = () => controller.abort(signal?.reason);
    if (signal?.aborted) abort();
    else signal?.addEventListener("abort", abort, { once: true });
    const current = controller.signal;
    const publish = () => { if (!current.aborted) this.emit(); };
    try {
      const targets = await withDeadline(signal => this.connections.targets(signal), TIMEOUT_MS, "machine directory timed out", current);
      current.throwIfAborted();
      this.directoryDenied = false;
      let owner = this.owner;
      try { owner = await this.options.cacheScope?.() ?? ""; } catch { /* Keep the last confirmed owner. */ }
      current.throwIfAborted();
      if (this.owner && owner !== this.owner) {
        for (const row of this.rows) this.stop(row);
        this.rows = [];
      }
      this.owner = owner;
      const eligible = targets.filter(target => !sourceIds || sourceIds.has(target.id));
      const start = this.rotation % Math.max(eligible.length, 1);
      const scheduled = [...eligible.slice(start), ...eligible.slice(0, start)].slice(0, 32);
      this.rotation = (start + scheduled.length) % Math.max(eligible.length, 1);
      const active = new Set(scheduled.map(target => target.id));
      const prior = new Map<string, Pick<SourceRow, "state" | "stateSource" | "observedAt">>();
      for (const row of this.rows) if (!targets.some(target => sameMachine(target, row.target))) this.deny(row);
      this.rows = targets.map(target => {
        const previous = this.source(target);
        const row: SourceRow = previous ?? {
          target, state: "waiting", stateSource: "directory", observedAt: new Date().toISOString(), updatedAt: null,
        };
        if (row.target.id !== target.id) {
          this.stop(row);
          Object.assign(row, {hydrated: true, attempted: false, retry: undefined});
        } else if (row.retry && !force && !this.preferred.has(target.id) && row.retry.at > Date.now() && active.has(target.id) && target.online !== false) {
          return Object.assign(row, {target, refreshing: false});
        }
        if (previous) prior.set(target.id, {state: row.state, stateSource: row.stateSource, observedAt: row.observedAt});
        row.target = target;
        row.refreshing = active.has(target.id) && target.online !== false;
        if (!row.refreshing || !machineReady(row)) {
          row.state = sourceIds && !sourceIds.has(target.id) ? "deferred" : !active.has(target.id) ? "notChecked" : target.online === false ? "offline" : "waiting";
          row.stateSource = "directory";
          row.observedAt = new Date().toISOString();
        }
        return row;
      });
      const pending = this.rows.filter(row => row.refreshing);
      if (owner) await Promise.all(this.rows.filter(row => !row.hydrated).map(row => this.restore(row, current)));
      const rank = (row: SourceRow) => (this.preferred.has(row.target.id) ? 2 : 0) + (this.connections.hasReady(row.target) ? 1 : 0);
      pending.sort((left, right) => rank(right) - rank(left));
      publish();
      const queue = pending.values();
      await Promise.all([queue, queue].map(async pending => {
        for (const row of pending) {
          if (current.aborted) return;
          if (row.state === "offline") continue;
          if (row.state === "waiting") row.state = "loading";
          publish();
          const id = row.target.id;
          const displace = force || this.preferred.has(id) || !row.attempted;
          row.attempted = true;
          try {
            await withDeadline(
              signal => this.connections.use(row.target, client => this.follow(row, client, force), signal, true, displace),
              TIMEOUT_MS, "summary source timed out", current,
            );
            if (!current.aborted && this.canPublish(row)) Object.assign(row, {retry: undefined, refreshing: false});
          } catch (error) {
            const state = classify(error);
            this.diagnostic("summary.read", state, row.target.deviceHandle ?? id);
            if (current.aborted || !this.canPublish(row)) continue;
            row.refreshing = false;
            if ((error as { code?: string })?.code === "capacity") {
              Object.assign(row, prior.get(id) ?? {state: "notChecked"}, {retry: undefined});
            } else if (state === "denied") {
              this.deny(row);
            } else {
              Object.assign(row, {state, stateSource: "request", observedAt: new Date().toISOString()});
              if (timedOut(state)) {
                const step = Math.min((row.retry?.step ?? -1) + 1, RETRY_MS.length - 1);
                row.retry = {step, at: Date.now() + RETRY_MS[step]!};
              }
            }
          }
          publish();
        }
      }));
      current.throwIfAborted();
      return this.emit();
    } catch (error) {
      if (!current.aborted && accessDenied(error)) {
        this.directoryDenied = true;
        this.diagnostic("summary.directory", "denied");
        this.revoke();
        return this.snapshot();
      }
      throw error;
    } finally {
      signal?.removeEventListener("abort", abort);
      if (this.controller === controller) this.controller = undefined;
    }
  }

  private async restore(row: SourceRow, signal: AbortSignal): Promise<void> {
    row.hydrated = true;
    const cached = await restoreScope(scopeCacheKey(this.owner, row.target), validRows);
    if (cached && row.cache?.version === undefined && !signal.aborted && this.canPublish(row)) {
      seedScopeObjects(cacheOf(row), cached.objects);
      Object.assign(row, { cached: true, updatedAt: cached.updatedAt });
    }
  }
  private freeze(row: SourceRow, refreshing = false): void {
    row.refreshing = refreshing;
    row.cached = Boolean(row.updatedAt);
  }
  private view(): SummaryDirectory {
    const sources = this.rows.map(summaryOf);
    return {
      sources,
      complete: !this.directoryDenied && sources.every(row =>
        row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete === true)),
      checked: this.rows.filter(row => !row.refreshing && !["deferred", "waiting", "loading", "notChecked"].includes(row.state)).length,
    };
  }
  private deny(row: SourceRow): boolean {
    if (row.state === "denied" && !row.cache && !row.watch) return false;
    Object.assign(row, {state:"denied",refreshing:false,stateSource:"request",observedAt:new Date().toISOString(),updatedAt:null,version:undefined,cached:false});
    const client = this.stop(row);
    if (row.cache) clearScopeQueryState(row.cache, directoryPageQuery);
    row.cache = undefined;
    row.dirty = false;
    void forgetScope(scopeCacheKey(this.owner, row.target));
    if (client) notifyCatalogSource(client, summaryOf(row), () => this.diagnostic("summary.reader", "failed"));
    return true;
  }

  private get archived() { return this.options.includeArchived ?? false; }

  /** Continue a source's history without redialing or re-reading earlier pages. */
  async loadMore(target: Target, signal?: AbortSignal): Promise<void> {
    const row = this.source(target);
    if (!row?.cache || !directoryCursor(row.cache) || !this.canPublish(row)) return;
    const wanted = () => !signal?.aborted && this.canPublish(row);
    await this.connections.use(target, async client => {
      if (!wanted()) return;
      // A scoped read can still succeed while observation is recovering.
      try { await this.follow(row, client, false); }
      catch (error) { if (accessDenied(error)) throw error; }
      const cursor = directoryCursor(cacheOf(row));
      if (!cursor || !wanted()) return;
      await readSessionPage(client, { workspaceId: null, cursor, limit: 100 }, this.archived, wanted, {
        key: directoryPageQuery, prefix: directoryPageQuery, expectedCursor: cursor,
      });
    }, signal, true);
  }

  private observe(row: SourceRow, client: Client) {
    const cache = linkScopeCache(client, cacheOf(row));
    row.cache = cache;
    const current = () => this.canPublish(row) && catalogSources.get(client) === binding;
    const binding: CatalogSource = {
      current: summaryOf(row),
      pages: {
        active: current,
        accepted: continued => {
          if (continued) row.state = directoryState(cache);
          row.dirty = true;
          this.emit();
        },
      },
      confirm: (summary, revision, version) => batchScopePublication(cache, () => {
        if (!current()) return false;
        const key = sessionObject(summary.workspaceId, summary.id);
        const known = cache.objects.get(key) as CatalogSessionRow | undefined;
        const value = known?.version === version ? known : { summary, active: version.endsWith(":1"), version };
        if (!confirmScopeObject(cache, key, revision, value, client.identity?.daemonInstanceId)) return false;
        this.emit();
        return true;
      }),
      includeArchived: this.archived,
    };
    catalogSources.set(client, binding);
    row.version = client.identity?.daemonVersion;
    let removedWorkspace = false;
    const scope = client.watchScope("directory", {
      query: this.archived,
      cache,
      queryCursor: { key: directoryPageQuery, objectKey: pageObject },
      recoverObjects: true,
      operation: "catalog.sync",
      onPublication: ({batch, bytes, first}, initial, requestId) => {
        if (first) removedWorkspace = false;
        let summaryRows = 0, workspaceRows = 0, removedRows = 0;
        for (const op of batch.ops) {
          const { key } = op;
          if (op.op === "put" && !matchesObject(key, op.value)) throw new Error("invalid summary object identity");
          if (key.startsWith('["session",')) {
            if (op.op === "put") summaryRows++;
            else removedRows++;
          } else if (key.startsWith('["workspace",')) {
            if (op.op === "put") workspaceRows++;
            else removedWorkspace ||= cache.objects.has(key);
          }
        }
        const revision = Number(batch.version);
        return {
          operation: "catalog.receive", requestId, phase: "finish", outcome: "ok", snapshot: initial,
          complete: batch.complete, revision, previousRevision: initial ? revision : Number(batch.baseVersion),
          summaryRows, workspaceRows, removedRows, responseBytes: bytes,
        };
      },
      onUnavailable: error => {
        if (!current()) return;
        if (error && accessDenied(error)) {
          this.deny(row);
          this.emit();
          return;
        }
        row.version = client.identity?.daemonVersion;
        this.freeze(row, !error && client.connectionState === "ready");
        if (error && client.connectionState === "ready") row.state=classify(error);
        this.emit();
      },
    });
    const subscribe = () => scope.subscribe((_objects, initial) => {
      if (!current()) return;
      row.updatedAt = new Date().toISOString();
      row.dirty = true;
      if (initial || !row.cached) {
        row.state = directoryState(cache);
        Object.assign(row, { cached: false, refreshing: false, stateSource: "daemon", observedAt: row.updatedAt, retry: undefined });
      }
      if (initial || removedWorkspace) this.repairVisible(row, client);
      removedWorkspace = false;
      this.emit();
    });
    return { binding, subscribe, confirmed: () => current() && scope.confirmed(), ready: scope.ready, refresh: scope.refresh };
  }

  /** Load only previews needed by the project list. */
  private repairVisible(row: SourceRow, client: Client): void {
    const watch = row.watch;
    if (watch?.client !== client || !this.canPublish(row)) return;
    const target = row.target.deviceHandle ?? row.target.id;
    const live = beginScopeRead(cacheOf(row), `${directoryPageQuery}.repair`, client.identity?.daemonInstanceId,
      () => this.canPublish(row) && row.watch === watch);
    const fail = (error: unknown) => {
      if (!live()) return;
      if (classify(error) === "denied") {this.deny(row); this.emit();}
      else this.diagnostic("summary.repair", classify(error), target);
    };
    void (async () => {
      const previewed = new Set<string>();
      for (const key of confirmedScopeReadKeys(cacheOf(row))) {
        const [id, cursor] = JSON.parse(key) as [string | null, string | null];
        if (id && cursor === null) previewed.add(id);
      }
      const { catalogErrors, workspaces } = directoryObjects(row.cache);
      const unavailable = new Set(catalogErrors?.map(error => error.workspaceId));
      const parents = new Set(workspaces.map(workspace => workspace.agentSpace?.parentWorkspaceId));
      const scopes = workspaces.filter(({ id, agentSpace }) => !unavailable.has(id) &&
        (unavailable.size || previewed.has(id) || !agentSpace?.parentWorkspaceId && parents.has(id))).slice(0, 32);
      // Project previews share groups of at most ten scopes and one hundred rows.
      for (let offset = 0; offset < scopes.length && live(); offset += 10) {
        const group = scopes.slice(offset, offset + 10);
        try {
          const pages = await readSessionPages(client, group.map(({ id }) => ({
            workspaceId: id, cursor: null, limit: previewed.has(id) ? 10 : 5,
          })), this.archived, live);
          if (pages.some(page => page.error)) this.diagnostic("summary.repair", "partial", target);
        } catch (error) {
          if (accessDenied(error) || (error as Error)?.name === "AbortError") throw error;
          fail(error);
        }
      }
    })().catch(fail);
  }


}
