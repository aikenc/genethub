import type { Target } from "../protocol/target";
import type { Client, ClientOptions } from "../protocol/client";
import { MachineConnections, accessDenied, followAbort, sameMachine, withDeadline, type MachineSource } from "../protocol/machine-connections";
import { catalogDiagnostic, catalogSources, directoryCursor, directoryObjects, directoryPage, machineReady, notifyCatalogSource, persistDirectory, readSessionPage, recordSessionSummary, repairDirectory, restoreDirectory, type CatalogSource, type DirectoryViewFields, type MachineSummary, type SummaryState } from "../protocol/scopes";
import { batchScopePublication, beginScopeRead, clearSourceScopeCache, forgetScope, onScopeCachesCleared, retireScopeReads, scopeCacheKey, sourceScopeCache, type ScopeCache } from "../protocol/scope-cache";
import { retainScopeObservation } from "../protocol/sync";
export { catalogSession, catalogSourceSnapshot, catalogWorkspaceSessions, confirmSessionObservation, machineReady,
  notifyCatalogSource, observeCatalogSource, pointCheckedAt, readCatalogSource, readWorkspaceHistory, selectCatalogSession,
  sessionObject, type MachineSummary, type SummaryState } from "../protocol/scopes";

export type SummarySource = MachineSource;
export interface SummaryDirectory {
  sources: MachineSummary[];
  complete: boolean;
  checked: number;
}

const now = () => new Date().toISOString();
const { key: pageKey } = directoryPage;
const timeout = 45_000;
const retries = [60_000, 120_000, 300_000];
const failed = (state: SummaryState) => state === "timeout" || state === "unavailable";
function classify(error: unknown): SummaryState {
  const e = error as { status?: number; code?: string; detail?: { code?: string }; name?: string } | undefined;
  if (accessDenied(error)) return "denied";
  if (e?.status === 429) return "rateLimited";
  if (e?.status === 409 || (e?.code ?? e?.detail?.code) === "machineOffline") return "offline";
  if (e?.status === 408 || e?.status === 504 || (e?.code ?? e?.detail?.code) === "timeout" || e?.name === "ClientRequestTimeoutError") return "timeout";
  return "unavailable";
}

type Status = Omit<MachineSummary, keyof DirectoryViewFields | "activityComplete" | "catalogRevision" | "nextCursor" | "pointChecks">;
type Row = { status: Status; cache?: ScopeCache; watch?: Watch; attempted?: boolean; restored?: boolean; retryAt?: number; failures?: number };
type Watch = { client: Client; binding: CatalogSource; confirmed(): boolean; ready(): Promise<void>; refresh(): Promise<void>; stop(): void };
type Options = Pick<ClientOptions, "socketFactory" | "onDiagnostic"> & { cacheScope?: () => Promise<string | null>; includeArchived?: boolean };
function summary({ status, cache, watch }: Row): MachineSummary {
  const objects = directoryObjects(cache);
  return { ...status, ...objects, catalogRevision: cache?.version === undefined ? undefined : Number(cache.version),
    nextCursor: cache ? directoryCursor(cache) : null, pointChecks: cache?.observed,
    activityComplete: machineReady(status) && !!watch?.confirmed() && !objects.catalogErrors?.length };
}
const observedState = (cache: ScopeCache) => directoryCursor(cache) || directoryObjects(cache).catalogErrors?.length || directoryObjects(cache).workspaces.length > 500 ? "partial" : "ready";

export class MachineSummaryDirectory {
  private readonly pool: MachineConnections;
  private rows: Row[] = [];
  private owner = "";
  private denied = false;
  private closed = false;
  private rotation = 0;
  private preferred = new Set<string>();
  private request?: AbortController;
  private observers = new Set<(value: SummaryDirectory) => void>();
  private published?: SummaryDirectory;
  private readonly cleanup: () => void;

  constructor(source: SummarySource | MachineConnections, private readonly options: Options = {}) {
    this.pool = source instanceof MachineConnections ? source : new MachineConnections(source, options);
    const stop = this.pool.onInvalidated(target => {
      const row = this.find(target);
      if (row && row.status.state !== "denied") { this.deny(row); this.emit(); }
    });
    const clear = onScopeCachesCleared(() => this.revoke());
    this.cleanup = () => { stop(); clear(); if (source !== this.pool) this.pool.close(); };
  }

