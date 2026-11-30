import { describe, expect, it, vi } from "vitest";

import { sameMachine, MachineConnections } from "./machine-connections";
import { catalogSession, catalogSourceSnapshot, confirmSessionObservation, MachineSummaryDirectory, observeCatalogSource, readWorkspaceHistory, type MachineSummary } from "../workspace/directory";
import type { Client } from "./client";
import type { Target } from "./target";
import { catalogSources, readSessionPage } from "./scopes";
import { advanceScopeQuery, clearDirectoryCaches, confirmScopeView, notifyScopeCache, scopeQueryCursor, scopeView, sourceScopeCache, subscribeScopeCache, type ScopeCache } from "./scope-cache";

describe("machine source identity", () => {
  it("admits removals only from the current directory refresh", async () => {
    const target: Target = { id: "route", deviceHandle: "current", label: "Current", kind: "remote" };
    const close = vi.fn();
    const client = {
      connectionState: "ready", identity: { machineId: "current" }, close,
      onStateChange: () => () => {}, setDataChannelEnabled() {}, setRtcEnabled() {},
    } as unknown as Client;
    let finishFirst!: (targets: Target[]) => void;
    const first = new Promise<Target[]>(resolve => { finishFirst = resolve; });
    const targets = vi.fn<() => Promise<Target[]>>()
      .mockReturnValueOnce(first).mockResolvedValueOnce([target]).mockResolvedValue([]);
    const pool = new MachineConnections({
      targets,
      openTarget: async () => ({ url: "ws://current", via: "relay", label: target.label }),
    }, { connect: () => client });
    const directory = new MachineSummaryDirectory(pool);
    const options = { sourceIds: new Set<string>() };
    const lease = await pool.acquire(target);
    try {
      const superseded = directory.refresh(options).catch(error => error);
      expect(targets).toHaveBeenCalledTimes(1);
      const current = await directory.refresh(options);
      expect(current.sources.map(row => row.target.id)).toEqual([target.id]);
      finishFirst([]);
      await first;
      expect(await superseded).toMatchObject({ name: "AbortError" });
      expect(pool.hasReady(target)).toBe(true);
      expect(directory.snapshot()).toBe(current);
      expect(close).not.toHaveBeenCalled();

      expect((await directory.refresh(options)).sources).toEqual([]);
      expect(close).toHaveBeenCalledExactlyOnceWith("denied");
    } finally {
      finishFirst([]);
      lease.release();
      directory.close();
      pool.close();
    }
  });

  it("releases a cancelled read and keeps a replacement safe from its late denial", async () => {
    const [first, second] = ["first", "second"].map(id => ({ id, label: id, kind: "remote" as const }));
    const pool = new MachineConnections({
      targets: async () => [first!, second!],
      openTarget: async id => ({ url: `ws://${id}`, via: "relay", label: id }),
    }, { connect: () => ({
      connectionState: "ready", onStateChange: () => () => {},
      setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
    } as unknown as Client), limit: 1 });
    let deny!: (error: unknown) => void;
    const wire = new Promise<void>((_resolve, reject) => { deny = reject; });
    void wire.catch(() => {});
    const signal = new AbortController();
    const read = vi.fn(() => wire);
    const canceled = pool.use(first!, read, signal.signal).catch(error => error);
    try {
      await vi.waitFor(() => expect(read).toHaveBeenCalledOnce());
      signal.abort();
      expect(await canceled).toMatchObject({ name: "AbortError" });
      const next = await pool.acquire(second!);
      next.release();
      const replacement = await pool.acquire(first!);
      deny({ code: "unauthorized" });
      await wire.catch(() => {});
      expect(pool.hasReady(first!)).toBe(true);
      replacement.release();
      await expect(pool.use(first!, async () => { throw { code: "unauthorized" }; })).rejects.toMatchObject({ code: "unauthorized" });
      expect(pool.hasReady(first!)).toBe(false);
    } finally {
      deny({ code: "unauthorized" });
      pool.close();
    }
  });

  it("rejects a pre-admitted client with the wrong machine identity", async () => {
    const target: Target = { id: "route", deviceHandle: "expected", label: "Machine", kind: "remote" };
    const close = vi.fn();
    const client = {
      connectionState: "ready", identity: { machineId: "different" }, close,
      onStateChange: () => () => {}, setDataChannelEnabled() {}, setRtcEnabled() {},
    } as unknown as Client;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://machine", via: "relay", label: target.label }),
    }, { connect: () => client });
    try {
      await expect(pool.acquire(target)).rejects.toMatchObject({
        code: "unauthorized", message: "目标机器身份不匹配。",
      });
      expect(close).toHaveBeenCalledExactlyOnceWith("denied");
    } finally {
      pool.close();
    }
  });

  it("keeps a route whose name equals a different source's device ID", async () => {
    const targets: Target[] = [
      { id: "shared-spelling", label: "Route only", kind: "remote" },
      { id: "paired-route", deviceHandle: "shared-spelling", label: "Paired", kind: "remote" },
    ];
    const pool = new MachineConnections({
      targets: async () => targets,
      openTarget: async () => { throw new Error("an unopened directory should not dial"); },
    });
    const directory = new MachineSummaryDirectory(pool);
    const initial = directory.snapshot();
    expect(directory.snapshot()).toBe(initial);
    try {
      const result = await directory.refresh({ sourceIds: new Set() });
      expect(result.sources.map(row => row.target.id)).toEqual(["shared-spelling", "paired-route"]);
      expect(directory.snapshot()).toBe(result);
      expect(directory.value).toBe(result);
    } finally {
      directory.close();
      pool.close();
    }
  });

  it("restores offline directory rows after a previous refresh retires", async () => {
    const target: Target = {
      id: "offline", deviceHandle: "offline", fingerprint: "FP-OFFLINE",
      label: "Offline machine", kind: "remote", online: false,
    };
    const summary = {
      id: "s_saved", workspaceId: "project", agentId: "genet",
      createdAtMs: 1, updatedAtMs: 1, status: "idle", archived: false,
    };
    const saved = {
      updatedAt: "2026-11-30T00:00:00.000Z",
      objects: [[JSON.stringify(["session", "project", summary.id]), { summary, active: false }]],
    };
    let finish!: () => void;
    const delayed = new Promise<typeof saved>(resolve => { finish = () => resolve(saved); });
    const restore = vi.spyOn(await import("./scope-cache"), "restoreScope")
      .mockReturnValueOnce(delayed).mockResolvedValue(saved);
    const directory = new MachineSummaryDirectory({
      targets: async () => [target],
      openTarget: async () => { throw new Error("offline directory must not open a peer"); },
    }, { cacheScope: async () => "owner" });
    const retired = directory.refresh().catch(error => error);
    try {
      await vi.waitFor(() => expect(restore).toHaveBeenCalledOnce());
      const latest = await directory.refresh();
      expect(latest.sources[0]).toMatchObject({
        state: "offline", cached: true, sessions: [summary],
      });
      finish();
      expect(await retired).toMatchObject({ name: "AbortError" });
      expect(directory.snapshot()).toBe(latest);
    } finally {
      finish();
      await retired;
      directory.close();
      restore.mockRestore();
    }
  });

  it("cancels a project read while its directory source is still arriving", async () => {
    const readScope = vi.fn();
    const client = { readScope } as unknown as Client;
    const controller = new AbortController();
    const ready = readWorkspaceHistory(client, "project", true, controller.signal);
    controller.abort();
    await expect(ready).rejects.toMatchObject({ name: "AbortError" });
    expect(readScope).not.toHaveBeenCalled();
  });

  it("does not reuse directory readiness after the source is replaced", async () => {
    const readScope = vi.fn().mockResolvedValue([{ rows: [], workspaceId: "project" }]);
    const client = { readScope } as unknown as Client;
    const ready: MachineSummary = {
      target: { id: "machine", label: "Machine", kind: "remote" },
      state: "ready", stateSource: "daemon", observedAt: "", updatedAt: null,
      catalogRevision: 1, sessions: [], workspaces: [],
    };
    catalogSources.set(client, { current: ready, includeArchived: false });
    const history = readWorkspaceHistory(client, "project", false, new AbortController().signal);
    catalogSources.set(client, {
      current: { ...ready, state: "loading", catalogRevision: undefined }, includeArchived: false,
    });
    await expect(history).rejects.toMatchObject({ name: "AbortError" });
    expect(readScope).not.toHaveBeenCalled();
  });

  it("does not read or restore a source's history after its directory is denied", async () => {
    const target: Target = { id: "machine", label: "Machine", kind: "remote" };
    const request = { workspaceId: "project", cursor: null, limit: 10 };
    const prior = { id: "s1", workspaceId: "project", agentId: "genet", createdAtMs: 1, updatedAtMs: 1, status: "idle", archived: false } as const;
    let finishRead!: (rows: unknown) => void;
    const late = new Promise(resolve => { finishRead = resolve; });
    const response = [{ rows: [], workspaceId: "project", catalogRevision: 1 }];
    const readScope = vi.fn(() => late);
    let revoke!: () => void;
    const client = {
      connectionState: "ready",
      onStateChange: () => () => {},
      setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
      watchScope: vi.fn((_scope, options: { onUnavailable(error: unknown): void }) => {
        revoke = () => options.onUnavailable({ code: "unauthorized" });
        return { ready: async () => {}, confirmed: () => false, subscribe: () => () => {}, refresh: async () => {} };
      }),
      readScope,
    } as unknown as Client;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://machine", via: "relay", label: target.label }),
    }, { connect: () => client });
    const directory = new MachineSummaryDirectory(pool);
    const published = vi.fn();
    const stop = observeCatalogSource(client, published);
    try {
      await directory.refresh();
      const observations = vi.fn(() => catalogSession(client, prior.id));
      const stopObserving = subscribeScopeCache(sourceScopeCache(client), observations);
      try {
        expect(confirmSessionObservation(client, prior, [1, `${"0".repeat(64)}:0`])).toBe(true);
        expect(observations.mock.results.map(({ value }) => value)).toEqual([prior]);
      } finally {
        stopObserving();
      }
      expect(catalogSession(client, prior.id)).toEqual(prior);
      const publishedCount = published.mock.calls.length;
      expect(publishedCount).toBeGreaterThan(0);
      notifyScopeCache(sourceScopeCache(client));
      expect(published).toHaveBeenCalledTimes(publishedCount);
      const read = readSessionPage(client, request, false);
      const rejected = read.catch(error => error);
      await vi.waitFor(() => expect(readScope).toHaveBeenCalledTimes(1));
      const original = catalogSources.get(client)!;
      catalogSources.set(client, { ...original });
      revoke();
      expect(published).toHaveBeenCalledTimes(publishedCount);
      expect(catalogSourceSnapshot(client)).toBe(original.current);
      catalogSources.set(client, original);
      revoke();
      expect(client.connectionState).toBe("ready");
      expect(published).toHaveBeenLastCalledWith(expect.objectContaining({ state: "denied", sessions: [] }));
      expect(catalogSourceSnapshot(client)).toMatchObject({ state: "denied", activityComplete: false, sessions: [], workspaces: [] });
      expect(catalogSession(client, prior.id)).toBeUndefined();

      const blocked = readSessionPage(client, request, false).catch(error => error);
      expect(readScope).toHaveBeenCalledTimes(1);
      expect(await blocked).toMatchObject({ name: "AbortError" });
      await expect(readWorkspaceHistory(client, "project", true, new AbortController().signal)).rejects.toThrow("目录读取未完成");
      finishRead(response);
      expect(await rejected).toMatchObject({ name: "AbortError" });
    } finally {
      finishRead(response);
      await late;
      stop();
      directory.close();
      pool.close();
    }
  });

  it("does not republish an older machine view when a reader confirms another source", async () => {
    const targets = ["first", "second"].map(id => ({ id, label: id, kind: "remote" as const }));
    const clients = targets.map(() => ({
      connectionState: "ready",
      onStateChange: () => () => {}, setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
      watchScope: (_scope: string, { cache }: { cache: ScopeCache }) => ({
        ready: async () => {}, refresh: async () => {}, confirmed: () => true,
        subscribe(listener: (objects: ScopeCache["objects"], initial: boolean) => void) {
          cache.version = "1";
          listener(cache.objects, true);
          return () => {};
        },
      }),
    }) as unknown as Client);
    const pool = new MachineConnections({
      targets: async () => targets,
      openTarget: async id => ({ url: `ws://${id}`, via: "relay", label: id }),
    }, { connect: endpoint => clients[targets.findIndex(target => target.id === endpoint.label)]! });
    const directory = new MachineSummaryDirectory(pool);
    try {
      await directory.refresh();
      const confirm = (index: number, workspaceId = "w1") => confirmSessionObservation(clients[index]!, {
        id: targets[index]!.id, workspaceId, agentId: "genet",
        createdAtMs: 1, updatedAtMs: 1, status: "idle", archived: false,
      }, [2, `${"0".repeat(64)}:0`]);
      let nested: boolean | undefined;
      const counts: number[] = [];
      const stopFirst = observeCatalogSource(clients[0]!, row => {
        if (row.sessions.length && nested === undefined) {
          nested = false;
          nested = confirm(1);
        }
      });
      const stopSecond = observeCatalogSource(clients[1]!, row => counts.push(row.sessions.length));
      try {
        expect(confirm(0)).toBe(true);
        expect(nested).toBe(true);
        expect(confirm(0, "w2")).toBe(true);
        const confirmed = catalogSourceSnapshot(clients[0]!)!.sessions;
        expect(confirmed.map(row => row.workspaceId)).toEqual(["w1", "w2"]);
        expect(catalogSession(clients[0]!, "first")).toBe(confirmed[0]);
        expect(catalogSession(clients[1]!, "first")).toBeUndefined();
        expect(directory.snapshot().sources[1]!.sessions.map(row => row.id)).toEqual(["second"]);
        expect(catalogSourceSnapshot(clients[1]!)?.sessions.map(row => row.id)).toEqual(["second"]);
        expect(counts.slice(counts.indexOf(1))).not.toContain(0);
        const revoked = vi.fn();
        const stopDirectory = directory.subscribe(revoked);
        revoked.mockClear();
        try {
          await clearDirectoryCaches();
          expect(revoked).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
            sources: targets.map(() => expect.objectContaining({ state: "denied", sessions: [] })),
          }));
          expect(catalogSourceSnapshot(clients[0]!)?.state).toBe("denied");
          expect(catalogSourceSnapshot(clients[1]!)?.state).toBe("denied");
        } finally {
          stopDirectory();
        }
      } finally {
        stopFirst();
        stopSecond();
      }
    } finally {
      directory.close();
      pool.close();
    }
  });

  it("stops preview repairs when the source becomes unavailable before the page arrives", async () => {
    const target: Target = { id: "machine", label: "Machine", kind: "remote" };
    const workspace = (id: string, parentWorkspaceId?: string) => ({
      workspace: { id, name: id, agentSpace: { parentWorkspaceId } },
    });
    let finishRead!: (page: unknown) => void;
    let unavailable!: (error: Error) => void;
    const page = [{ workspaceId: "parent", rows: [], catalogRevision: 1 }];
    const readScope = vi.fn().mockImplementationOnce(() => new Promise(resolve => { finishRead = resolve; }))
      .mockResolvedValue(page);
    let cache!: ScopeCache;
    const client = {
      connectionState: "ready",
      onStateChange: () => () => {},
      setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
      watchScope: (_scope: string, options: { cache: ScopeCache; onUnavailable(error: Error): void }) => {
        cache = options.cache;
        unavailable = options.onUnavailable;
        return {
          ready: async () => {}, refresh: async () => {}, confirmed: () => true,
          subscribe(listener: (objects: ScopeCache["objects"], initial: boolean) => void) {
            cache.objects = new Map([
              ['["workspace","parent"]', workspace("parent")],
              ['["workspace","child"]', workspace("child", "parent")],
            ]);
            cache.version = "1";
            listener(cache.objects, true);
            return () => {};
          },
        };
      },
      readScope,
    } as unknown as Client;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://machine", via: "relay", label: target.label }),
    }, { connect: () => client });
    const directory = new MachineSummaryDirectory(pool);
    try {
      await directory.refresh();
      expect(readScope).toHaveBeenCalledTimes(1);
      unavailable(new Error("connection interrupted"));
      finishRead(page);
      await cache.readQueue;
      expect(readScope).toHaveBeenCalledTimes(1);
      expect(directory.snapshot().sources[0]).toMatchObject({ cached: true, state: "unavailable" });
    } finally {
      directory.close();
      pool.close();
    }
  });

  it("keeps a page cursor advanced by loadMore when an older watch publication arrives", async () => {
    const target: Target = { id: "machine", label: "Machine", kind: "remote" };
    let cache!: ScopeCache;
    let publish!: (objects: ReadonlyMap<string, unknown>, initial: boolean) => void;
    let onPublication!: (publication: unknown, initial: boolean, requestId: string) => unknown;
    let finishRead!: (page: unknown) => void;
    let startRead!: () => void;
    let queryCursor!: { key: string; prefix: string; objectKey: string };
    let view!: ReturnType<typeof scopeView>;
    let initialCursor: string | null = null;
    const readStarted = new Promise<void>(resolve => { startRead = resolve; });
    const pageKey = JSON.stringify(["page"]);
    const client = {
      connectionState: "ready",
      identity: { daemonInstanceId: "daemon", daemonVersion: "1", machineId: "machine" },
      onStateChange: () => () => {}, setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
      watchScope: (_scope: string, options: { cache: ScopeCache; onPublication: typeof onPublication; queryCursor: typeof queryCursor }) => {
        cache = options.cache;
        onPublication = options.onPublication;
        queryCursor = options.queryCursor;
        view = scopeView(cache, "directory");
        let ready = false;
        return {
          confirmed: () => ready,
          ready: async () => {
            if (ready) return;
            await Promise.resolve();
            ready = true;
            initialCursor = scopeQueryCursor(cache, queryCursor.key) ?? null;
            cache.objects = new Map([[pageKey, "cursor-1"]]);
            confirmScopeView(cache, view, new Map(cache.objects), "1", queryCursor);
            publish?.(cache.objects, true);
          },
          subscribe: (listener: typeof publish) => {
            publish = (objects, initial) => {
              const version = initial ? "1" : "2";
              confirmScopeView(cache, view, new Map(objects), version, {
                ...queryCursor, expectedCursor: initial ? undefined : initialCursor,
              });
              cache.version = version;
              listener(objects, initial);
            };
            return () => { publish = () => {}; };
          },
          refresh: async () => {},
        };
      },
      readScope: vi.fn(() => {
        startRead();
        return new Promise(resolve => { finishRead = resolve; });
      }),
    } as unknown as Client;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://machine", via: "relay", label: target.label }),
    }, { connect: () => client });
    const directory = new MachineSummaryDirectory(pool);
    try {
      await directory.refresh();
      expect(directory.snapshot().sources[0]).toMatchObject({
        nextCursor: "cursor-1", catalogRevision: 1, activityComplete: true,
      });
      const loading = directory.loadMore(target);
      await readStarted;
      onPublication({ batch: { ops: [], version: "2", baseVersion: "1", complete: true }, bytes: 0, first: true }, false, "watch-2");
      const observedCursor = vi.fn(() => catalogSourceSnapshot(client)?.nextCursor);
      const stopObserving = subscribeScopeCache(cache, observedCursor);
      try {
        finishRead([{ rows: [], workspaceId: null, catalogRevision: 2, etag: "page-1", nextCursor: "cursor-2" }]);
        await loading;
        expect(observedCursor.mock.results.map(({ value }) => value)).toEqual(["cursor-2"]);
      } finally {
        stopObserving();
      }
      expect(directory.snapshot().sources[0]?.nextCursor).toBe("cursor-2");

      cache.objects = new Map([[pageKey, "cursor-1"]]);
      publish(cache.objects, false);
      expect(directory.snapshot().sources[0]).toMatchObject({ nextCursor: "cursor-2", catalogRevision: 2 });
      directory.suspend();
      expect(directory.snapshot().sources[0]).toMatchObject({ cached: true, activityComplete: false });
    } finally {
      directory.close();
      pool.close();
    }
  });

  it("binds a replayed directory before accepting it and leaves a newer binding installed", async () => {
    const target: Target = { id: "machine", label: "Machine", kind: "remote" };
    const lastPage = [{ workspaceId: null, catalogRevision: 7, rows: [], nextCursor: null }];
    let finishPage!: (value: typeof lastPage) => void;
    const pendingPage = new Promise<typeof lastPage>(resolve => { finishPage = resolve; });
    const readScope = vi.fn().mockReturnValueOnce(pendingPage).mockResolvedValue(lastPage);
    const client = {
      connectionState: "ready",
      identity: { daemonInstanceId: "daemon", daemonVersion: "1", machineId: "machine" },
      onStateChange: () => () => {}, setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
      readScope,
      watchScope: (_scope: string, { cache }: { cache: ScopeCache }) => ({
        ready: async () => {}, refresh: async () => {}, confirmed: () => cache.version === "7",
        subscribe(listener: (objects: ScopeCache["objects"], initial: boolean) => void) {
          cache.version = "7";
          listener(cache.objects, true);
          return () => {};
        },
      }),
    } as unknown as Client;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://machine", via: "relay", label: target.label }),
    }, { connect: () => client });
    const old = new MachineSummaryDirectory(pool);
    const replacement = new MachineSummaryDirectory(pool);
    try {
      expect((await old.refresh()).sources[0]).toMatchObject({ state: "ready", catalogRevision: 7 });
      expect((await replacement.refresh()).sources[0]).toMatchObject({ state: "ready", catalogRevision: 7 });
      const current = catalogSourceSnapshot(client);
      await old.refresh();
      expect(catalogSourceSnapshot(client)).toBe(current);
      advanceScopeQuery(sourceScopeCache(client), "directory.page", "next");
      const loading = replacement.loadMore(target);
      await vi.waitFor(() => expect(readScope).toHaveBeenCalledTimes(1));
      old.close();
      expect(catalogSourceSnapshot(client)).toBe(current);
      expect(catalogSources.get(client)?.pages?.active()).toBe(true);
      finishPage(lastPage);
      await loading;
      expect(readScope).toHaveBeenCalledTimes(1);
      expect(replacement.snapshot().sources[0]?.nextCursor).toBeNull();
    } finally {
      finishPage(lastPage);
      old.close();
      replacement.close();
      pool.close();
    }
  });

  it("separates changed fingerprints while recognizing two routes to the same peer", () => {
    const first: Target = { id: "a", label: "A", kind: "remote", deviceHandle: "m", fingerprint: "first" };
    expect(sameMachine(first, { ...first, id: "b" })).toBe(true);
    expect(sameMachine(first, { ...first, fingerprint: "replacement" })).toBe(false);
  });
});
