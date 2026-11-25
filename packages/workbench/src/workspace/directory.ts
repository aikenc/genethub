import type { CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SessionPageRequest, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Target } from "../protocol/target";
import type { Client, ClientOptions } from "../protocol/client";
import { accessDenied, withDeadline, type MachineConnections, type MachineSource } from "../protocol/machine-connections";
import { MachineScopeSet, sourceError as classify, sourceReady as machineReady, type ScopeSource, type SourceStatus, type SourceState } from "../protocol/machine-scopes";
import { readPages, readSessionPages } from "../protocol/scopes";
import { forgetScope, identifyScopeCache, reconcileScopeObject, onScopeCachesCleared, persistScope, restoreScope, scopeCacheEpoch, scopeCacheKey, type ScopeCache, type ScopeObjects } from "../protocol/scope-cache";

export type SummarySource = MachineSource;
export type SummaryState = SourceState;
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
export { machineReady };
export interface SummaryDirectory {
  sources: MachineSummary[];
  complete: boolean;
  checked: number;
}
// References/listeners only: the directory remains the sole row owner. The
// body store reads this view instead of running another summary synchronizer.
interface CatalogSource {
  current: MachineSummary;
  confirm(summary: SessionSummary, revision: number, version: string): boolean;
  history(workspaceId: string, complete: boolean, signal: AbortSignal): Promise<void>;
}
const clientSources = new WeakMap<Client, CatalogSource>();
export const bindCatalogSource = (client: Client, source: CatalogSource) => clientSources.set(client, source);
const sourceReaders = new WeakMap<Client, Set<(row: MachineSummary) => void>>();
export const catalogSourceSnapshot = (client: Client | null) => client && clientSources.get(client)?.current;
export function confirmSessionObservation(client: Client, summary: SessionSummary, observation: unknown) {
  if (Array.isArray(observation) && Number.isSafeInteger(observation[0]) && observation[0] >= 0
      && typeof observation[1] === "string" && /^[0-9a-f]{64}:[01]$/.test(observation[1])) {
    return clientSources.get(client)?.confirm(summary, observation[0], observation[1]);
  }
}
export function notifyCatalogSource(client: Client, row: MachineSummary, failed?: () => void) {
  const source = clientSources.get(client);
  if (source) source.current = row;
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
  let stop = () => {};
  return withDeadline(() => new Promise<MachineSummary>((resolve, reject) => {
    stop = observeCatalogSource(client, row => {
      if (row.catalogRevision !== undefined && machineReady(row) && !row.refreshing) resolve(row);
      else if (["denied", "offline", "timeout", "unavailable"].includes(row.state)) reject(new Error("目录读取未完成，请重试。"));
    });
  }), 45_000, "目录尚未就绪，请重试。").finally(() => stop());
}
/** Load history into the directory already used by the source's Workbench. */
export async function readWorkspaceHistory(client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
  await readCatalogSource(client);
  signal.throwIfAborted();
  const source = clientSources.get(client);
  if (!source) throw new Error("目录连接尚未恢复。");
  await source.history(workspaceId, complete, signal);
}

type DirectoryViewFields = Pick<MachineSummary, "sessions" | "workspaces" | "activeSessionKeys" | "catalogErrors">;

interface SourceRow extends Omit<MachineSummary, keyof DirectoryViewFields | "pointChecks">, ScopeSource {
  cache?: ScopeCache;
  generation?: symbol;
  dirty?: boolean;
}

function summaryOf({ cache, generation: _generation, watch: _watch, retry: _retry, attempted: _attempted, hydrated: _hydrated, dirty: _dirty, ...row }: SourceRow): MachineSummary {
  return { ...row, ...directoryObjects(cache), pointChecks: cache?.observed };
}
export const sessionObject = (workspace: string, session: string) => JSON.stringify(["session", workspace, session]);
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
export class MachineSummaryDirectory extends MachineScopeSet<SourceRow, SummaryDirectory> {
  private cacheEpoch = scopeCacheEpoch();
  private readonly stopCacheClear: () => void;
  private persistTimer?: ReturnType<typeof setTimeout>;

  constructor(source: SummarySource | MachineConnections, private readonly catalog: CatalogOptions = {}) {
    super(source, catalog);
    this.stopCacheClear = onScopeCachesCleared(() => this.revoke());
  }

