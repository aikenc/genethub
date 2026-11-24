import type { CatalogScopeError, CatalogSessionRow, CatalogWorkspaceRow, SessionPageRequest, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Endpoint, Target } from "./target";
import { type Client, type ClientOptions } from "./client";
import { MachineConnections, abortable, accessDenied, type MachineRetireReason } from "./machine-connections";
import { readSessionPages } from "./session-pages";
import { directoryCacheEpoch, onDirectoryCachesCleared, readDirectoryCache, writeDirectoryCache, removeDirectoryCache } from "./summary-directory-cache";

export interface SummarySource { targets():Promise<Target[]>; openTarget(id:string,options?:{remember?:boolean}):Promise<Endpoint>; }
export type SummaryState = "deferred" | "waiting" | "loading" | "ready" | "offline" | "denied" | "timeout" | "unavailable" | "notChecked" | "partial" | "rateLimited";
export interface MachineSummary {
  sessionEtags?: Record<string,string>;
  workspaceEtags?: Record<string,string>;
  catalogRevision?: number;
  catalogGeneration?: number;
  daemonInstanceId?: string;
  cached?: boolean;
  catalogErrors?: CatalogScopeError[];
  pageViews?: Record<string,{etag:string;ids:string[]}>;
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
  sessionTotal: number;
  workspaceTotal: number;
  sessions: SessionSummary[];
  /** A complete current-work set; history paging is independent. */
  activeSessions?: SessionSummary[];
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
const clientSources = new WeakMap<Client, {
  read(): MachineSummary | undefined;
  removed(ids: readonly string[]): void;
  session(summary: SessionSummary): void;
  history(workspaceId: string, complete: boolean, signal: AbortSignal): Promise<void>;
}>();
/** Apply acknowledged mutations to the same directory owner, without a refresh. */
export function acceptWorkspaceRemoval(client: Client, ids: readonly string[]): void {clientSources.get(client)?.removed(ids);}
export function acceptSessionSummary(client: Client, summary: SessionSummary): void {clientSources.get(client)?.session(summary);}
const sourceReaders = new WeakMap<Client, Set<(row: MachineSummary) => void>>();
export function observeCatalogSource(client: Client, reader: (row: MachineSummary) => void): () => void {
  let readers = sourceReaders.get(client);
  if (!readers) {readers=new Set(); sourceReaders.set(client,readers);}
  readers.add(reader);
  const row = clientSources.get(client)?.read(); if (row) reader(row);
  return () => readers!.delete(reader);
}
export function readCatalogSource(client: Client): Promise<MachineSummary> {
  const current = clientSources.get(client)?.read();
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

type SummaryObjects = ReadonlyMap<string, unknown>;

const revisions = new WeakMap<MachineSummary, SummaryObjects>();
const sessionObject = (workspace: string, session: string) => JSON.stringify(["session", workspace, session]);
const workspaceObject = (workspace: string) => JSON.stringify(["workspace", workspace]);
const errorsObject = JSON.stringify(["errors"]);

function currentObjects(row: MachineSummary): SummaryObjects {
  return revisions.get(row) ?? materializeObjects(row);
}

function materializeObjects(row: MachineSummary): SummaryObjects {
  const active = new Set(row.activeSessions?.map(session => session.id));
  const objects = new Map<string, unknown>();
  for (const summary of row.sessions) {
    objects.set(sessionObject(summary.workspaceId, summary.id), {
      summary, etag: row.sessionEtags?.[summary.id] ?? "", active: active.has(summary.id),
    } satisfies CatalogSessionRow);
  }
  for (const workspace of row.workspaces) {
    objects.set(workspaceObject(workspace.id), {
      workspace, etag: row.workspaceEtags?.[workspace.id] ?? "",
    } satisfies CatalogWorkspaceRow);
  }
  objects.set(errorsObject, row.catalogErrors ?? []);
  return objects;
}

function cachedVersions(objects: SummaryObjects): Record<string, string> {
  const versions: Record<string, string> = {};
  let sessions = 0;
  for (const [key, value] of objects) {
    const row = value as CatalogSessionRow | CatalogWorkspaceRow;
    if (!/^[0-9a-f]{64}$/.test(row.etag)) continue;
    if ("summary" in row) {
      if (++sessions <= 12_000) versions[key] = row.etag + ":" + Number(row.active);
    } else versions[key] = row.etag;
  }
  return versions;
}

function useObjects(row: MachineSummary, objects: SummaryObjects): void {
  const sessions: SessionSummary[] = [], active: SessionSummary[] = [], workspaces: WorkspaceInfo[] = [];
  const sessionEtags: Record<string, string> = {}, workspaceEtags: Record<string, string> = {};
  for (const value of objects.values()) {
    if (!value || typeof value !== "object") continue;
    if ("summary" in value) {
      const item = value as CatalogSessionRow;
      sessions.push(item.summary);
      if (item.active) active.push(item.summary);
      if (item.etag) sessionEtags[item.summary.id] = item.etag;
    } else if ("workspace" in value) {
      const item = value as CatalogWorkspaceRow;
      workspaces.push(item.workspace);
      if (item.etag) workspaceEtags[item.workspace.id] = item.etag;
    }
  }
  Object.assign(row, { sessions, activeSessions: active, workspaces, sessionEtags, workspaceEtags,
    sessionTotal: sessions.length, workspaceTotal: workspaces.length,
    catalogErrors: objects.get(errorsObject) ?? [],
  });
  revisions.set(row, objects);
}

function sameMachine(a: Target, b: Target): boolean {
  if (a.fingerprint && b.fingerprint && a.fingerprint !== b.fingerprint) return false;
  if (a.deviceHandle && b.deviceHandle) return a.deviceHandle === b.deviceHandle;
  if (a.fingerprint && b.fingerprint) return a.fingerprint === b.fingerprint;
  return a.id === b.id;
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
  private generation = 0;
  private disposed = false;
  private directoryDenied = false;
  private rows: MachineSummary[] = [];
  private includeArchived = false;
  private rotation = 0;
  private preferredIds = new Set<string>();
  private attempted = new Set<string>();
  private retries = new Map<string, {at: number; step: number}>();
  /** Sources the user is looking at: read first, retried immediately and displaced last. */
  prefer(ids: Iterable<string>): void { this.preferredIds = new Set(ids); }
  setIncludeArchived(value: boolean): void {
    if (value !== this.includeArchived) {
      this.stopWatching();
      this.rows = [];
    }
    this.includeArchived = value;
  }
  private observer: ((value: SummaryDirectory) => void) | null = null;
  private observers = new Set<(value: SummaryDirectory) => void>();
  /** head: the newest catalog snapshot is confirmed with its first history page. */
  private watches = new Map<string, {client: Client; stop():void; ready:Promise<void>; head?:Promise<void>; pass?:number; refresh(): Promise<void>}>();
  private backingOff(id: string): boolean { return (this.retries.get(id)?.at ?? 0) > Date.now(); }
  private cacheScope = "";
  private cacheEpoch = directoryCacheEpoch();
  private hydrated = new Set<string>();
  private stopCacheClear: () => void;
  private dirtyCache = new Set<string>();
  private persistTimer: ReturnType<typeof setTimeout> | undefined;
  nextRetry(): number | undefined {
    let next = Infinity;
    for (const row of this.rows) {
      if (row.refreshing || row.target.online === false || !["timeout", "unavailable"].includes(row.state)) continue;
      next = Math.min(next, this.retries.get(row.target.id)?.at ?? Infinity);
    }
    return Number.isFinite(next) ? next : undefined;
  }
  get value(): SummaryDirectory {return this.snapshot();}
  subscribe(observer: (value: SummaryDirectory) => void): () => void {
    this.observers.add(observer); observer(this.snapshot()); return () => this.observers.delete(observer);
  }
  constructor(source: SummarySource | MachineConnections, private options: Pick<ClientOptions, "socketFactory" | "onDiagnostic"> & { connections?: MachineConnections; cacheScope?: () => Promise<string | null> } = {}) {
    const shared = source instanceof MachineConnections ? source : options.connections;
    this.ownsConnections = !shared;
    this.connections = shared ?? new MachineConnections(source as SummarySource, options);
    this.stopCacheClear=onDirectoryCachesCleared(() => {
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

  async refresh(onUpdate?: (value: SummaryDirectory) => void, signal?: AbortSignal, sourceIds?: ReadonlySet<string>, force = false): Promise<SummaryDirectory> {
    if (this.disposed) throw new Error("summary directory is closed");
    this.controller?.abort();
    const controller = new AbortController(), generation = ++this.generation;
    this.controller = controller;
    if (onUpdate) this.observer = onUpdate;
    const abort = () => controller.abort();
    signal?.addEventListener("abort", abort, { once: true });
    if (signal?.aborted) abort();
    try {
      const listed = await withReadDeadline(() => this.connections.targets(), controller.signal, "machine directory");
      controller.signal.throwIfAborted();
      this.directoryDenied = false;
      let scope=this.cacheScope;
      try {scope=await this.options.cacheScope?.() ?? "";} catch {/* A transient discovery error is not an identity change. */}
      if (this.cacheScope && scope !== this.cacheScope) {
        this.dropWatches();
        this.rows=[]; this.hydrated.clear();
      }
      this.cacheScope = scope;
      const unique = new Map<string, Target>();
      for (const target of listed) {
        const key = target.deviceHandle ?? target.id, previous = unique.get(key);
        if (!previous || previous.online === false && target.online !== false) unique.set(key,target);
      }
      const targets = [...unique.values()];
      for (const id of this.retries.keys()) {
        if (!targets.some(target => target.id === id)) this.retries.delete(id);
      }
      // An omitted selection preserves the public bulk-directory API. The UI
      // supplies its expanded sources, including an empty set on first open.
      const eligible = targets.filter(target => !sourceIds || sourceIds.has(target.id));
      const start = this.rotation % Math.max(eligible.length, 1);
      const scheduled = [...eligible.slice(start), ...eligible.slice(0, start)].slice(0, MAX_SOURCES);
      this.rotation = (start + scheduled.length) % Math.max(eligible.length, 1);
      const activeKeys = new Set(scheduled.map(target => target.id));
      for (const row of this.rows) if (!targets.some(target => sameMachine(target,row.target))) this.deny(row);
      const held = new Set<string>();
      const prior = new Map<string, Pick<MachineSummary, "state" | "stateSource" | "observedAt">>();
      const rows = targets.map((target): MachineSummary => {
        // Retain the most recent outcome, including a failed read. A retry must
        // not resurrect an older healthy state before the source answers.
        const previous = this.rows.find(row => sameMachine(row.target,target));
        if (previous && previous.target.id !== target.id) {
          const old=this.watches.get(previous.target.id);old?.stop();
          this.watches.delete(previous.target.id); if (old) clientSources.delete(old.client);
          this.hydrated.add(target.id);
        }
        const checking = activeKeys.has(target.id) && target.online !== false;
        if (previous) prior.set(target.id, {state: previous.state, stateSource: previous.stateSource, observedAt: previous.observedAt});
        if (checking && previous && previous.target.id === target.id && !force && !this.preferredIds.has(target.id) && this.backingOff(target.id)) {
          held.add(target.id);
          return Object.assign(previous, {target, refreshing: false});
        }
        const row: MachineSummary = previous ?? {
          target, updatedAt: null, sessionTotal: 0, workspaceTotal: 0, sessions: [], workspaces: [],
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
      this.rows = rows;
      if (scope) await Promise.all(rows.filter(row => !this.hydrated.has(row.target.id)).map(async row => {
        this.hydrated.add(row.target.id);
        const cached = await readDirectoryCache(scope,row.target);
        if (cached && row.catalogRevision === undefined && !this.disposed && generation === this.generation && !controller.signal.aborted && row.state !== "denied") {
          Object.assign(row,cached,{cached:true,activityComplete:false,sessionTotal:cached.sessions.length,workspaceTotal:cached.workspaces.length});
        }
      }));
      const emit = () => { if (!controller.signal.aborted && this.generation === generation) this.emit(); };
      const rank = (row: MachineSummary) => (this.preferredIds.has(row.target.id) ? 2 : 0) + (this.connections.hasReady(row.target) ? 1 : 0);
      const pendingRows = rows.filter(row => activeKeys.has(row.target.id) && !held.has(row.target.id)).sort((a,b) => rank(b) - rank(a));
      let index = 0;
      emit();
      await Promise.all(Array.from({ length: CONCURRENCY }, async () => {
        while (!controller.signal.aborted && this.generation === generation) {
          const current = index++;
          if (current >= pendingRows.length) return;
          const row = pendingRows[current]!;
          if (row.state === "offline") continue;
          if (row.state === "waiting") row.state = "loading";
          emit();
          const id = row.target.id;
          // Every source gets one read; afterwards only the user's sources may
          // close another source's live subscription to make room.
          const displace = force || this.preferredIds.has(id) || !this.attempted.has(id);
          this.attempted.add(id);
          try {
            await this.read(row.target, controller.signal, force, displace);
            if (controller.signal.aborted || this.generation !== generation) return;
            if (!this.canPublish(row)) { emit(); continue; }
            this.retries.delete(id);
            row.refreshing = false;
          } catch (error) {
            if (controller.signal.aborted || this.generation !== generation) return;
            if (!this.canPublish(row)) { emit(); continue; }
            if ((error as {code?: string})?.code === "capacity") {
              // Not a source failure: the last confirmed state remains.
              this.retries.delete(id);
              Object.assign(row, prior.get(id) ?? {state: "notChecked"}, {refreshing: false});
              emit(); continue;
            }
            row.refreshing = false; row.activityComplete = false; row.state = classify(error); row.stateSource = "request"; row.observedAt = new Date().toISOString();
            if (row.state === "timeout" || row.state === "unavailable") {
              const step = Math.min((this.retries.get(id)?.step ?? -1) + 1, RETRY_BACKOFF_MS.length - 1);
              this.retries.set(id, {step, at: Date.now() + RETRY_BACKOFF_MS[step]!});
            }
            // An authority rejection invalidates cached content immediately.
            if (row.state === "denied") { this.deny(row); }
          }
          emit();
        }
      }));
      if (controller.signal.aborted) throw new DOMException("Cancelled", "AbortError");
      const result = this.snapshot(); emit(); return result;
    } catch (error) {
      if (classify(error) === "denied" && !controller.signal.aborted && generation === this.generation) {
        this.directoryDenied = true;
        for (const row of this.rows) this.deny(row);
        this.connections.invalidateAll();
        this.diagnostic("summary.directory", "denied"); this.emit();
        return this.snapshot();
      }
      throw error;
    } finally { signal?.removeEventListener("abort", abort); if (this.controller === controller) this.controller = null; }
  }

  /** Drop demand without discarding the last confirmed view. */
  suspend(): void {
    if (this.disposed) return;
    this.stopWatching();
    for (const row of this.rows) {
      row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
      row.refreshing = false;
      row.cached = Boolean(row.updatedAt);
      row.activityComplete = false;
      if (machineReady(row)) row.state = "deferred";
    }
    this.emit();
  }

  close(): void {
    this.disposed = true; this.observer = null; this.observers.clear(); this.rows = [];
    this.stopWatching();
    clearTimeout(this.persistTimer);
    this.stopInvalidation(); this.stopCacheClear();
    if (this.ownsConnections) this.connections.close();
  }

  private stopWatching(): void {
    this.generation++;
    this.controller?.abort();
    this.controller = null;
    this.dropWatches();
  }

  private dropWatches(): void {
    for (const {client, stop} of this.watches.values()) { stop(); clientSources.delete(client); }
    this.watches.clear();
  }

  private canPublish(row: MachineSummary): boolean { return !this.disposed && !this.directoryDenied && row.state !== "denied"; }
  private snapshot(): SummaryDirectory {
    return { sources: this.rows.map(row => ({ ...row })), complete: !this.directoryDenied && this.rows.every(row => row.state === "ready" && !row.refreshing && !row.cached && (row.catalogRevision === undefined || row.activityComplete === true)), checked: this.rows.filter(row => !row.refreshing && !["deferred","waiting","loading","notChecked"].includes(row.state)).length };
  }
  private emit(): void {
    if (this.disposed) return;
    const value = this.snapshot();
    for (const observer of [this.observer, ...this.observers]) {
      try {observer?.(value);} catch {this.diagnostic("summary.observer", "failed");}
    }
    for (const [id, watch] of this.watches) {
      const row = this.rows.find(row => row.target.id === id);
      if (row) for (const reader of sourceReaders.get(watch.client) ?? []) {try {reader(row);} catch {this.diagnostic("summary.reader", "failed");}}
    }
    if (this.cacheScope && this.dirtyCache.size && !this.persistTimer) this.persistTimer = setTimeout(() => {
      this.persistTimer=undefined;
      const dirty=this.dirtyCache; this.dirtyCache=new Set();
      for (const row of this.rows) if (dirty.has(row.target.id) && this.canPublish(row) && row.activityComplete) void writeDirectoryCache(this.cacheScope,row.target,row,this.cacheEpoch);
    }, 300);
  }
  private diagnostic(operation: string, outcome: string, sourceId?: string): void {
    try { this.options.onDiagnostic?.({ at: new Date().toISOString(), kind: "operation", detail: { operation, phase: "failure", outcome, sourceId: sourceId ?? null } }); } catch { /* observation cannot own a source connection */ }
  }
  private deny(row: MachineSummary): void {
    const watch = this.watches.get(row.target.id); watch?.stop(); this.watches.delete(row.target.id);
    if (watch) clientSources.delete(watch.client);
    revisions.delete(row);
    void removeDirectoryCache(this.cacheScope,row.target);
    Object.assign(row, {state:"denied",refreshing:false,stateSource:"request",observedAt:new Date().toISOString(),sessions:[],activeSessions:[],activityComplete:false,workspaces:[],projectPages:undefined,sessionTotal:0,workspaceTotal:0,updatedAt:null,nextCursor:null,version:undefined,sessionEtags:undefined,workspaceEtags:undefined,catalogRevision:undefined,cached:false});
    if (watch) for (const reader of sourceReaders.get(watch.client) ?? []) {try {reader(row);} catch {this.diagnostic("summary.reader","failed");}}
  }
  acceptWorkspaceRemoval(target: Target, idsToRemove: readonly string[]): void {
    const row = this.rows.find(row => sameMachine(row.target,target));
    if (!row || !this.canPublish(row)) return;
    const removed = new Set(idsToRemove.filter(id => row.workspaces.some(w => w.id === id)));
    if (!removed.size) return;
    row.workspaces = row.workspaces.filter(w => !removed.has(w.id));
    row.sessions = row.sessions.filter(s => !removed.has(s.workspaceId));
    row.activeSessions = row.activeSessions?.filter(s => !removed.has(s.workspaceId));
    row.workspaceEtags = Object.fromEntries(Object.entries(row.workspaceEtags ?? {}).filter(([id]) => !removed.has(id)));
    const ids = new Set(row.sessions.map(s => s.id));
    row.sessionEtags = Object.fromEntries(Object.entries(row.sessionEtags ?? {}).filter(([id]) => ids.has(id)));
    row.projectPages = Object.fromEntries(Object.entries(row.projectPages ?? {}).filter(([id]) => !removed.has(id)));
    row.pageViews = undefined;
    row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
    row.sessionTotal = row.sessions.length; row.workspaceTotal = row.workspaces.length;
    revisions.set(row, materializeObjects(row));
    this.dirtyCache.add(row.target.id); this.emit();
  }
  /** Applies an action's own reply until the catalog sync repeats it. */
  acceptWorkspaces(target: Target, updated: readonly WorkspaceInfo[]): void {
    const row = this.rows.find(row => sameMachine(row.target,target));
    if (!row || !this.canPublish(row)) return;
    const next = new Map(updated.map(w => [w.id, w]));
    if (!row.workspaces.some(w => next.has(w.id))) return;
    row.workspaces = row.workspaces.map(w => next.get(w.id) ?? w);
    revisions.set(row, materializeObjects(row));
    row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
    this.dirtyCache.add(row.target.id); this.emit();
  }
  acceptSessionSummary(target: Target, summary: SessionSummary): void {
    const row = this.rows.find(row => sameMachine(row.target,target));
    if (!row || !this.canPublish(row)) return;
    row.sessions = [...new Map([...row.sessions,summary].map(s => [s.id,s])).values()];
    row.activeSessions = row.activeSessions?.map(s => s.id === summary.id ? summary : s);
    if (row.sessionEtags) delete row.sessionEtags[summary.id];
    row.pageViews = undefined;
    row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
    row.sessionTotal = row.sessions.length;
    revisions.set(row, materializeObjects(row));
    this.dirtyCache.add(row.target.id); this.emit();
  }
  async workspacePage(target: Target, workspaceId: string, cursor: string | null = null) {
    const page = await this.useSource(target, client => this.currentPage(target,client,workspaceId,cursor,10));
    const row = this.rows.find(row => row.target.id === target.id);
    if (row && this.canPublish(row)) {
      row.projectPages = { ...row.projectPages, [workspaceId]: {nextCursor: page.nextCursor, error: page.error} };
      this.emit();
    }
    return page;
  }
  private async history(target: Target, client: Client, workspaceId: string, complete: boolean, signal: AbortSignal) {
    const wanted = () => !signal.aborted && this.watches.get(target.id)?.client === client;
    const visited = new Set<string>();
    let cursor: string | null = null;
    do {
      const page = await this.currentPage(target, client, workspaceId, cursor, complete ? 100 : 10, wanted);
      this.emit();
      cursor = page.nextCursor;
      if (!complete || !cursor) return;
      if (visited.has(cursor)) throw new Error("会话分页游标未前进。");
      visited.add(cursor);
    } while (wanted());
  }

  /** Continue a source's history without redialing or re-reading earlier pages. */
  async loadMore(target: Target, signal?: AbortSignal): Promise<void> {
    const row = this.rows.find(row => row.target.id === target.id);
    if (!row?.nextCursor || !this.canPublish(row)) return;
    const cursor = row.nextCursor;
    const page = await this.useSource(target, client => this.currentPage(target,client,null,cursor,100), signal);
    if (this.disposed || signal?.aborted || !this.canPublish(row) || row.nextCursor !== cursor) return;
    if (page.catalogRevision !== undefined && page.catalogRevision !== row.catalogRevision) throw new Error("目录已更新，请重试此页。");
    row.sessionTotal = row.sessions.length;
    row.nextCursor = page.nextCursor;
    row.state = page.nextCursor ? "partial" : "ready";
    this.emit();
  }
  /** The only way this directory reaches a source: bind it, then keep its subscription live. */
  private useSource<T>(target: Target, action: (client: Client) => Promise<T>, signal?: AbortSignal, displace = true, follow = true): Promise<T> {
    return this.connections.use(target, async client => {
      clientSources.set(client, {
        read: () => this.rows.find(row => sameMachine(row.target,target)),
        removed: ids => this.acceptWorkspaceRemoval(target,ids),
        session: summary => this.acceptSessionSummary(target,summary),
        history: (id, complete, signal) => this.history(target, client, id, complete, signal),
      });
      target.deviceHandle ??= client.identity?.machineId;
      target.fingerprint ??= client.identity?.fingerprint;
      const row = this.rows.find(row => row.target.id === target.id);
      if (follow && row && this.canPublish(row)) {
        // A page read still answers from the source if the directory topic is recovering.
        try { await this.follow(target, client, false); }
        catch (error) { if (accessDenied(error)) throw error; }
      }
      return action(client);
    }, signal, true, displace);
  }
  /** The pool is closing this source's client; keep its last state as a snapshot. */
  private retire(id: string, client: Client, reason: MachineRetireReason): void {
    const watch = this.watches.get(id);
    if (!watch || watch.client !== client || reason === "denied") return;
    this.watches.delete(id); watch.stop(); clientSources.delete(client);
    const row = this.rows.find(row => row.target.id === id);
    if (!row || !this.canPublish(row) || reason === "disposed") return;
    // An interrupted first read has no prior snapshot to label as cached.
    row.cached = Boolean(row.updatedAt); row.refreshing = false; row.activityComplete = false;
    row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
    this.diagnostic("summary.source", `retired-${reason}`, row.target.deviceHandle ?? id);
    this.emit();
  }
  private async follow(target: Target, client: Client, force: boolean): Promise<void> {
    let watch = this.watches.get(target.id);
    const current = () => this.rows.find(row => row.target.id === target.id);
    if (watch?.client === client) {
      if (client.connectionState !== "ready") throw new Error("目录连接尚未恢复，上次状态仍保留。 ");
      if (force || current()?.cached) await watch.refresh();
      else await watch.ready;
      await this.headOf(watch);
      if (current()?.cached) throw new Error("目录尚未恢复，上次状态仍保留。");
      return;
    }
    watch?.stop();
    this.watches.delete(target.id);
    const row = current()!;
    const changedInstance = row.daemonInstanceId && row.daemonInstanceId !== client.identity?.daemonInstanceId;
    row.daemonInstanceId = client.identity?.daemonInstanceId;
    row.version = client.identity?.daemonVersion;
    if (changedInstance) {row.nextCursor=null; row.projectPages=undefined;}
    let removedWorkspaces = false;
    let revision = 0;
    const scope = client.watchScope("directory", {
      readCache: () => currentObjects(row),
      cachedVersions,
      operation: "catalog.sync",
      onPublication: ({batch, bytes, first}, initial, requestId) => {
        for (const op of batch.ops) {
          if (op.op !== "put") continue;
          if (op.key === errorsObject && Array.isArray(op.value)) continue;
          const value = op.value as CatalogSessionRow | CatalogWorkspaceRow | null;
          if (value && typeof value === "object") {
            if ("summary" in value && value.summary &&
                op.key === sessionObject(value.summary.workspaceId, value.summary.id)) continue;
            if ("workspace" in value && value.workspace && op.key === workspaceObject(value.workspace.id)) continue;
          }
          throw new Error("invalid summary object identity");
        }
        if (first) removedWorkspaces = false;
        const removed = batch.ops.filter(op => op.op === "remove");
        removedWorkspaces ||= removed.some(op => op.key.startsWith('["workspace",'));
        revision = Number(batch.version);
        try { this.options.onDiagnostic?.({kind: "operation", at: new Date().toISOString(), detail: {
          operation: "catalog.receive", requestId, phase: "finish", outcome: "ok", snapshot: initial,
          complete: batch.complete, revision, previousRevision: initial ? revision : Number(batch.baseVersion),
          summaryRows: batch.ops.filter(op => op.op === "put" && op.key.startsWith('["session",')).length,
          workspaceRows: batch.ops.filter(op => op.op === "put" && op.key.startsWith('["workspace",')).length,
          removedRows: removed.filter(op => op.key.startsWith('["session",')).length, responseBytes: bytes,
        }}); } catch { /* Diagnostics cannot change the publication. */ }
      },
      onUnavailable: error => {
        const row = current(), owner = this.watches.get(target.id);
        if (!row || !this.canPublish(row) || owner && owner.client !== client) return;
        if (error && accessDenied(error)) {
          this.deny(row);
          this.emit();
          return;
        }
        row.activityComplete=false; row.catalogGeneration=(row.catalogGeneration ?? 0)+1;
        row.refreshing=!error && client.connectionState === "ready"; row.cached=Boolean(row.updatedAt);
        if (error && client.connectionState === "ready") row.state=classify(error);
        this.emit();
      },
    });
    const stop = scope.subscribe((objects, initial) => {
      if (!this.canPublish(row) || this.watches.get(target.id)?.client !== client) return;
      if (initial) row.catalogGeneration = (row.catalogGeneration ?? 0) + 1;
      row.catalogRevision = revision;
      useObjects(row, objects);
      row.activityComplete = !row.catalogErrors?.length;
      row.updatedAt = new Date().toISOString();
      this.dirtyCache.add(row.target.id);
      if (!initial && !row.cached) this.confirm(row);
      if (initial || removedWorkspaces) this.repairVisible(target, client);
      this.emit();
    });
    const release = this.connections.retain(client, {
      retired: reason => this.retire(target.id, client, reason),
      preferred: () => this.preferredIds.has(target.id),
    });
    watch = {client, ready: scope.ready(), refresh: scope.refresh, stop: () => {stop(); release?.();}};
    this.watches.set(target.id,watch);
    try {await watch.ready; await this.headOf(watch);}
    catch(error) {if (client.connectionState === "closed" && this.watches.get(target.id) === watch) {watch.stop();this.watches.delete(target.id);} throw error;}
  }

  private async currentPage(target: Target, client: Client, workspaceId: string | null, cursor: string | null, limit: number, wanted?: () => boolean) {
    const [page] = await this.currentPages(target, client, [{ workspaceId, cursor, limit }], wanted);
    if (!page || page.error) throw new Error(page?.error ?? "目标机器没有返回会话页。");
    return page;
  }

  private async currentPages(target: Target, client: Client, requests: SessionPageRequest[], wanted: () => boolean = () => true) {
    for (let attempt = 0; attempt < 3; attempt++) {
      const row = this.rows.find(row => row.target.id === target.id);
      if (!row || !this.canPublish(row) || !wanted()) throw new DOMException("Cancelled", "AbortError");
      const generation = row.catalogGeneration, revision = row.catalogRevision;
      const views = requests.map(({ workspaceId, cursor, limit }) => {
        const key = JSON.stringify([workspaceId, cursor, limit, this.includeArchived]);
        const cached = row.pageViews?.[key];
        const known = cached?.ids.every(id => row.sessions.some(s => s.id === id)) ? cached : undefined;
        return { key, known };
      });
      const pages = await readSessionPages(client, requests.map((request, index) => {
        const view = views[index]?.known;
        return view ? { ...request, ifNoneMatch: view.etag } : request;
      }), this.includeArchived);
      if (!this.canPublish(row)) throw new DOMException("Cancelled", "AbortError");
      if (!wanted()) throw new DOMException("Cancelled", "AbortError");
      if (generation !== row.catalogGeneration || revision !== row.catalogRevision ||
          pages.some(page => !page.error && (page.catalogRevision ?? -1) < (revision ?? 0))) continue;

      const objects = new Map(currentObjects(row));
      const pageViews = { ...row.pageViews };
      for (const [index, page] of pages.entries()) {
        if (page.error) continue;
        for (const summary of page.sessions) {
          const key = sessionObject(summary.workspaceId, summary.id);
          const current = objects.get(key) as CatalogSessionRow | undefined;
          objects.set(key, { summary, etag: page.catalogEtags?.[summary.id] ?? "", active: current?.active ?? false });
        }
        const { key, known } = views[index]!;
        if (page.notModified && !known) throw new Error("会话页缺少已确认的缓存。");
        if (page.etag) pageViews[key] = { etag: page.etag, ids: page.notModified ? known!.ids : page.sessions.map(s => s.id) };
      }
      useObjects(row, objects);
      row.pageViews = pageViews;
      this.dirtyCache.add(row.target.id);
      return pages;
    }
    throw new Error("目录正在变化，请重试此页。");
  }

  /** A newer snapshot supersedes an older confirmation pass. */
  private async headOf(watch: {head?: Promise<void>}): Promise<void> {
    for (let head = watch.head; head; head = watch.head) { await head; if (watch.head === head) return; }
  }
  private confirm(row: MachineSummary): void {
    row.cached=false; row.refreshing=false; row.stateSource="daemon"; row.observedAt=new Date().toISOString();
    row.state = row.nextCursor || row.workspaceTotal > MAX_ITEMS_PER_SOURCE || row.catalogErrors?.length ? "partial" : "ready";
    this.retries.delete(row.target.id);
  }

  /** Confirms the newest snapshot after its first history page, then fills project previews. */
  private repairVisible(target: Target, client: Client): void {
    const watch=this.watches.get(target.id), row=this.rows.find(row => row.target.id === target.id);
    if (!watch || watch.client !== client || !row || !this.canPublish(row)) return;
    const pass=(watch.pass ?? 0)+1; watch.pass=pass;
    const live = () => this.canPublish(row) && this.watches.get(target.id) === watch && watch.pass === pass;
    let confirmed!: () => void;
    watch.head=new Promise<void>(resolve => {confirmed=resolve;});
    const fail = (error: unknown) => {
      if (!live()) return;
      if (classify(error) === "denied") {this.deny(row); this.emit();}
      else this.diagnostic("summary.repair", classify(error), target.deviceHandle ?? target.id);
    };
    void (async () => {
      let head = true;
      if (!row.catalogErrors?.length) {
        try {
          const page=await this.currentPage(target,client,null,null,100,live);
          if (live()) row.nextCursor=page.nextCursor;
        } catch (error) {
          if (accessDenied(error)) throw error;
          fail(error); head=false;
        }
      }
      if (!live()) return;
      // A complete catalog confirms the source; a failed history page leaves it partial.
      this.confirm(row);
      if (!head) row.state="partial";
      this.emit(); confirmed();
      const bad = new Set(row.catalogErrors?.map(e => e.workspaceId));
      const scopes=row.workspaces.filter(w => !bad.has(w.id) && (row.catalogErrors?.length || row.projectPages?.[w.id] || !w.agentSpace?.parentWorkspaceId && row.workspaces.some(c => c.agentSpace?.parentWorkspaceId === w.id))).slice(0,32);
      // First history stays independent. Project previews share bounded batches
      // of at most 10 scopes and 100 rows, so each group needs a single RTT.
      for (let offset = 0; offset < scopes.length; offset += 10) {
        if (!live()) return;
        const group = scopes.slice(offset, offset + 10);
        try {
          const pages = await this.currentPages(target, client, group.map(workspace => ({
            workspaceId: workspace.id, cursor: null, limit: row.projectPages?.[workspace.id] ? 10 : 5,
          })), live);
          if (!live()) return;
          row.projectPages = { ...row.projectPages, ...Object.fromEntries(pages.map(page => [
            page.workspaceId!, { nextCursor: page.nextCursor, error: page.error },
          ])) };
        } catch (error) {
          if (accessDenied(error) || (error as Error)?.name === "AbortError") throw error;
          if (!live()) return;
          const message = error instanceof Error ? error.message : String(error);
          row.projectPages = { ...row.projectPages, ...Object.fromEntries(group.map(workspace => [
            workspace.id, { nextCursor: row.projectPages?.[workspace.id]?.nextCursor ?? null, error: message },
          ])) };
        }
        this.emit();
      }
    })().catch(fail).finally(() => confirmed());
  }

  private async read(target: Target, signal: AbortSignal, force = false, displace = true): Promise<void> {
    try {
      await withReadDeadline(
        signal => this.useSource(target, client => this.follow(target, client, force), signal, displace, false),
        signal, "summary source",
      );
    } catch (error) {
      this.diagnostic("summary.read", classify(error), target.deviceHandle ?? target.id);
      throw error;
    }
  }
}
async function withReadDeadline<T>(read: (signal: AbortSignal) => Promise<T>, signal: AbortSignal, label: string): Promise<T> {
  const deadline = new AbortController();
  const timeout = setTimeout(() => deadline.abort(Object.assign(new Error(`${label} timed out`), { code: "timeout" })), SOURCE_TIMEOUT_MS);
  const cancel = () => deadline.abort(signal.reason);
  signal.addEventListener("abort", cancel, { once: true });
  if (signal.aborted) cancel();
  try {
    deadline.signal.throwIfAborted();
    return await abortable(read(deadline.signal), deadline.signal);
  } finally {
    clearTimeout(timeout);
    signal.removeEventListener("abort", cancel);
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
