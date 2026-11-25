import type { CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SessionPageRequest, SessionPageResult, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Target } from "../protocol/target";
import type { Client, ClientOptions } from "../protocol/client";
import { accessDenied, type MachineConnections, type MachineSource } from "../protocol/machine-connections";
import { MachineScopeSet, sourceError as classify, sourceReady as machineReady, type ScopeSource, type SourceStatus, type SourceState } from "../protocol/machine-scopes";
import { readPages, readSessionPages } from "../protocol/scopes";
import { forgetScope, onScopeCachesCleared, persistScope, restoreScope, scopeCacheEpoch, scopeCacheKey, type ScopeCache, type ScopeObjects } from "../protocol/scope-cache";

export type SummarySource = MachineSource;
export type SummaryState = SourceState;
export interface MachineSummary extends SourceStatus {
  catalogRevision?: number;
  catalogGeneration?: number;
  daemonInstanceId?: string;
  catalogErrors?: CatalogScopeError[];
  version?: string;
  nextCursor?: string | null;
  projectPages?: Record<string, { nextCursor: string | null; error?: string | null }>;
  updatedAt: string | null;
  sessions: SessionSummary[];
  /** A complete current-work set; history paging is independent. */
  activeSessionKeys?: ReadonlySet<string>;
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
  history(workspaceId: string, complete: boolean, signal: AbortSignal): Promise<void>;
}
const clientSources = new WeakMap<Client, CatalogSource>();
export const bindCatalogSource = (client: Client, source: CatalogSource) => clientSources.set(client, source);
const sourceReaders = new WeakMap<Client, Set<(row: MachineSummary) => void>>();
export const catalogSourceSnapshot = (client: Client | null) => client && clientSources.get(client)?.current;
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

interface SourceRow extends MachineSummary, ScopeSource {
  cache?: ScopeCache;
  dirty?: boolean;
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
    return { ...source, updatedAt: null, sessions: [], workspaces: [] };
  }
  protected async restore(row: SourceRow, signal: AbortSignal): Promise<void> {
    row.hydrated = true;
    const cached = await restoreScope(scopeCacheKey(this.owner, row.target), validRows);
    if (cached && row.catalogRevision === undefined && !signal.aborted && this.canPublish(row)) {
      useObjects(row, new Map(cached.objects));
      Object.assign(row, { cached: true, activityComplete: false, updatedAt: cached.updatedAt });
    }
  }
  protected unbound(client: Client): void { clientSources.delete(client); }
  protected freeze(row: SourceRow, refreshing = false): void {
    row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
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
  protected observe(row: SourceRow, client: Client) {
    const target = row.target;
    bindCatalogSource(client, {
      current: summaryOf(row),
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
      const generation = row.catalogGeneration, revision = row.catalogRevision;
      const cache = cacheOf(row);
      const views = requests.map(({ workspaceId, cursor, limit }) => {
        const key = JSON.stringify([workspaceId, cursor, limit, this.catalog.includeArchived ?? false]);
        const cached = cache.confirmedReads?.[key];
        const known = cached?.keys.every(key => cache.objects.has(key)) ? cached : undefined;
        return { key, known };
      });
      const pages = await readSessionPages(client, requests.map((request, index) => {
        const view = views[index]?.known;
        return view ? { ...request, ifNoneMatch: view.version } : request;
      }), this.catalog.includeArchived ?? false);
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