  close(): void {
    this.stopCacheClear();
    clearTimeout(this.persistTimer);
    super.close();
  }
  protected create(source: ScopeSource): SourceRow {
    return { ...source, updatedAt: null };
  }
  protected async restore(row: SourceRow, signal: AbortSignal): Promise<void> {
    row.hydrated = true;
    const cached = await restoreScope(scopeCacheKey(this.owner, row.target), validRows);
    if (cached && row.catalogRevision === undefined && !signal.aborted && this.canPublish(row)) {
      cacheOf(row).objects = new Map(cached.objects);
      Object.assign(row, { cached: true, activityComplete: false, updatedAt: cached.updatedAt });
    }
  }
  protected unbound(client: Client): void { clientSources.delete(client); }
  protected freeze(row: SourceRow, refreshing = false): void {
    row.generation = Symbol();
    row.refreshing = refreshing;
    row.cached = Boolean(row.updatedAt);
    this.unconfirm(row);
  }
  protected unconfirm(row: SourceRow): void { row.activityComplete = false; }
  protected view(): SummaryDirectory {
    return {
      sources: this.rows.map(summaryOf),
      complete: !this.directoryDenied && this.rows.every(row =>
        row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete === true)),
      checked: this.rows.filter(row => !row.refreshing && !["deferred", "waiting", "loading", "notChecked"].includes(row.state)).length,
    };
  }
  protected published(value: SummaryDirectory): void {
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
  }
  protected deny(row: SourceRow): void {
    const client = this.stop(row);
    row.cache = undefined;
    row.dirty = false;
    void forgetScope(scopeCacheKey(this.owner, row.target));
    Object.assign(row, {state:"denied",refreshing:false,stateSource:"request",observedAt:new Date().toISOString(),activityComplete:false,updatedAt:null,nextCursor:null,version:undefined,catalogRevision:undefined,cached:false});
    if (client) notifyCatalogSource(client, summaryOf(row), () => this.diagnostic("summary.reader", "failed"));
  }

  async workspacePage(target: Target, workspaceId: string, cursor: string | null = null) {
    const page = await this.useSource(target, client => this.currentPage(target, client, workspaceId, cursor, 10));
    this.emit();
    return page;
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
  protected observe(row: SourceRow, client: Client) {
    const target = row.target, cache = cacheOf(row);
    bindCatalogSource(client, {
      current: summaryOf(row),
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
      history: (id, complete, signal) => this.history(row, client, id, complete, signal),
    });
    const updateIdentity = () => {
      if (identifyScopeCache(cache, client.identity?.daemonInstanceId)) row.nextCursor = null;
      row.version = client.identity?.daemonVersion;
    };
    updateIdentity();
    let removedWorkspaces = false;
    let revision = 0, previousPage: unknown;
    const scope = client.watchScope("directory", {
      query: this.catalog.includeArchived ?? false,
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
      if (initial || removedWorkspaces) this.repairVisible(target, client);
      this.emit();
    });
    return { stop, ready: scope.ready(), refresh: scope.refresh };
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
      const cache = cacheOf(row);
      const generation = row.generation, version = cache.version;
      const archived = this.catalog.includeArchived ?? false;
      const views = requests.map(request => {
        const key = JSON.stringify([request.workspaceId, request.cursor, request.limit, archived]);
        const cached = cache.confirmedReads?.[key];
        const known = cached?.keys.every(key => cache.objects.has(key) &&
          (cache.observed?.get(key)?.revision ?? 0) <= cached.revision) ? cached : undefined;
        return { key, known, query: known ? { ...request, ifNoneMatch: known.version } : request };
      });
      const pages = await readSessionPages(client, views.map(view => view.query), archived);
      if (!this.canPublish(row) || !wanted()) throw new DOMException("Cancelled", "AbortError");
      if (generation !== row.generation || version !== cache.version ||
          pages.some(page => !page.error && (page.catalogRevision ?? -1) < Number(version ?? 0))) continue;

      if (pages.some((page, index) => page.notModified && !views[index]?.known)) throw new Error("会话页缺少已确认的缓存。");
      const objects = new Map(cache.objects);
      const confirmedReads = { ...cache.confirmedReads };
      for (const [index, page] of pages.entries()) {
        if (page.error) continue;
        const revision = page.catalogRevision ?? 0;
        const keys = page.rows.map(item => {
          const key = sessionObject(item.summary.workspaceId, item.summary.id);
          objects.set(key, reconcileScopeObject(cache, key, revision, item, "page"));
          return key;
        });
        const { key, known } = views[index]!;
        if (page.etag) confirmedReads[key] = {
          version: page.etag, revision, keys: page.notModified ? known!.keys : keys,
        };
      }
      cache.objects = objects;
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
          const pages = await this.currentPages(target, client, group.map(({ id }) => ({
            workspaceId: id, cursor: null, limit: previewed.has(id) ? 10 : 5,
          })), live);
          if (live()) this.emit();
          if (pages.some(page => page.error)) this.diagnostic("summary.repair", "partial", target.deviceHandle ?? target.id);
        } catch (error) {
          if (accessDenied(error) || (error as Error)?.name === "AbortError") throw error;
          fail(error);
        }
      }
    })().catch(fail);
  }


}
