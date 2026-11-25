import type { Client, ClientOptions } from "./client";
import { MachineConnections, accessDenied, sameMachine, withDeadline, type MachineSource, type MachineRetireReason } from "./machine-connections";
import type { Target } from "./target";

export type SourceState = "deferred" | "waiting" | "loading" | "ready" | "offline" | "denied" | "timeout" | "unavailable" | "notChecked" | "partial" | "rateLimited";
type Observation = Pick<ClientOptions, "socketFactory" | "onDiagnostic"> & { cacheScope?: () => Promise<string | null> };
export interface SourceStatus {
  target: Target;
  state: SourceState;
  stateSource: "directory" | "daemon" | "request";
  observedAt: string;
  refreshing?: boolean;
  cached?: boolean;
}
type ScopeSubscription = { ready: Promise<void>; stop(): void; refresh(): Promise<void> };
export interface ScopeSource extends SourceStatus {
  watch?: ScopeSubscription & { client: Client; pass?: number };
  attempted?: boolean;
  retry?: { at: number; step: number };
  hydrated?: boolean;
}
export const sourceReady = ({ state }: SourceStatus) => state === "ready" || state === "partial";
const timedOut = (state: SourceState) => state === "timeout" || state === "unavailable";
const TIMEOUT_MS = 45_000;
const RETRY_MS = [60_000, 120_000, 300_000];

export function sourceError(error: unknown): SourceState {
  const value = error as { status?: number; code?: string; detail?: { code?: string } };
  const code = value?.code ?? value?.detail?.code;
  if (accessDenied(error)) return "denied";
  if (value?.status === 429) return "rateLimited";
  if (value?.status === 409 || code === "machineOffline") return "offline";
  if ([408, 504].includes(value?.status ?? 0) || code === "timeout" || (error instanceof Error && error.name === "ClientRequestTimeoutError")) return "timeout";
  return "unavailable";
}

/** Admit and retry bounded groups of observations over the existing machine leases. */
export abstract class MachineScopeSet<Row extends ScopeSource, View> {
  protected readonly connections: MachineConnections;
  protected rows: Row[] = [];
  protected owner = "";
  protected directoryDenied = false;
  private readonly ownsConnections: boolean;
  private readonly unbind: () => void;
  private controller?: AbortController;
  private disposed = false;
  private rotation = 0;
  private preferred = new Set<string>();
  private observers = new Set<(view: View) => void>();
  private publishedView?: View;

  constructor(source: MachineSource | MachineConnections, private readonly options: Observation) {
    this.ownsConnections = !(source instanceof MachineConnections);
    this.connections = source instanceof MachineConnections ? source : new MachineConnections(source, options);
    this.unbind = this.connections.onInvalidated(target => {
      for (const row of this.rows) if (row.target.id === target.id || target.deviceHandle && row.target.deviceHandle === target.deviceHandle) this.deny(row);
      this.emit();
    });
  }

  protected abstract create(source: ScopeSource): Row;
  protected abstract view(): View;
  protected abstract deny(row: Row): void;
  protected abstract freeze(row: Row): void;
  protected abstract restore(row: Row, signal: AbortSignal): Promise<void>;
  protected abstract observe(row: Row, client: Client): ScopeSubscription;
  protected unbound(_client: Client): void {}
  protected published(_view: View): void {}

  snapshot = (): View => this.publishedView ??= this.view();
  get value(): View { return this.snapshot(); }
  prefer(ids: Iterable<string>): void { this.preferred = new Set(ids); }

