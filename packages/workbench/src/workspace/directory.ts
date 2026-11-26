import type { CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Target } from "../protocol/target";
import type { Client, ClientOptions } from "../protocol/client";
import { MachineConnections, accessDenied, sameMachine, withDeadline, type MachineSource, type MachineRetireReason } from "../protocol/machine-connections";
import { catalogSources, readPages, readSessionPage, readSessionPages, sessionObject } from "../protocol/scopes";
export { sessionObject } from "../protocol/scopes";
import { forgetScope, identifyScopeCache, reconcileScopeObject, onScopeCachesCleared, persistScope, restoreScope, scopeCacheEpoch, scopeCacheKey, type ScopeCache, type ScopeObjects } from "../protocol/scope-cache";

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
type ScopeSubscription = { ready: Promise<void>; stop(): void; refresh(): Promise<void> };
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
const sourceReaders = new WeakMap<Client, Set<(row: MachineSummary) => void>>();
export const catalogSourceSnapshot = (client: Client | null) => client && catalogSources.get(client)?.current;
export function confirmSessionObservation(client: Client, summary: SessionSummary, observation: unknown) {
  if (Array.isArray(observation) && Number.isSafeInteger(observation[0]) && observation[0] >= 0
      && typeof observation[1] === "string" && /^[0-9a-f]{64}:[01]$/.test(observation[1])) {
    return catalogSources.get(client)?.confirm?.(summary, observation[0], observation[1]);
  }
}
export function notifyCatalogSource(client: Client, row: MachineSummary, failed?: () => void) {
  const source = catalogSources.get(client);
  if (row.state === "denied") catalogSources.set(client, { current: row });
  else if (source) source.current = row;
  for (const read of sourceReaders.get(client) ?? []) try { read(row); } catch { failed?.(); }
}
export function observeCatalogSource(client: Client, reader: (row: MachineSummary) => void): () => void {
  let readers = sourceReaders.get(client);
  if (!readers) {readers=new Set(); sourceReaders.set(client,readers);}
  readers.add(reader);
  const row = catalogSourceSnapshot(client); if (row) reader(row);
  return () => readers!.delete(reader);
}
export function readCatalogSource(client: Client, signal?: AbortSignal): Promise<MachineSummary> {
  let stop = () => {};
  return withDeadline(() => new Promise<MachineSummary>((resolve, reject) => {
    stop = observeCatalogSource(client, row => {
      if (row.catalogRevision !== undefined && machineReady(row) && !row.refreshing) resolve(row);
      else if (["denied", "offline", "timeout", "unavailable"].includes(row.state)) reject(new Error("目录读取未完成，请重试。"));
    });
  }), 45_000, "目录尚未就绪，请重试。", signal).finally(() => stop());
}
/** Load history into the directory already used by the source's Workbench. */
export async function readWorkspaceHistory(client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
  await readCatalogSource(client, signal);
  signal.throwIfAborted();
  const source = catalogSources.get(client);
  if (!source) throw new Error("目录连接尚未恢复。");
  const archived = source.includeArchived;
  if (archived === undefined) return;
  const wanted = () => !signal.aborted && catalogSources.get(client) === source;
  for await (const _page of readPages(cursor => readSessionPage(client,
    { workspaceId, cursor, limit: complete ? 100 : 10 }, archived, wanted))) {
    if (!complete || !wanted()) return;
  }
}

type DirectoryViewFields = Pick<MachineSummary, "sessions" | "workspaces" | "activeSessionKeys" | "catalogErrors">;

interface SourceRow extends Omit<MachineSummary, keyof DirectoryViewFields | "pointChecks"> {
  watch?: ScopeSubscription & { client: Client; pass?: number };
  attempted?: boolean;
  retry?: { at: number; step: number };
  hydrated?: boolean;
  cache?: ScopeCache;
  generation?: symbol;
  dirty?: boolean;
}

function summaryOf({ cache, generation: _generation, watch: _watch, retry: _retry, attempted: _attempted, hydrated: _hydrated, dirty: _dirty, ...row }: SourceRow): MachineSummary {
  return { ...row, ...directoryObjects(cache), pointChecks: cache?.observed };
}
export const pointCheckedAt = (source: MachineSummary | null, session: SessionSummary) =>
  source?.pointChecks?.get(sessionObject(session.workspaceId, session.id))?.at ?? 0;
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
const selections = new WeakMap<ScopeCache, { objects: ScopeObjects; value: DirectoryViewFields }>();

