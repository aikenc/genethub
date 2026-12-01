import type { Target } from "../protocol/target";
import type { Client, ClientOptions } from "../protocol/client";
import { MachineConnections, accessDenied, followAbort, sameMachine, withDeadline, type MachineSource } from "../protocol/machine-connections";
import { catalogDiagnostic, catalogSources, directoryCursor, directoryObjects, directoryPage, directoryState, directorySummary, machineReady, notifyCatalogSource, persistDirectory, readSessionPage, observeSessionSummary, repairDirectory, restoreDirectory, type CatalogSource, type DirectoryStatus, type MachineSummary, type SummaryState } from "../protocol/scopes";
import { batchScopePublication, beginScopeRead, clearSourceScopeCache, forgetScope, onScopeCachesCleared, retireScopeReads, scopeCacheKey, sourceScopeCache, type ScopeCache } from "../protocol/scope-cache";
import { retainScopeObservation } from "../protocol/sync";
export { catalogSession, catalogSourceSnapshot, catalogWorkspaceSessions, confirmSessionObservation, machineReady,
  notifyCatalogSource, observeCatalogSource, pointCheckedAt, readCatalogSource, readWorkspaceHistory, selectCatalogSession,
  sessionObject, type MachineSummary, type SummaryState } from "../protocol/scopes";