  subscribe = (observer: (value: View) => void): (() => void) => {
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
  protected source(target: Target): Row | undefined { return this.rows.find(row => sameMachine(row.target, target)); }
  protected canPublish(row: Row): boolean {
    return !this.disposed && !this.directoryDenied && row.state !== "denied" && this.rows.includes(row);
  }
  protected stop(row: Row): Client | undefined {
    const watch = row.watch;
    row.watch = undefined;
    if (watch) {
      this.unbound(watch.client);
      watch.stop();
      return watch.client;
    }
  }

  private retired(row: Row, client: Client, reason: MachineRetireReason): void {
    if (row.watch?.client !== client || reason === "denied") return;
    this.stop(row);
    if (this.canPublish(row) && reason !== "disposed") {
      this.freeze(row);
      this.diagnostic("summary.source", `retired-${reason}`, row.target.deviceHandle ?? row.target.id);
      this.emit();
    }
  }

  private async follow(row: Row, client: Client, force: boolean): Promise<void> {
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

  protected useSource<T>(target: Target, action: (client: Client) => Promise<T>, signal?: AbortSignal): Promise<T> {
    return this.connections.use(target, async client => {
      // A scoped read can still succeed while observation is recovering.
      try {
        const row = this.source(target);
        if (row) await this.follow(row, client, false);
      } catch (error) { if (accessDenied(error)) throw error; }
      return action(client);
    }, signal, true);
  }

  protected emit(): View {
    const value = this.publishedView = this.view();
    if (!this.disposed) {
      for (const observer of [...this.observers]) {
        try { observer(value); } catch { this.diagnostic("summary.observer", "failed"); }
      }
      this.published(value);
    }
    return value;
  }
  protected diagnostic(operation: string, outcome: string, sourceId?: string): void {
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
      if (sourceReady(row)) row.state = "deferred";
    }
    this.emit();
  }
  close(): void {
    this.disposed = true;
    this.controller?.abort();
    this.observers.clear();
    for (const row of this.rows) this.stop(row);
    this.rows = [];
    this.publishedView = undefined;
    this.unbind();
    if (this.ownsConnections) this.connections.close();
  }
  protected revoke(): void {
    for (const row of this.rows) this.deny(row);
    this.connections.invalidateAll();
    this.emit();
  }

  async refresh({ signal, sourceIds, force = false }: { signal?: AbortSignal; sourceIds?: ReadonlySet<string>; force?: boolean } = {}): Promise<View> {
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
      const prior = new Map<string, Pick<ScopeSource, "state" | "stateSource" | "observedAt">>();
      for (const row of this.rows) if (!targets.some(target => sameMachine(target, row.target))) this.deny(row);
      this.rows = targets.map(target => {
        const previous = this.source(target);
        const row = previous ?? this.create({ target, state: "waiting", stateSource: "directory", observedAt: new Date().toISOString() });
        if (row.target.id !== target.id) {
          this.stop(row);
          Object.assign(row, {hydrated: true, attempted: false, retry: undefined});
        } else if (row.retry && !force && !this.preferred.has(target.id) && row.retry.at > Date.now() && active.has(target.id) && target.online !== false) {
          return Object.assign(row, {target, refreshing: false});
        }
        if (previous) prior.set(target.id, {state: row.state, stateSource: row.stateSource, observedAt: row.observedAt});
        row.target = target;
        row.refreshing = active.has(target.id) && target.online !== false;
        if (!row.refreshing || !sourceReady(row)) {
          row.state = sourceIds && !sourceIds.has(target.id) ? "deferred" : !active.has(target.id) ? "notChecked" : target.online === false ? "offline" : "waiting";
          row.stateSource = "directory";
          row.observedAt = new Date().toISOString();
          this.unconfirm(row);
        }
        return row;
      });
      const pending = this.rows.filter(row => row.refreshing);
      if (owner) await Promise.all(this.rows.filter(row => !row.hydrated).map(row => this.restore(row, current)));
      const rank = (row: Row) => (this.preferred.has(row.target.id) ? 2 : 0) + (this.connections.hasReady(row.target) ? 1 : 0);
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
            const state = sourceError(error);
            this.diagnostic("summary.read", state, row.target.deviceHandle ?? id);
            if (current.aborted || !this.canPublish(row)) continue;
            row.refreshing = false;
            if ((error as { code?: string })?.code === "capacity") {
              Object.assign(row, prior.get(id) ?? {state: "notChecked"}, {retry: undefined});
            } else {
              Object.assign(row, {state, stateSource: "request", observedAt: new Date().toISOString()});
              this.unconfirm(row);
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

  protected abstract unconfirm(row: Row): void;
}