function directoryObjects(cache?: ScopeCache): DirectoryViewFields {
  if (!cache) return emptyDirectory;
  const { objects } = cache, previous = selections.get(cache);
  if (previous?.objects === objects) return previous.value;
  const sessions: SessionSummary[] = [], workspaces: WorkspaceInfo[] = [];
  const activeSessionKeys = new Set<string>();
  for (const [key, value] of objects) {
    if (!value || typeof value !== "object") continue;
    if ("summary" in value) {
      const item = value as CatalogSessionRow;
      sessions.push(item.summary);
      if (item.active) activeSessionKeys.add(key);
    } else if ("workspace" in value) workspaces.push((value as CatalogWorkspaceRow).workspace);
  }
  const selection = {
    sessions, activeSessionKeys, catalogErrors: (objects.get(errorsObject) ?? []) as CatalogScopeError[],
    workspaces: previous?.value.workspaces.length === workspaces.length &&
      workspaces.every((workspace, index) => workspace === previous.value.workspaces[index]) ? previous.value.workspaces : workspaces,
  };
  selections.set(cache, { objects, value: selection });
  return selection;
}

const MAX_ITEMS_PER_SOURCE = 500;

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
  private persistTimer?: ReturnType<typeof setTimeout>;

  constructor(source: SummarySource | MachineConnections, private readonly options: CatalogOptions = {}) {
    this.ownsConnections = !(source instanceof MachineConnections);
    this.connections = source instanceof MachineConnections ? source : new MachineConnections(source, options);
    this.unbind = this.connections.onInvalidated(target => {
      for (const row of this.rows) if (row.target.id === target.id || target.deviceHandle && row.target.deviceHandle === target.deviceHandle) this.deny(row);
      this.emit();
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
    const watch = row.watch;
    row.watch = undefined;
    if (watch) {
      catalogSources.delete(watch.client);
      watch.stop();
      return watch.client;
    }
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
      await (force || row.cached ? watch.refresh() : watch.ready);
      if (row.cached) throw new Error("目录尚未恢复，上次状态仍保留。");
      return;
    }

    this.stop(row);
    const observed = this.observe(row, client);
    const release = this.connections.retain(client, {
      retired: reason => this.retired(row, client, reason),
      preferred: () => this.preferred.has(row.target.id),
    });
    const followed = row.watch = { ...observed, client, stop: () => { observed.stop(); release?.(); } };
    try { await followed.ready; }
    catch (error) {
      if (client.connectionState === "closed" && row.watch === followed) this.stop(row);
      throw error;
    }
  }

  private useSource<T>(target: Target, action: (client: Client) => Promise<T>, signal?: AbortSignal): Promise<T> {
    return this.connections.use(target, async client => {
      // A scoped read can still succeed while observation is recovering.
      try {
        const row = this.source(target);
        if (row) await this.follow(row, client, false);
      } catch (error) { if (accessDenied(error)) throw error; }
      return action(client);
    }, signal, true);
  }

  private emit(): SummaryDirectory {
    const value = this.publishedView = this.view();
    if (this.disposed) return value;
    for (const observer of [...this.observers]) {
      try { observer(value); } catch { this.diagnostic("summary.observer", "failed"); }
    }
    this.rows.forEach((row, index) => {
      const source = value.sources[index];
      if (row.watch && source) notifyCatalogSource(row.watch.client, source, () => this.diagnostic("summary.reader", "failed"));
    });
    if (this.owner && !this.persistTimer && this.rows.some(row => row.dirty)) {
      this.persistTimer = setTimeout(() => {
        this.persistTimer = undefined;
        for (const row of this.rows) if (row.dirty) {
          row.dirty = false;
          if (this.canPublish(row) && row.activityComplete) {
            void persistScope(scopeCacheKey(this.owner, row.target), this.cacheEpoch, cacheRows(row), trimRows);
          }
        }
      }, 300);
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
    clearTimeout(this.persistTimer);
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
      const targets = await withDeadline(() => this.connections.targets(), TIMEOUT_MS, "machine directory timed out", current);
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
          row.activityComplete = false;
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
            } else {
              Object.assign(row, {state, stateSource: "request", observedAt: new Date().toISOString()});
              row.activityComplete = false;
              if (timedOut(state)) {
                const step = Math.min((row.retry?.step ?? -1) + 1, RETRY_MS.length - 1);
                row.retry = {step, at: Date.now() + RETRY_MS[step]!};
              }
              if (state === "denied") this.deny(row);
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
    if (cached && row.catalogRevision === undefined && !signal.aborted && this.canPublish(row)) {
      cacheOf(row).objects = new Map(cached.objects);
      Object.assign(row, { cached: true, activityComplete: false, updatedAt: cached.updatedAt });
    }
  }
  private freeze(row: SourceRow, refreshing = false): void {
    row.generation = Symbol();
    row.refreshing = refreshing;
    row.cached = Boolean(row.updatedAt);
    row.activityComplete = false;
  }
  private view(): SummaryDirectory {
    return {
      sources: this.rows.map(summaryOf),
      complete: !this.directoryDenied && this.rows.every(row =>
        row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete === true)),
      checked: this.rows.filter(row => !row.refreshing && !["deferred", "waiting", "loading", "notChecked"].includes(row.state)).length,
    };
  }
  private deny(row: SourceRow): void {
    const client = this.stop(row);
    row.cache = undefined;
    row.dirty = false;
    void forgetScope(scopeCacheKey(this.owner, row.target));
    Object.assign(row, {state:"denied",refreshing:false,stateSource:"request",observedAt:new Date().toISOString(),activityComplete:false,updatedAt:null,nextCursor:null,version:undefined,catalogRevision:undefined,cached:false});
    if (client) notifyCatalogSource(client, summaryOf(row), () => this.diagnostic("summary.reader", "failed"));
  }

  async workspacePage(target: Target, workspaceId: string, cursor: string | null = null) {
    const row = this.source(target);
    if (!row) throw new DOMException("Cancelled", "AbortError");
    return this.useSource(target, client => readSessionPage(client,
      { workspaceId, cursor, limit: 10 }, this.archived, () => this.canPublish(row)));
  }

  private get archived() { return this.options.includeArchived ?? false; }

  /** Continue a source's history without redialing or re-reading earlier pages. */
  async loadMore(target: Target, signal?: AbortSignal): Promise<void> {
    const row = this.source(target);
    if (!row?.nextCursor || !this.canPublish(row)) return;
    const cursor = row.nextCursor;
    const wanted = () => !signal?.aborted && this.canPublish(row);
    const page = await this.useSource(target, client =>
      readSessionPage(client, { workspaceId: null, cursor, limit: 100 }, this.archived, wanted), signal);
    if (!wanted() || row.nextCursor !== cursor) return;
    row.nextCursor = page.nextCursor;
    row.state = page.nextCursor ? "partial" : "ready";
    this.emit();
  }

  private observe(row: SourceRow, client: Client) {
    const cache = cacheOf(row);
    catalogSources.set(client, {
      current: summaryOf(row),
      pages: {
        cache, fence: () => this.canPublish(row) && row.watch?.client === client ? row.generation : false,
        accepted: () => { row.dirty = true; this.emit(); },
      },
      confirm: (summary, revision, version) => {
        if (!this.canPublish(row) || row.watch?.client !== client ||
            cache.instance !== client.identity?.daemonInstanceId || revision < Number(cache.version ?? 0)) return false;
        const key = sessionObject(summary.workspaceId, summary.id);
        const latest = cache.observed?.get(key);
        if (latest && (latest.revision > revision || latest.revision === revision && latest.at !== undefined)) return false;
        const objects = new Map(cache.objects);
        const known = objects.get(key) as CatalogSessionRow | undefined;
        const value = known?.version === version ? known : { summary, active: version.endsWith(":1"), version };
        objects.set(key, reconcileScopeObject(cache, key, revision, value, Date.now()));
        cache.objects = objects;
        this.emit();
        return true;
      },
      includeArchived: this.archived,
    });
    const updateIdentity = () => {
      if (identifyScopeCache(cache, client.identity?.daemonInstanceId)) row.nextCursor = null;
      row.version = client.identity?.daemonVersion;
    };
    updateIdentity();
    let removedWorkspaces = false;
    let revision = 0, previousPage: unknown;
    const scope = client.watchScope("directory", {
      query: this.archived,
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
        updateIdentity();
        this.freeze(row, !error && client.connectionState === "ready");
        if (error && client.connectionState === "ready") row.state=classify(error);
        this.emit();
      },
    });
    const stop = scope.subscribe((objects, initial) => {
      if (!this.canPublish(row) || row.watch?.client !== client) return;
      if (initial) row.generation = Symbol();
      row.catalogRevision = revision;
      const page = objects.get(pageObject);
      if (initial || row.nextCursor === (previousPage ?? null)) {
        row.nextCursor = typeof page === "string" ? page : null;
      }
      const { catalogErrors, workspaces } = directoryObjects(row.cache);
      row.activityComplete = !catalogErrors?.length;
      row.updatedAt = new Date().toISOString();
      row.dirty = true;
      if (initial || !row.cached) {
        row.state = row.nextCursor || workspaces.length > MAX_ITEMS_PER_SOURCE || catalogErrors?.length ? "partial" : "ready";
        Object.assign(row, { cached: false, refreshing: false, stateSource: "daemon", observedAt: row.updatedAt, retry: undefined });
      }
      if (initial || removedWorkspaces) this.repairVisible(row, client);
      this.emit();
    });
    return { stop, ready: scope.ready(), refresh: scope.refresh };
  }

  /** Load only previews needed by the project list. */
  private repairVisible(row: SourceRow, client: Client): void {
    const watch = row.watch;
    if (watch?.client !== client || !this.canPublish(row)) return;
    const target = row.target.deviceHandle ?? row.target.id;
    const pass = watch.pass = (watch.pass ?? 0) + 1;
    const live = () => this.canPublish(row) && row.watch === watch && watch.pass === pass;
    const fail = (error: unknown) => {
      if (!live()) return;
      if (classify(error) === "denied") {this.deny(row); this.emit();}
      else this.diagnostic("summary.repair", classify(error), target);
    };
    void (async () => {
      const previewed = new Set<string>();
      for (const key of Object.keys(cacheOf(row).confirmedReads ?? {})) {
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