  private find(target: Target) { return this.rows.find(row => sameMachine(row.status.target, target)); }
  private current(row: Row) { return !this.closed && !this.denied && row.status.state !== "denied" && this.rows.includes(row); }
  private cacheKey(row: Row) { return scopeCacheKey(this.owner, row.status.target); }
  private get archived() { return this.options.includeArchived ?? false; }
  prefer(ids: Iterable<string>) { this.preferred = new Set(ids); }
  nextRetry() {
    const times = this.rows.flatMap(({ status, retryAt }) =>
      retryAt && failed(status.state) && !status.refreshing && status.target.online !== false ? [retryAt] : []);
    return times.length ? Math.min(...times) : undefined;
  }
  snapshot = (): SummaryDirectory => this.published ??= this.project();
  get value() { return this.snapshot(); }
  subscribe = (observer: (value: SummaryDirectory) => void) => {
    this.observers.add(observer);
    observer(this.snapshot());
    return () => { this.observers.delete(observer); };
  };
  private project(): SummaryDirectory {
    const sources = this.rows.map(summary);
    return { sources, complete: !this.denied && sources.every(row => row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete)),
      checked: sources.filter(row => !row.refreshing && !["deferred", "waiting", "loading", "notChecked"].includes(row.state)).length };
  }
  private emit() {
    const value = this.published = this.project();
    this.rows.forEach(({ watch }, i) => {
      if (this.published === value && watch && catalogSources.get(watch.client) === watch.binding) {
        notifyCatalogSource(watch.client, value.sources[i]!);
      }
    });
    for (const observer of this.observers) {
      if (this.published !== value) break;
      try { observer(value); } catch { /* Other listeners still receive the directory. */ }
    }
    return this.published ?? value;
  }
  private detach(row: Row) {
    const watch = row.watch;
    row.watch = undefined;
    if (!watch) return;
    const owned = catalogSources.get(watch.client) === watch.binding;
    if (owned) catalogSources.delete(watch.client);
    watch.stop();
    return owned ? watch.client : undefined;
  }
  private deny(row: Row) {
    const client = this.detach(row);
    if (row.cache) retireScopeReads(row.cache, pageKey);
    row.cache = undefined;
    Object.assign(row.status, { state: "denied", stateSource: "request", observedAt: now(), updatedAt: null, refreshing: false, cached: false, version: undefined });
    void forgetScope(this.cacheKey(row));
    if (client) batchScopePublication(sourceScopeCache(client), () => {
      clearSourceScopeCache(client);
      notifyCatalogSource(client, summary(row));
    });
  }
  private revoke() { this.rows.forEach(row => this.deny(row)); this.pool.invalidateAll(); this.emit(); }
  suspend() {
    this.request?.abort();
    this.rows.forEach(row => {
      this.detach(row);
      const { status } = row;
      Object.assign(status, { refreshing: false, cached: !!status.updatedAt, state: machineReady(status) ? "deferred" : status.state });
    });
    this.emit();
  }
  close() {
    this.closed = true;
    this.request?.abort();
    this.observers.clear();
    this.rows.forEach(row => this.detach(row));
    this.rows = [];
    this.published = undefined;
    this.cleanup();
  }

  async refresh({ signal, sourceIds, force = false }: { signal?: AbortSignal; sourceIds?: ReadonlySet<string>; force?: boolean } = {}) {
    if (this.closed) throw new Error("summary directory is closed");
    this.request?.abort();
    const request = this.request = new AbortController(), unlink = followAbort(signal, request), current = request.signal;
    const publish = () => { if (!current.aborted) this.emit(); };
    try {
      const targets = await withDeadline(signal => this.pool.targets(signal), timeout, "machine directory timed out", current);
      const owner = await this.options.cacheScope?.().catch(() => this.owner) ?? "";
      current.throwIfAborted();
      this.denied = false;
      if (owner !== this.owner) { this.rows.forEach(row => this.detach(row)); this.rows = []; }
      this.owner = owner;
      const eligible = targets.filter(t => !sourceIds || sourceIds.has(t.id));
      const start = this.rotation % Math.max(1, eligible.length);
      const scheduled = new Set([...eligible.slice(start), ...eligible.slice(0, start)].slice(0, 32));
      this.rotation = start + scheduled.size;
      const prior = new Map<Row, Status>();
      for (const row of this.rows) if (!targets.some(target => sameMachine(target, row.status.target))) this.deny(row);
      this.rows = targets.map(target => {
        const row: Row = this.find(target) ?? { status: { target, state: "waiting", stateSource: "directory", observedAt: now(), updatedAt: null } };
        const { status } = row;
        if (status.target.id !== target.id) {
          this.detach(row);
          Object.assign(row, { attempted: false, restored: true, retryAt: undefined });
        }
        prior.set(row, { ...status });
        status.target = target;
        const backoff = !force && !this.preferred.has(target.id) && (row.retryAt ?? 0) > Date.now();
        const state = sourceIds && !sourceIds.has(target.id) ? "deferred" : !scheduled.has(target) ? "notChecked" : target.online === false ? "offline" : "waiting";
        status.refreshing = state === "waiting" && !backoff;
        if (!backoff && (!status.refreshing || !machineReady(status))) Object.assign(status, { state, stateSource: "directory", observedAt: now() });
        return row;
      });
      await Promise.all(this.rows.filter(row => owner && !row.restored).map(async row => {
        const active = () => !current.aborted && this.current(row);
        const data = await restoreDirectory(this.cacheKey(row), row.cache ??= { objects: new Map() }, active);
        if (active()) {
          row.restored = true;
          if (data) Object.assign(row.status, { cached: true, updatedAt: data.updatedAt });
        }
      }));
      const rank = (row: Row) => Number(this.preferred.has(row.status.target.id)) * 2 + Number(this.pool.hasReady(row.status.target));
      const queue = this.rows.filter(row => row.status.refreshing).sort((a, b) => rank(b) - rank(a)).values();
      publish();
      const worker = async () => {
        for (const row of queue) {
          current.throwIfAborted();
          const { status } = row;
          if (status.state === "waiting") status.state = "loading";
          publish();
          const displace = force || this.preferred.has(status.target.id) || !row.attempted;
          row.attempted = true;
          try {
            await withDeadline(s => this.pool.use(status.target, client => this.follow(row, client, force), s, true, displace), timeout, "summary source timed out", current);
            if (this.current(row)) Object.assign(row, { retryAt: undefined, failures: 0 });
          } catch (error) {
            if (current.aborted || !this.current(row)) continue;
            if ((error as { code?: string })?.code === "capacity") Object.assign(status, prior.get(row), { target: status.target });
            else this.unavailable(row, error);
          }
          if (!current.aborted) status.refreshing = false;
          publish();
        }
      };
      await Promise.all([worker(), worker()]);
      current.throwIfAborted();
      return this.emit();
    } catch (error) {
      if (current.aborted || !accessDenied(error)) throw error;
      this.denied = true;
      this.revoke();
      return this.snapshot();
    } finally { unlink(); if (this.request === request) this.request = undefined; }
  }

  private unavailable(row: Row, error?: unknown) {
    const state = classify(error), { status } = row;
    if (state === "denied") { this.deny(row); return; }
    status.cached = !!status.updatedAt;
    if (!error) return;
    Object.assign(status, { state, stateSource: "request", observedAt: now() });
    if (failed(state)) {
      const step = row.failures ?? 0;
      row.retryAt = Date.now() + retries[step]!;
      row.failures = Math.min(step + 1, retries.length - 1);
    }
  }
  private async follow(row: Row, client: Client, force = false) {
    if (!this.current(row)) throw new DOMException("Cancelled", "AbortError");
    const { status } = row;
    status.target.deviceHandle ??= client.identity?.machineId;
    status.target.fingerprint ??= client.identity?.fingerprint;
    if (row.watch?.client !== client) this.bind(row, client);
    const watch = row.watch!;
    if (client.connectionState !== "ready") throw new Error("目录连接尚未恢复，上次状态仍保留。");
    await (force || status.cached ? watch.refresh() : watch.ready());
    if (status.cached) throw new Error("目录尚未恢复，上次状态仍保留。");
  }
  async loadMore(target: Target, signal?: AbortSignal) {
    const row = this.find(target);
    if (!row?.cache || !directoryCursor(row.cache) || !this.current(row)) return;
    const wanted = () => !signal?.aborted && this.current(row);
    await this.pool.use(target, async client => {
      if (!wanted()) return;
      try { await this.follow(row, client); } catch (error) { if (accessDenied(error)) throw error; }
      const next = row.cache && directoryCursor(row.cache);
      if (next && wanted()) await readSessionPage(client, { workspaceId: null, cursor: next, limit: 100 }, this.archived, wanted,
        { key: pageKey, prefix: pageKey, expectedCursor: next });
    }, signal, true);
  }
  private bind(row: Row, client: Client) {
    this.detach(row);
    const { status, cache: prior } = row;
    const cache = row.cache = sourceScopeCache(client);
    if (prior && prior !== cache) sourceScopeCache(client, {
      objects: prior.objects, instance: prior.instance, version: prior.version,
    });
    const current = () => this.current(row) && catalogSources.get(client) === binding;
    const publish = (state = status.state) => {
      status.state = state;
      this.emit();
      if (current() && row.watch?.confirmed() && !directoryObjects(cache).catalogErrors?.length) persistDirectory(this.cacheKey(row), cache, status.updatedAt);
    };
    const binding: CatalogSource = {
      current: summary(row), includeArchived: this.archived, instance: client.identity?.daemonInstanceId,
      pages: { active: current, accepted: continued => publish(continued ? observedState(cache) : status.state) },
      confirm: (item, revision, version) => batchScopePublication(cache, () => {
        if (!current()) return false;
        if (!recordSessionSummary(cache, client, item, revision, version)) return false;
        this.emit();
        return true;
      }),
    };
    const scope = client.watchScope("directory", {
      query: this.archived, cache, queryCursor: directoryPage, recoverObjects: true, operation: "catalog.sync",
      onPublication: catalogDiagnostic,
      onUnavailable: error => {
        if (!current()) return;
        retireScopeReads(cache, pageKey + ".repair");
        this.unavailable(row, error);
        this.emit();
      },
    });
    const release = this.pool.retain(client, {
      preferred: () => this.preferred.has(status.target.id),
      retired: reason => {
        if (row.watch?.client !== client || reason === "denied") return;
        this.detach(row);
        status.refreshing = false;
        status.cached = !!status.updatedAt;
        if (this.current(row) && reason !== "disposed") this.emit();
      },
    });
    let stop: (() => void) | undefined;
    const watch = row.watch = { client, binding, ready: scope.ready, refresh: scope.refresh, confirmed: () => current() && scope.confirmed(),
      stop: () => { stop?.(); release?.(); } };
    catalogSources.set(client, binding);
    status.version = client.identity?.daemonVersion;
    let workspaces = directoryObjects(cache).workspaces;
    stop = retainScopeObservation(() => row.watch === watch && current(), () => scope.subscribe((_value, initial) => {
      if (!current()) return;
      binding.instance = client.identity?.daemonInstanceId;
      status.updatedAt = now();
      if (initial || !status.cached) {
        Object.assign(status, { cached: false, refreshing: false, stateSource: "daemon", observedAt: status.updatedAt });
        row.retryAt = row.failures = undefined;
      }
      const visible = directoryObjects(cache).workspaces;
      const removedWorkspace = visible !== workspaces && workspaces.some(prior => !visible.some(w => w.id === prior.id));
      workspaces = visible;
      if (initial || removedWorkspace) {
        const live = beginScopeRead(cache, pageKey + ".repair", binding.instance, current);
        void repairDirectory(client, cache, this.archived, live).catch(error => {
          if (live() && accessDenied(error)) { this.deny(row); this.emit(); }
        });
      }
      publish(status.cached ? status.state : observedState(cache));
    }));
  }
}