export type SummarySource = MachineSource;
export type SummaryDirectory = { sources: MachineSummary[]; complete: boolean; checked: number };
const now = () => new Date().toISOString();
const { key: pageKey } = directoryPage;
const timeout = 45_000, retries = [60_000, 120_000, 300_000];
const failed = (state: SummaryState) => state === "timeout" || state === "unavailable";
function classify(error: unknown): SummaryState {
  const e = error as { status?: number; code?: string; detail?: { code?: string }; name?: string } | undefined;
  if (accessDenied(error)) return "denied";
  if (e?.status === 429) return "rateLimited";
  if (e?.status === 409 || (e?.code ?? e?.detail?.code) === "machineOffline") return "offline";
  if (e?.status === 408 || e?.status === 504 || (e?.code ?? e?.detail?.code) === "timeout" || e?.name === "ClientRequestTimeoutError") return "timeout";
  return "unavailable";
}
type Row = { status: DirectoryStatus; cache?: ScopeCache; watch?: Watch; attempted?: boolean; restored?: boolean; retryAt?: number; failures?: number };
type Watch = { client: Client; binding: CatalogSource; scope: Pick<ReturnType<Client["watchScope"]>, "confirmed" | "ready" | "refresh">; stop(): void };
type Options = Pick<ClientOptions, "socketFactory" | "onDiagnostic"> & { cacheScope?: () => Promise<string | null>; includeArchived?: boolean };
const cachedStatus = (status: DirectoryStatus) => ({ refreshing: false, cached: !!status.updatedAt });
export class MachineSummaryDirectory {
  private readonly pool: MachineConnections;
  private rows: Row[] = [];
  private owner = "";
  private state: "active" | "denied" | "closed" = "active";
  private rotation = 0;
  private preferred = new Set<string>();
  private request?: AbortController;
  private observers = new Set<(value: SummaryDirectory) => void>();
  private published?: SummaryDirectory;
  private readonly cleanup: () => void;
  constructor(source: SummarySource | MachineConnections, private readonly options: Options = {}) {
    this.pool = source instanceof MachineConnections ? source : new MachineConnections(source, options);
    const stop = this.pool.onInvalidated(target => this.deny(this.find(target), true));
    const clear = onScopeCachesCleared(() => { this.revoke(); });
    this.cleanup = () => { stop(); clear(); if (source !== this.pool) this.pool.close(); };
  }
  private find(target: Target) { return this.rows.find(row => sameMachine(row.status.target, target)); }
  private current(row: Row) { return this.state === "active" && row.status.state !== "denied" && this.rows.includes(row); }
  private cacheKey({ status }: Row) { return scopeCacheKey(this.owner, status.target); }
  private get archived() { return this.options.includeArchived ?? false; }
  prefer(ids: Iterable<string>) { this.preferred = new Set(ids); }
  nextRetry() {
    return this.rows.reduce<number | undefined>((next, { status, retryAt }) =>
      retryAt && failed(status.state) && !status.refreshing && status.target.online !== false ? Math.min(next ?? Infinity, retryAt) : next, undefined);
  }
  snapshot = (): SummaryDirectory => this.published ??= this.project();
  get value() { return this.snapshot(); }
  subscribe = (observer: (value: SummaryDirectory) => void) => {
    this.observers.add(observer);
    observer(this.snapshot());
    return () => { this.observers.delete(observer); };
  };
  private project(): SummaryDirectory {
    const sources = this.rows.map(({ status, cache, watch }) => directorySummary(status, cache,
      !!watch?.scope.confirmed() && catalogSources.get(watch.client) === watch.binding));
    return { sources, complete: this.state !== "denied" && sources.every(row => row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete)),
      checked: sources.filter(row => !row.refreshing && !["deferred", "waiting", "loading", "notChecked"].includes(row.state)).length };
  }
  private emit() {
    const value = this.published = this.project();
    for (const [i, { watch }] of this.rows.entries()) {
      if (this.published !== value) return this.snapshot();
      if (watch && catalogSources.get(watch.client) === watch.binding) notifyCatalogSource(watch.client, value.sources[i]!);
    }
    for (const observer of this.observers) {
      if (this.published !== value) break;
      try { observer(value); } catch { /* Other listeners still receive the directory. */ }
    }
    return this.snapshot();
  }
  private detach(row: Row) {
    const { watch } = row;
    delete row.watch;
    if (!watch) return;
    const owned = catalogSources.get(watch.client) === watch.binding;
    if (owned) catalogSources.delete(watch.client);
    watch.stop();
    return owned ? watch.client : undefined;
  }
  private deny(row: Row | undefined, publish = false) {
    if (!row || publish && row.status.state === "denied") return;
    const client = this.detach(row);
    if (row.cache) retireScopeReads(row.cache, pageKey);
    row.cache = undefined;
    Object.assign(row.status, { state: "denied", stateSource: "request", observedAt: now(), updatedAt: null, refreshing: false, cached: false, version: undefined });
    void forgetScope(this.cacheKey(row));
    if (client) batchScopePublication(sourceScopeCache(client), () => {
      clearSourceScopeCache(client);
      notifyCatalogSource(client, directorySummary(row.status));
    });
    if (publish) this.emit();
  }
  private revoke() { this.rows.forEach(row => this.deny(row)); this.pool.invalidateAll(); return this.emit(); }
  suspend() {
    this.request?.abort();
    for (const row of this.rows) {
      this.detach(row);
      Object.assign(row.status, cachedStatus(row.status));
      if (machineReady(row.status)) row.status.state = "deferred";
    }
    this.emit();
  }
  close() {
    this.state = "closed";
    this.request?.abort();
    this.observers.clear();
    this.reset();
    this.published = undefined;
    this.cleanup();
  }
  private reset() { this.rows.forEach(row => this.detach(row)); this.rows = []; }

  async refresh({ signal, sourceIds, force = false }: { signal?: AbortSignal; sourceIds?: ReadonlySet<string>; force?: boolean } = {}) {
    if (this.state === "closed") throw new Error("summary directory is closed");
    this.request?.abort();
    const request = this.request = new AbortController(), unlink = followAbort(signal, request), current = request.signal;
    const publish = () => { if (!current.aborted) this.emit(); };
    try {
      const targets = await withDeadline(signal => this.pool.targets(signal), timeout, "machine directory timed out", current);
      const owner = await this.options.cacheScope?.().catch(() => this.owner) ?? "";
      current.throwIfAborted();
      if (owner !== this.owner) this.reset();
      Object.assign(this, { state: "active", owner });
      const eligible = targets.filter(t => !sourceIds || sourceIds.has(t.id));
      const start = this.rotation % Math.max(1, eligible.length);
      const scheduled = new Set([...eligible.slice(start), ...eligible.slice(0, start)].slice(0, 32));
      this.rotation = start + scheduled.size;
      for (const row of this.rows) if (!targets.some(target => sameMachine(target, row.status.target))) this.deny(row);
      const updates = targets.map(target => {
        const row: Row = this.find(target) ?? { status: { target, state: "waiting", stateSource: "directory", observedAt: now(), updatedAt: null } };
        const status = row.status, prior = { ...status, target };
        if (status.target.id !== target.id) {
          this.detach(row);
          Object.assign(row, { attempted: false, restored: true, retryAt: undefined });
        }
        const backoff = !force && !this.preferred.has(target.id) && (row.retryAt ?? 0) > Date.now();
        const state = sourceIds && !sourceIds.has(target.id) ? "deferred" : !scheduled.has(target) ? "notChecked" : target.online === false ? "offline" : "waiting";
        Object.assign(status, { target, refreshing: state === "waiting" && !backoff });
        if (!backoff && (!status.refreshing || !machineReady(status))) Object.assign(status, { state, stateSource: "directory", observedAt: now() });
        return { row, prior };
      });
      this.rows = updates.map(({ row }) => row);
      await Promise.all(this.rows.filter(row => owner && !row.restored).map(async row => {
        const active = () => !current.aborted && this.current(row);
        const data = await restoreDirectory(this.cacheKey(row), row.cache ??= { objects: new Map() }, active);
        if (!active()) return;
        row.restored = true;
        if (data) Object.assign(row.status, { cached: true, updatedAt: data.updatedAt });
      }));
      const rank = ({ status: { target } }: Row) => Number(this.preferred.has(target.id)) * 2 + Number(this.pool.hasReady(target));
      const queue = updates.filter(({ row }) => row.status.refreshing).sort((a, b) => rank(b.row) - rank(a.row)).values();
      publish();
      const worker = async () => {
        for (const { row, prior } of queue) {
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
            if ((error as { code?: string })?.code === "capacity") Object.assign(status, prior);
            else this.unavailable(row, error);
          }
          if (!current.aborted) { status.refreshing = false; this.emit(); }
        }
      };
      await Promise.all([worker(), worker()]);
      current.throwIfAborted();
      return this.emit();
    } catch (error) {
      if (current.aborted || !accessDenied(error)) throw error;
      this.state = "denied";
      return this.revoke();
    } finally { unlink(); if (this.request === request) this.request = undefined; }
  }

  private unavailable(row: Row, error?: unknown) {
    const state = classify(error), { status } = row;
    if (state === "denied") { this.deny(row); return; }
    status.cached = !!status.updatedAt;
    if (error) Object.assign(status, { state, stateSource: "request", observedAt: now() });
    if (!error || !failed(state)) return;
    const step = row.failures ?? 0;
    row.retryAt = Date.now() + retries[step]!;
    row.failures = Math.min(step + 1, retries.length - 1);
  }
  private async follow(row: Row, client: Client, force = false) {
    if (!this.current(row)) throw new DOMException("Cancelled", "AbortError");
    const { status } = row;
    status.target.deviceHandle ??= client.identity?.machineId;
    status.target.fingerprint ??= client.identity?.fingerprint;
    const { scope } = row.watch?.client === client ? row.watch : this.bind(row, client);
    if (client.connectionState !== "ready") throw new Error("目录连接尚未恢复，上次状态仍保留。");
    await (force || status.cached ? scope.refresh() : scope.ready());
    if (status.cached) throw new Error("目录尚未恢复，上次状态仍保留。");
  }
  async loadMore(target: Target, signal?: AbortSignal) {
    const row = this.find(target);
    if (!row?.cache || !directoryCursor(row.cache) || !this.current(row)) return;
    const wanted = () => !signal?.aborted && this.current(row);
    await this.pool.use(target, async client => {
      if (wanted()) await this.follow(row, client).catch(error => { if (accessDenied(error)) throw error; });
      const next = row.cache && directoryCursor(row.cache);
      if (next && wanted()) await readSessionPage(client, { workspaceId: null, cursor: next, limit: 100 }, this.archived, wanted,
        { key: pageKey, prefix: pageKey, expectedCursor: next });
    }, signal, true);
  }
  private bind(row: Row, client: Client) {
    this.detach(row);
    const { status } = row, cache = sourceScopeCache(client);
    row.cache = row.cache ? sourceScopeCache(client, row.cache) : cache;
    const current = () => this.current(row) && catalogSources.get(client) === binding;
    const publish = (state = status.state) => {
      status.state = state;
      this.emit();
      if (current() && scope.confirmed() && !directoryObjects(cache).catalogErrors?.length) persistDirectory(this.cacheKey(row), cache, status.updatedAt);
    };
    const pages = { active: current, accepted: (continued: boolean) => publish(continued ? directoryState(cache) : status.state) };
    const binding: CatalogSource = {
      current: directorySummary(status, cache), includeArchived: this.archived, instance: client.identity?.daemonInstanceId,
      pages, confirm: observeSessionSummary(client, pages, () => this.emit()),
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
        Object.assign(status, cachedStatus(status));
        if (this.current(row) && reason !== "disposed") this.emit();
      },
    });
    let stop: (() => void) | undefined;
    const watch = row.watch = { client, binding, scope, stop: () => { stop?.(); release?.(); } };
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
      const objects = directoryObjects(cache);
      if (initial || workspaces !== objects.workspaces && workspaces.some(prior => !objects.workspaces.some(w => w.id === prior.id))) {
        const live = beginScopeRead(cache, pageKey + ".repair", binding.instance, current);
        void repairDirectory(client, cache, this.archived, live).catch(error => {
          if (live() && accessDenied(error)) this.deny(row, true);
        });
      }
      workspaces = objects.workspaces;
      publish(status.cached ? status.state : directoryState(cache));
    }));
    return watch;
  }
}
