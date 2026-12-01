import { AssetPreviewError_, fetchPreview } from "./asset-preview";
import { setTimeout as yieldToIO } from "node:timers/promises";
import type { TimelineUpdate } from "./client";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  authorizationRenewalDelay,
  Client,
  ClientQueueFullError,
  ClientRequestTooLargeError,
  ClientRequestTimeoutError,
  ConnectionOutcomeUnknownError,
  MAX_RPC_BODY_BYTES,
  WEB_PROTOCOL_VERSION,
  waitForReady,
  type ClientDiagnosticDetail,
  type ClientDiagnosticEvent,
  type ClientOptions,
  type LocalServerProof,
} from "./client";
import {
  socketQueue,
  TEST_PEER_SECRET,
  type FakePeerOptions,
  type FakeSocket,
} from "./testing/fake-socket";
import { roundLayerKey, timelineExecution } from "./history-cache";
import { applySyncPart, confirmSyncBase } from "./sync";
import { advanceScopeQuery, cachedRecovery, clearScopeObjects, clearScopeQueryState, confirmScopeObject, confirmScopeReadBatch, confirmScopeView, historyPrefix, identifyScopeCache, identifySourceScopeCache, invalidateScopeReads, linkScopeCache, readScopeQuery, reconcileScopeObject, refreshScopeCell, reusableScopeRead, scopeQueryCursor, scopeQueryKey, scopeQueryRevision, scopeReadFence, scopeView, scopeViewObjects, selectScopeView, serializeScopeRead, sourceScopeCache, subscribeScopeCache, type ScopeCache, updateScopeObjects } from "./scope-cache";
import { catalogSources, clearHistory, confirmHistorySnapshot, confirmRoundPage, historyFor, loadRoundTrunks, readBlobObjects, readSessionPage, sessionObject, timelineNarrative, updateTimelineNarrative } from "./scopes";

describe("directory state updates", () => {
  it("reuses the published view until one of its own confirmed rows changes", () => {
    const cache: ScopeCache = { objects: new Map() };
    const view = scopeView(cache, "reader");
    confirmScopeView(cache, view, new Map([["shared", "first"]]), "1");
    const project = (rows: ReadonlyMap<string, unknown>) => rows.get("shared");
    const initial = selectScopeView(cache, view, project);
    updateScopeObjects(cache, [["elsewhere", "second"]], []);
    expect(selectScopeView(cache, view, project)).toBe(initial);
    updateScopeObjects(cache, [["shared", "updated"]], []);
    expect(selectScopeView(cache, view, project).value()).toBe("updated");
  });

  it("does not let a stale directory page confirmation overwrite a newer cursor", () => {
    const cache: ScopeCache = { objects: new Map() };
    (cache.queries ??= new Map()).set("directory.page", { cursor: "cursor-1" });
    const page = { key: "directory.page", prefix: "directory.page", expectedCursor: "cursor-stale", nextCursor: "cursor-stale" };
    const rows = [["session-1", { id: "stale" }]] as const;
    expect(confirmScopeReadBatch(cache, [{ key: page.key, page: { revision: 1, rows } }], {
      version: undefined, query: page,
    })).toBeNull();
    expect(cache.objects.has("session-1")).toBe(false);
    expect(scopeQueryCursor(cache, page.key)).toBe("cursor-1");
    expect(confirmScopeReadBatch(cache, [{ key: page.key, page: { revision: 1, rows } }], {
      version: undefined, query: { ...page, expectedCursor: "cursor-1", nextCursor: "cursor-2" },
    })).not.toBeNull();
    expect(cache.objects.get("session-1")).toEqual({ id: "stale" });
    expect(scopeQueryCursor(cache, page.key)).toBe("cursor-2");
  });

  it("confirms a round-page cursor with its objects and invalidates older query reads atomically", () => {
    const cache: ScopeCache = { objects: new Map() };
    const key = roundLayerKey("s", "r");
    const prefix = historyPrefix("s");
    const before = scopeQueryRevision(cache, key, prefix);
    expect(confirmScopeReadBatch(cache, [{ key, page: { revision: 0, rows: [["trunk:a", { id: "a" }]] } }], {
      version: undefined, query: { key, nextCursor: "cursor-1" },
    })).not.toBeNull();
    const after = scopeQueryRevision(cache, key, prefix);
    expect(after).not.toBe(before);
    expect(scopeQueryCursor(cache, key)).toBe("cursor-1");
    expect(confirmScopeReadBatch(cache, [{ key, page: { revision: 0, rows: [["trunk:b", { id: "b" }]] } }], {
      version: undefined, query: { key, expectedCursor: "cursor-stale", nextCursor: "cursor-2" },
    })).toBeNull();
    expect(scopeQueryRevision(cache, key, prefix)).toBe(after);
    expect(scopeQueryCursor(cache, key)).toBe("cursor-1");
    expect(cache.objects.has("trunk:b")).toBe(false);
    expect(confirmScopeReadBatch(cache, [{ key, page: { revision: 0, rows: [["trunk:b", { id: "b" }]] } }], {
      version: undefined, query: { key, expectedCursor: "cursor-1", nextCursor: "cursor-2" },
    })).not.toBeNull();
    expect(scopeQueryCursor(cache, key)).toBe("cursor-2");
    expect(cache.objects.get("trunk:b")).toEqual({ id: "b" });
  });

  it("discards a superseded continuation in flight or waiting to be sent", async () => {
    const key = "directory.page";
    const cache: ScopeCache = { objects: new Map(), queries: new Map([[key, { cursor: "old" }]]) };
    const query = {
      prefix: key, source: () => true, continuation: { key, expectedCursor: "old" },
      confirm: vi.fn(() => true),
    };
    let deliver!: (value: string) => void;
    const response = new Promise<string>(resolve => { deliver = resolve; });
    const inFlight = vi.fn(() => response);
    const queued = vi.fn(async () => "late");
    const first = readScopeQuery(cache, { ...query, read: inFlight });
    const second = readScopeQuery(cache, { ...query, read: queued });
    await Promise.resolve();
    expect(inFlight).toHaveBeenCalledOnce();

    updateScopeObjects(cache, [], [], { ...query.continuation, nextCursor: "new" });
    deliver("obsolete");

    await expect(Promise.all([first, second])).resolves.toEqual([null, null]);
    expect(query.confirm).not.toHaveBeenCalled();
    expect(queued).not.toHaveBeenCalled();
    expect(scopeQueryCursor(cache, key)).toBe("new");
  });

  it.each(["reply", "failure"])("discards an obsolete %s and queued reads across a source reset", async outcome => {
    const cache: ScopeCache = { objects: new Map() };
    const confirm = vi.fn((value: string) => value);
    const query = { prefix: historyPrefix("s1"), source: () => true, confirm, attempts: 2 };
    let deliver!: () => void;
    const response = new Promise<string>((resolve, reject) => {
      deliver = () => outcome === "failure" ? reject(new Error("obsolete failure")) : resolve("obsolete in flight");
    });
    const inFlight = vi.fn(() => response);
    const queued = vi.fn(async () => "obsolete queued");
    const first = readScopeQuery(cache, { ...query, read: inFlight });
    const second = readScopeQuery(cache, { ...query, read: queued });
    await Promise.resolve();
    expect(inFlight).toHaveBeenCalledOnce();

    invalidateScopeReads(cache);
    const fresh = readScopeQuery(cache, { ...query, read: async () => "new source" });
    deliver();

    await expect(Promise.all([first, second, fresh])).resolves.toEqual([null, null, "new source"]);
    expect(inFlight).toHaveBeenCalledOnce();
    expect(queued).not.toHaveBeenCalled();
    expect(confirm.mock.calls).toEqual([["new source", undefined]]);
  });

  it("starts a new daemon's finite read before the retired daemon answers", async () => {
    const cache: ScopeCache = { objects: new Map(), instance: "previous" };
    const confirm = vi.fn((value: string) => value);
    const query = { prefix: historyPrefix("s1"), source: () => true, confirm };
    let release!: (value: string) => void;
    const blocked = new Promise<string>(resolve => { release = resolve; });
    const old = readScopeQuery(cache, { ...query, read: () => blocked });
    await Promise.resolve();

    identifyScopeCache(cache, "replacement");
    const read = vi.fn(async () => "new history");
    const fresh = readScopeQuery(cache, { ...query, read });
    try {
      await Promise.resolve();
      expect(read).toHaveBeenCalledOnce();
      await expect(fresh).resolves.toBe("new history");
    } finally {
      release("obsolete history");
      await Promise.all([old, fresh]);
    }
    await expect(old).resolves.toBeNull();
    expect(confirm.mock.calls).toEqual([["new history", undefined]]);
  });

  it("discards a queued history read when its session cache is cleared", async () => {
    const cache: ScopeCache = { objects: new Map() };
    const prefix = historyPrefix("session-1");
    let release!: () => void;
    const occupied = new Promise<void>(resolve => { release = resolve; });
    const first = serializeScopeRead(cache, () => occupied);
    const query = { prefix, source: () => true, confirm: (value: string) => value };
    const read = vi.fn(async () => "old history");
    const queued = readScopeQuery(cache, { ...query, read });

    clearScopeQueryState(cache, prefix);
    const fresh = readScopeQuery(cache, { ...query, read: async () => "new history" });
    release();

    await first;
    await expect(Promise.all([queued, fresh])).resolves.toEqual([null, "new history"]);
    expect(read).not.toHaveBeenCalled();
  });

  it("discards a queued finite read when its owner changes on the same source", async () => {
    const cache: ScopeCache = { objects: new Map() };
    let owner = Symbol();
    const active = serializeScopeRead(cache, async () => {});
    const read = vi.fn(async () => "old history");
    const query = { prefix: historyPrefix("session-1"), source: () => owner, confirm: (v: string) => v };
    const queued = readScopeQuery(cache, { ...query, read });
    owner = Symbol();
    const fresh = readScopeQuery(cache, { ...query, read: async () => "new history" });

    await active;
    await expect(Promise.all([queued, fresh])).resolves.toEqual([null, "new history"]);
    expect(read).not.toHaveBeenCalled();
  });

  it.each(["directory.page", historyPrefix("session-1")])("keeps %s queued through first authentication and retries a scoped refresh", async prefix => {
    const cache: ScopeCache = { objects: new Map() };
    const active = serializeScopeRead(cache, async () => {});
    const read = vi.fn(async () => "current").mockImplementationOnce(async () => {
      invalidateScopeReads(cache, prefix);
      return "superseded";
    });
    const confirm = vi.fn((value: string) => value);
    const queued = readScopeQuery(cache, { prefix, source: () => true, read, confirm, attempts: 2 });
    identifyScopeCache(cache, "first-daemon");

    await active;
    await expect(queued).resolves.toBe("current");
    expect(read).toHaveBeenCalledTimes(2);
    expect(confirm.mock.calls).toEqual([["current", undefined]]);
  });

  it("reports a query failure while the original source and cursor still own the read", async () => {
    const cache: ScopeCache = { objects: new Map() };
    const key = roundLayerKey("s1", "r1");
    const error = new Error("source read failed");
    const confirm = vi.fn();
    advanceScopeQuery(cache, key, "current");
    await expect(readScopeQuery(cache, {
      prefix: historyPrefix("s1"), source: () => true, confirm,
      continuation: { key, expectedCursor: "current" }, read: async () => { throw error; },
    })).rejects.toBe(error);
    expect(confirm).not.toHaveBeenCalled();
    expect(scopeQueryCursor(cache, key)).toBe("current");
  });

  it("confirms point objects only for the current source instance and scope revision", () => {
    const key = JSON.stringify(["session", "w", "s"]);
    const old = { summary: { title: "old" } }, confirmed = { summary: { title: "confirmed" } };
    const cache: ScopeCache = {
      objects: new Map([[key, old]]), instance: "daemon-a", version: "7",
      observed: new Map([[key, { revision: 8, at: 1 }]]),
    };
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);

    expect(confirmScopeObject(cache, key, 8, confirmed, "daemon-b")).toBe(false);
    expect(confirmScopeObject(cache, key, 7, confirmed, "daemon-a")).toBe(false);
    expect(confirmScopeObject(cache, key, 8, confirmed, "daemon-a")).toBe(false);
    expect(cache.objects.get(key)).toBe(old);

    cache.observed!.delete(key);
    expect(confirmScopeObject(cache, key, 8, confirmed, "daemon-a")).toBe(true);
    expect(cache.objects.get(key)).toBe(confirmed);
    expect(cache.observed?.get(key)?.revision).toBe(8);
    expect(notifications).toBe(1);
    expect(confirmScopeObject(cache, key, 9, confirmed, "daemon-a")).toBe(true);
    expect(cache.objects.get(key)).toBe(confirmed);
    expect(cache.observed?.get(key)?.revision).toBe(9);
    expect(cache.observed?.get(key)?.at).toBeDefined();
    expect(notifications).toBe(2);
  });

  it("confirms page rows through the shared batch owner without overwriting a newer point read", () => {
    const key = JSON.stringify(["session", "w", "s"]);
    const point = { summary: { title: "point" } }, page = { summary: { title: "page" } };
    const cache: ScopeCache = { objects: new Map(), version: "7" };
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);
    cache.objects = new Map([[key, reconcileScopeObject(cache, key, 8, point, 123)]]);

    const first = confirmScopeReadBatch(cache, [{ key: "query", page: {
      revision: 8, rows: [[key, page]],
    } }])!;
    expect(first[0]).toEqual([point]);
    expect(cache.objects.get(key)).toBe(point);
    expect(cache.observed?.get(key)).toEqual({ revision: 8, at: 123 });
    expect(notifications).toBe(0);

    const newer = { summary: { title: "newer" } };
    confirmScopeReadBatch(cache, [{ key: "query", page: {
      revision: 9, rows: [[key, newer]],
    } }]);
    expect(cache.objects.get(key)).toBe(newer);
    expect(notifications).toBe(1);
  });

  it("reuses a page ETag only while its confirmed objects are still current", () => {
    const key = "page-query", objectKey = JSON.stringify(["session", "w", "s"]);
    const first = { title: "first" }, newer = { title: "newer" };
    const cache: ScopeCache = { objects: new Map(), version: "7" };
    const confirmed = confirmScopeReadBatch(cache, [{ key, page: {
      revision: 8, etag: "page-v8", rows: [[objectKey, first]],
    } }])![0]!;
    expect(confirmed).toEqual([first]);
    expect(reusableScopeRead(cache, key)?.version).toBe("page-v8");

    cache.observed!.set(objectKey, { revision: 9, at: 1 });
    expect(reusableScopeRead(cache, key)).toBeUndefined();
    confirmScopeReadBatch(cache, [{ key, page: {
      revision: 10, etag: "page-v10", rows: [[objectKey, newer]],
    } }])![0]!;
    expect(cache.objects.get(objectKey)).toBe(newer);
    expect(reusableScopeRead(cache, key)?.version).toBe("page-v10");

    cache.objects = new Map();
    expect(reusableScopeRead(cache, key)).toBeUndefined();
    expect(() => confirmScopeReadBatch(cache, [{ key, page: { revision: 9, notModified: true } }])).toThrow("会话页缺少已确认的缓存。");
  });

  it("compares overlapping pages with the rows already staged in the same batch", () => {
    const key = "session", newRow = { title: "new" }, oldRow = { title: "stale" };
    const cache: ScopeCache = { objects: new Map([[key, { title: "previous" }]]), version: "7" };
    const publications: unknown[] = [];
    subscribeScopeCache(cache, () => publications.push(cache.objects.get(key)));

    const pages = confirmScopeReadBatch(cache, [
      { key: "wide", page: { revision: 9, rows: [[key, newRow]], etag: "new" } },
      { key: "narrow", page: { revision: 8, rows: [[key, oldRow]], etag: "old" } },
    ]);

    expect(pages).toEqual([[newRow], [newRow]]);
    expect(publications).toEqual([newRow]);
    expect(cache.observed?.get(key)?.revision).toBe(9);
    expect(reusableScopeRead(cache, "narrow")).toBeUndefined();
  });

  it("publishes a confirmed page batch as one canonical cache update", () => {
    const firstKey = "workspace-a", secondKey = "workspace-b";
    const firstObject = "session-a", secondObject = "session-b";
    const cache: ScopeCache = { objects: new Map(), version: "7" };
    const observed: string[][] = [];
    subscribeScopeCache(cache, () => observed.push([...cache.objects.keys()]));

    const pages = confirmScopeReadBatch(cache, [
      { key: firstKey, page: { revision: 8, etag: "a-v8", rows: [[firstObject, "A"]] } },
      { key: secondKey, page: { revision: 8, etag: "b-v8", rows: [[secondObject, "B"]] } },
    ]);

    expect(observed).toEqual([[firstObject, secondObject]]);
    if (!pages) throw new Error("confirmed page batch was cancelled without a version fence");
    expect(pages).toEqual([["A"], ["B"]]);
    expect(cache.objects).toEqual(new Map([[firstObject, "A"], [secondObject, "B"]]));
    expect(reusableScopeRead(cache, firstKey)?.version).toBe("a-v8");
    expect(reusableScopeRead(cache, secondKey)?.version).toBe("b-v8");
    expect(() => confirmScopeReadBatch(cache, [
      { key: "missing-cache", page: { revision: 9, notModified: true } },
      { key: "would-write", page: { revision: 9, rows: [["partial", "must-not-publish"]] } },
    ])).toThrow("会话页缺少已确认的缓存。");
    expect(observed).toHaveLength(1);
    expect(cache.objects.has("partial")).toBe(false);
    expect(() => confirmScopeReadBatch(cache, [
      { key: "would-write", page: { revision: 9, rows: [["partial", "must-not-publish"]] } },
      { key: firstKey, page: { revision: 9, requestedEtag: "a-v7", etag: "a-v7", notModified: true } },
    ], { version: "7", query: { key: "cursor", nextCursor: "stale" } })).toThrow("会话页缺少已确认的缓存。");
    expect(reusableScopeRead(cache, firstKey)?.version).toBe("a-v8");
    expect(scopeQueryCursor(cache, "cursor")).toBeUndefined();
    expect(observed).toHaveLength(1);
    expect(cache.objects.has("partial")).toBe(false);
  });

  it.each(["another publication", "source retirement"])("keeps a page reply tied to its own confirmation during %s", async change => {
    const cache: ScopeCache = { objects: new Map() };
    let active = true;
    const stop = subscribeScopeCache(cache, () => {
      stop();
      if (change === "source retirement") {
        active = false;
        updateScopeObjects(cache, [], ["object"]);
      } else {
        updateScopeObjects(cache, [["object", "later"]], []);
      }
    });

    const result = await readScopeQuery(cache, {
      prefix: "directory.page", source: () => active, read: async () => "confirmed",
      confirm: value => confirmScopeReadBatch(cache, [{ key: "page", page: {
        revision: 1, rows: [["object", value]],
      } }]),
    });

    if (change === "source retirement") {
      expect(result).toBeNull();
      expect(cache.objects.has("object")).toBe(false);
    } else {
      expect(result).toEqual([["confirmed"]]);
      expect(cache.objects.get("object")).toBe("later");
    }
  });

  it("discards a point refresh when a cache observer retires its source", async () => {
    const cache: ScopeCache = { instance: "first", objects: new Map() };
    const stop = subscribeScopeCache(cache, () => {
      stop();
      identifyScopeCache(cache, "replacement");
    });

    await expect(refreshScopeCell(cache, "ui.receipt", "first",
      async () => "retired receipt", () => true)).resolves.toBeUndefined();
    expect(cache.objects.has("ui.receipt")).toBe(false);
  });

  it("does not admit an earlier point receipt when its panel regains ownership", async () => {
    const cache: ScopeCache = { instance: "first", objects: new Map() };
    let ownsPanel = false;
    const pending = refreshScopeCell(cache, "ui.receipt", "first", async () => "old receipt", () => ownsPanel);
    ownsPanel = true;
    await expect(pending).resolves.toBeUndefined();
    expect(cache.objects.has("ui.receipt")).toBe(false);
  });

  it("does not confirm a page batch after its source version changes", () => {
    const cache: ScopeCache = { objects: new Map(), version: "7" };
    const observed: string[][] = [];
    subscribeScopeCache(cache, () => observed.push([...cache.objects.keys()]));
    const fence = { version: cache.version };
    cache.version = "8";

    const result = confirmScopeReadBatch(cache, [
      { key: "page", page: { revision: 8, etag: "stale", rows: [["object", "stale"]] } },
    ], fence);

    expect(result).toBeNull();
    expect(cache.objects.size).toBe(0);
    expect(observed).toEqual([]);
  });

  it("rejects a page batch older than the confirmed source revision", () => {
    const cache: ScopeCache = { objects: new Map(), version: "8" };
    const observed: string[][] = [];
    subscribeScopeCache(cache, () => observed.push([...cache.objects.keys()]));

    const result = confirmScopeReadBatch(cache, [
      { key: "page", page: { revision: 7, etag: "stale", rows: [["object", "stale"]] } },
    ], { version: "8", minimumRevision: 8 });

    expect(result).toBeNull();
    expect(cache.objects.size).toBe(0);
    expect(observed).toEqual([]);
    expect(reusableScopeRead(cache, "page")).toBeUndefined();
  });

  it("retains confirmed rows across continuation resets until their daemon changes", () => {
    const cache: ScopeCache = { objects: new Map(), instance: "old" };
    const key = "directory.page";
    confirmScopeReadBatch(cache, [{ key, page: {
      revision: 1, etag: "confirmed-page", rows: [["row", "confirmed"]],
    } }]);
    advanceScopeQuery(cache, key, "next");
    expect(scopeQueryCursor(cache, key)).toBe("next");
    expect(reusableScopeRead(cache, key)?.version).toBe("confirmed-page");

    clearScopeQueryState(cache, key);
    expect(scopeQueryCursor(cache, key)).toBeUndefined();
    expect(reusableScopeRead(cache, key)?.version).toBe("confirmed-page");
    expect(confirmScopeReadBatch(cache, [{ key, page: {
      revision: 1, requestedEtag: "confirmed-page", etag: "confirmed-page", notModified: true,
    } }])).toEqual([["confirmed"]]);

    identifyScopeCache(cache, "replacement");
    expect(reusableScopeRead(cache, key)).toBeUndefined();
    expect(cache.objects.has("row")).toBe(false);
  });

  it("publishes a directory page and its next cursor in one cache notification", () => {
    const key = "directory.page", rowKey = "session-row";
    const cache: ScopeCache = {
      objects: new Map(), version: "7", queries: new Map([[key, { cursor: "cursor-1" }]]),
    };
    const observed: Array<[string | null, unknown, string]> = [];
    subscribeScopeCache(cache, () => observed.push([
      scopeQueryCursor(cache, key) ?? null, cache.objects.get(rowKey), scopeQueryRevision(cache, key, key),
    ]));

    const stale = confirmScopeReadBatch(cache, [
      { key: "page:stale", page: { revision: 8, rows: [[rowKey, "stale"]] } },
    ], { version: "7", minimumRevision: 7, query: {
      key, expectedCursor: "expired", nextCursor: "cursor-2",
    } });
    expect(stale).toBeNull();
    expect(cache.objects.has(rowKey)).toBe(false);
    expect(scopeQueryCursor(cache, key)).toBe("cursor-1");
    expect(observed).toEqual([]);

    const confirmed = confirmScopeReadBatch(cache, [
      { key: "page:current", page: { revision: 8, rows: [[rowKey, "confirmed"]] } },
    ], { version: "7", minimumRevision: 7, query: {
      key, expectedCursor: "cursor-1", nextCursor: "cursor-2",
    } });
    expect(confirmed?.[0]).toEqual(["confirmed"]);
    expect(observed).toEqual([["cursor-2", "confirmed", "0:0:1"]]);
  });

  it("clears multiple history windows and their cursors in one source-cache confirmation", () => {
    const cache: ScopeCache = { objects: new Map([
      ['["session-history","s1","rounds","old"]', { id: "old" }],
      ['["session-history","s2","rounds","old"]', { id: "old" }],
      ['["session-history","s3","rounds","keep"]', { id: "keep" }],
    ]) };
    const sessions = ["s1", "s2", "s3"];
    const cursors = sessions.map(session => roundLayerKey(session, "r1"));
    cache.queries = new Map(cursors.map(key => [key, { cursor: "older" }]));
    const reads = sessions.map(session => scopeReadFence(cache, historyPrefix(session)));
    const seen = vi.fn(() => ({
      keys: [...cache.objects.keys()],
      cursors: cursors.map(key => scopeQueryCursor(cache, key)),
    }));
    subscribeScopeCache(cache, seen);

    clearScopeObjects(cache, []);
    expect(seen).not.toHaveBeenCalled();
    expect(reads.map(current => current())).toEqual([true, true, true]);

    clearScopeObjects(cache, [historyPrefix("s1"), historyPrefix("s2")]);

    expect(seen).toHaveBeenCalledTimes(1);
    expect(seen.mock.results[0]?.value).toEqual({
      keys: ['["session-history","s3","rounds","keep"]'],
      cursors: [undefined, undefined, "older"],
    });
    expect(reads.map(current => current())).toEqual([false, false, true]);
  });

  it("reconciles watched membership without deleting keys retained by another view", () => {
    const shared = "shared", removed = "removed", added = "added";
    const cache: ScopeCache = { objects: new Map([[shared, "old"], [removed, "old"]]) };
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);
    const first = scopeView(cache, "first", { objects: cache.objects, version: "4" });
    const second = scopeView(cache, "second", { objects: new Map([[shared, "old"]]), version: "4" });

    confirmScopeView(cache, first, new Map([[shared, "new"], [added, "added"]]), "5");

    expect(first.keys).toEqual(new Set([shared, added]));
    expect(first.version).toBe("5");
    expect(second.keys).toEqual(new Set([shared]));
    expect(scopeViewObjects(cache, first).get(shared)).toBe("new");
    expect(cache.objects).toEqual(new Map([[shared, "new"], [added, "added"]]));
    expect(notifications).toBe(1);

    confirmScopeView(cache, first, new Map([[added, "added"]]), "6");
    expect(first.keys.has(shared)).toBe(false);
    expect(scopeViewObjects(cache, second).get(shared)).toBe("new");
    expect(notifications).toBe(2);
    confirmScopeView(cache, first, new Map([[added, "added"]]), "6");
    expect(notifications).toBe(2);
    expect(confirmScopeReadBatch(cache, [{ key: "directory.page", page: { revision: 7, rows: [[shared, "finite"]] } }]))
      .toEqual([["finite"]]);
    expect(scopeViewObjects(cache, second).get(shared)).toBe("finite");
    expect(first.keys).toEqual(new Set([added]));
    expect(first.version).toBe("6");
  });

  it("applies watched membership and row values against the same confirmed revision", () => {
    const cache: ScopeCache = { objects: new Map() };
    const view = scopeView(cache, "directory");
    confirmScopeView(cache, view, new Map([["missing", "old"], ["present", "old"]]), "5");
    confirmScopeObject(cache, "missing", 9, "newer");
    confirmScopeObject(cache, "present", 9, "newer");

    confirmScopeView(cache, view, new Map([["present", "older"]]), "7");
    expect(scopeViewObjects(cache, view)).toEqual(new Map([["present", "newer"], ["missing", "newer"]]));
    expect(view.keys).toEqual(new Set(["present", "missing"]));

    confirmScopeView(cache, view, new Map([["present", "watched"]]), "9");
    expect(cache.objects).toEqual(new Map([["present", "watched"]]));
    expect(view.keys).toEqual(new Set(["present"]));
  });

  it("publishes watched page objects, version and continuation together", () => {
    const cache: ScopeCache = { objects: new Map() };
    const view = scopeView(cache, "directory");
    const query = { key: "directory.page", prefix: "directory.page", objectKey: '["page"]' };
    const seen: Array<[string | undefined, string | null, unknown]> = [];
    subscribeScopeCache(cache, () => seen.push([
      cache.version, scopeQueryCursor(cache, query.key) ?? null, cache.objects.get(query.objectKey),
    ]));

    confirmScopeView(cache, view, new Map<string, unknown>([[query.objectKey, "cursor-1"], ["session-1", { id: "one" }]]), "1", query);
    expect(seen).toEqual([["1", "cursor-1", "cursor-1"]]);
    const revision = scopeQueryRevision(cache, query.key, query.prefix);
    expect(revision).toBe("0:0:1");

    confirmScopeView(cache, view, new Map<string, unknown>([[query.objectKey, null], ["session-1", { id: "one" }]]), "2", query);
    expect(seen).toEqual([["1", "cursor-1", "cursor-1"], ["2", null, null]]);
    expect(scopeQueryRevision(cache, query.key, query.prefix)).not.toBe(revision);

    (cache.queries ??= new Map()).set(query.key, { ...cache.queries?.get(query.key), cursor: "load-more-cursor" });
    confirmScopeView(cache, view, new Map<string, unknown>([[query.objectKey, "cursor-1"]]), "3", {
      ...query, expectedCursor: "cursor-0",
    });
    expect(scopeQueryCursor(cache, query.key)).toBe("load-more-cursor");
  });

  it("shares confirmed page rows without taking over the watched membership or base", () => {
    const retained = "[\"session\",\"w\",\"retained\"]";
    const newer = "[\"session\",\"w\",\"newer\"]";
    const cache: ScopeCache = {
      version: "7",
      objects: new Map([[retained, { title: "old" }], [newer, { title: "point-confirmed" }]]),
      observed: new Map([[newer, { revision: 9, at: 10 }]]),
    };
    const view = scopeView(cache, "sessions:w", { objects: new Map([
      [retained, cache.objects.get(retained)], ["layout", { rows: [retained] }],
    ]), version: "7" });
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);

    expect(confirmScopeReadBatch(cache, [{ key: "directory.page", page: { revision: 8, rows: [
      [retained, { title: "read-confirmed" }], [newer, { title: "stale-read" }],
    ] } }], { version: "7", minimumRevision: 7 }))
      .toEqual([[{ title: "read-confirmed" }, { title: "point-confirmed" }]]);

    expect(cache.objects.get(retained)).toEqual({ title: "read-confirmed" });
    expect(cache.objects.get(newer)).toEqual({ title: "point-confirmed" });
    expect(cache.objects.has("layout")).toBe(false);
    expect(cache.objects.get(view.objectKey("layout"))).toEqual({ rows: [retained] });
    expect(view.keys).toEqual(new Set([retained]));
    expect(view.version).toBe("7");
    expect(notifications).toBe(1);

    expect(confirmScopeReadBatch(cache, [{ key: "directory.page", page: { revision: 6, rows: [
      [retained, { title: "outdated" }],
    ] } }], { version: "7", minimumRevision: 7 })).toBeNull();
    expect(scopeViewObjects(cache, view).get("layout")).toEqual({ rows: [retained] });
    expect(notifications).toBe(1);
  });

  it("keeps scope-owned metadata isolated between watched scopes", () => {
    const cache: ScopeCache = { objects: new Map() };
    const drafts = scopeView(cache, "session.drafts", undefined, ["layout", "error", "drafts"]);
    const preview = scopeView(cache, "session.previewAnnotations.get", undefined, ["layout", "error", "review"]);
    const hubStatus = scopeView(cache, "hub-status", undefined, ["layout", "error", "status"]);
    const gitStatus = scopeView(cache, "git-status", undefined, ["layout", "error", "status"]);

    confirmScopeView(cache, drafts, new Map([
      ["drafts", [{ id: "d1" }]],
      ["layout", { "": ["drafts"] }],
    ]), "1");
    confirmScopeView(cache, preview, new Map([
      ["review", { id: "review-1" }],
      ["layout", { annotations: ["review-row"] }],
      ["review-row", { id: "annotation-1" }],
    ]), "1");
    confirmScopeView(cache, hubStatus, new Map([["status", { state: "connected" }]]), "1");
    confirmScopeView(cache, gitStatus, new Map([
      ["status", { changes: [{ path: "file.txt" }] }],
      ["layout", { changes: ["change-row"] }],
      ["change-row", { path: "file.txt" }],
    ]), "1");

    expect(scopeViewObjects(cache, drafts).get("layout")).toEqual({ "": ["drafts"] });
    expect(scopeViewObjects(cache, preview).get("layout")).toEqual({ annotations: ["review-row"] });
    expect(scopeViewObjects(cache, hubStatus).get("status")).toEqual({ state: "connected" });
    expect(scopeViewObjects(cache, gitStatus).get("status")).toEqual({ changes: [{ path: "file.txt" }] });
    expect(cache.objects.has("layout")).toBe(false);
    expect(cache.objects.has("status")).toBe(false);
    expect(cache.objects.get(gitStatus.objectKey("status"))).toEqual({ changes: [{ path: "file.txt" }] });
    confirmScopeView(cache, gitStatus, new Map(), "2");
    expect(cache.objects.has(gitStatus.objectKey("status"))).toBe(false);
    expect(scopeViewObjects(cache, hubStatus).get("status")).toEqual({ state: "connected" });
  });

  it("notifies canonical readers when a replaced daemon invalidates its objects", () => {
    const cache: ScopeCache = {
      objects: new Map([["history", { rounds: ["old"] }]]), instance: "daemon-a", version: "4",
    };
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);

    expect(identifyScopeCache(cache, "daemon-b")).toBe(true);
    expect(cache.objects).toEqual(new Map());
    expect(notifications).toBe(1);
    expect(identifyScopeCache(cache, "daemon-b")).toBe(false);
    expect(notifications).toBe(1);
  });

  it("invalidates only the replaced source's linked canonical cache", () => {
    const firstSource = {}, secondSource = {};
    const firstLocal: ScopeCache = {
      objects: new Map([["session", { title: "first" }]]), instance: "first-daemon", version: "4",
      queries: new Map([["directory", { cursor: "first-cursor" }]]),
    };
    const secondLocal: ScopeCache = {
      objects: new Map([["session", { title: "second" }]]), instance: "second-daemon", version: "9",
      queries: new Map([["directory", { cursor: "second-cursor" }]]),
    };
    const first = linkScopeCache(firstSource, firstLocal);
    const second = linkScopeCache(secondSource, secondLocal);
    let firstNotifications = 0, secondNotifications = 0;
    subscribeScopeCache(first, () => firstNotifications++);
    subscribeScopeCache(second, () => secondNotifications++);

    expect(sourceScopeCache(firstSource)).toBe(first);
    expect(sourceScopeCache(secondSource)).toBe(second);
    expect(first).not.toBe(second);
    expect(identifyScopeCache(firstLocal, "restarted-first-daemon")).toBe(true);

    expect(firstLocal.objects).toEqual(new Map());
    expect(scopeQueryCursor(firstLocal, "directory")).toBeUndefined();
    expect(firstNotifications).toBe(1);
    expect(secondLocal.objects.get("session")).toEqual({ title: "second" });
    expect(scopeQueryCursor(secondLocal, "directory")).toBe("second-cursor");
    expect(secondNotifications).toBe(0);
  });

  it("does not seed confirmed objects or continuations from an older daemon instance", () => {
    const source = {};
    const previous: ScopeCache = {
      objects: new Map([["old-session", { title: "removed" }]]),
      instance: "before-restart",
      version: "18",
      queries: new Map([["directory.page", { cursor: "expired-cursor" }]]),
    };
    identifySourceScopeCache(source, "after-restart");
    const current = linkScopeCache(source, previous);
    expect(current.instance).toBe("after-restart");
    expect(current).not.toBe(previous);
    expect(linkScopeCache(source, previous)).toBe(current);
    expect(current.objects.size).toBe(0);
    expect(current.version).toBeUndefined();
    expect(scopeQueryCursor(current, "directory.page")).toBeUndefined();
  });

  it("does not restore deleted rows or continuations from an older revision of the same daemon", () => {
    const source = {};
    const current = sourceScopeCache(source);
    identifyScopeCache(current, "daemon");
    const view = scopeView(current, "directory");
    const query = { key: "directory.page", prefix: "directory.page", objectKey: "page" };
    confirmScopeView(current, view, new Map([["session", "original"]]), "3", query);
    confirmScopeView(current, view, new Map(), "4", query);
    const previous: ScopeCache = {
      objects: new Map([["session", "original"]]), instance: "daemon", version: "3",
      queries: new Map([["directory.page", { cursor: "old-cursor" }]]),
    };

    linkScopeCache(source, previous);
    expect(current.objects.has("session")).toBe(false);
    expect(scopeQueryCursor(current, "directory.page")).toBeUndefined();
    expect(current.version).toBe("4");
  });

  it("copies confirmed recovery facts without sharing their mutable indexes", () => {
    const source = {};
    const cache = sourceScopeCache(source);
    const seed: ScopeCache = { objects: new Map(), instance: "daemon" };
    const directory = scopeView(seed, "directory");
    confirmScopeView(seed, directory, new Map([["session", "original"]]), "3");
    confirmScopeObject(seed, "session", 4, "confirmed");
    confirmScopeReadBatch(seed, [{ key: "page", page: {
      revision: 4, etag: "page-4", rows: [["session", "confirmed"]],
    } }]);

    linkScopeCache(source, seed);
    const current = scopeView(cache, "directory");
    confirmScopeView(seed, directory, new Map(), "5");
    confirmScopeReadBatch(seed, [{ key: "page", page: { revision: 5, etag: "page-5" } }]);
    identifyScopeCache(seed, "restarted");

    expect(current.version).toBe("3");
    expect(scopeViewObjects(cache, current).get("session")).toBe("confirmed");
    expect(cache.observed?.get("session")?.revision).toBe(4);
    expect(reusableScopeRead(cache, "page")?.version).toBe("page-4");
  });

  it("keeps observers and in-flight reads with their source while adopting recovery facts", async () => {
    const source = {};
    const current = sourceScopeCache(source);
    const seed: ScopeCache = { objects: new Map([["history", "confirmed"]]) };
    identifyScopeCache(current, "daemon");
    seed.instance = "daemon";
    const accepted = scopeReadFence(current, "history");
    const retired = scopeReadFence(seed, "history");
    invalidateScopeReads(seed, "history");
    let notifyOld = 0;
    let notifyCurrent = 0;
    const stop = subscribeScopeCache(seed, () => notifyOld++);
    subscribeScopeCache(current, () => notifyCurrent++);
    let release: () => void = () => {};
    const oldRead = serializeScopeRead(seed, () => new Promise<void>(resolve => { release = resolve; }));
    await Promise.resolve();
    linkScopeCache(source, seed);
    stop();
    try {
      expect(current.objects.get("history")).toBe("confirmed");
      expect(accepted()).toBe(true);
      expect(retired()).toBe(false);
      expect(current.readQueue).toBeUndefined();
      expect(await serializeScopeRead(current, async () => "ready")).toBe("ready");
      confirmScopeObject(current, "history", 1, "current");
      expect(notifyCurrent).toBe(1);
      expect(notifyOld).toBe(0);
    } finally {
      release();
      await oldRead;
    }
  });

  it("keeps the local narrative out of resumed directory membership and merged seeds", () => {
    const client = {} as Client;
    const cache = sourceScopeCache(client);
    updateTimelineNarrative(sourceScopeCache(client), "s1", () => ({ items: [{ type: "assistantMessage", id: "history", text: "shown in the session" }] }));
    const key = sessionObject("w1", "s1");
    confirmScopeObject(cache, key, 1, { title: "directory row" });
    const view = scopeView(cache, "directory", cache);
    expect([...scopeViewObjects(cache, view).keys()]).toEqual([key]);
    confirmScopeView(cache, view, new Map(), "2");
    expect(timelineNarrative(client, "s1").items[0]?.id).toBe("history");

    const other = {} as Client;
    sourceScopeCache(other);
    linkScopeCache(other, cache);
    expect(timelineNarrative(other, "s1").items).toEqual([]);
  });

  it("keeps history selection stable across live text and publishes a cursor-only clear", () => {
    const client = {} as Client;
    const cache = sourceScopeCache(client);
    const updateText = (text: string) =>
      updateTimelineNarrative(sourceScopeCache(client), "s1", () => ({ items: [{ type: "assistantMessage", id: "history", text }] }));
    updateText("one");
    const first = historyFor(client, "s1");
    updateText("two");
    expect(historyFor(client, "s1")).toBe(first);
    expect(timelineNarrative(client, "s1").items[0]).toMatchObject({ text: "two" });

    advanceScopeQuery(cache, '["session-history","s2","window",""]', "earlier");
    expect(historyFor(client, "s2").before).toBe("earlier");
    const observed = vi.fn(() => historyFor(client, "s2").before);
    const stop = subscribeScopeCache(cache, observed);
    clearHistory(client, ["s2"]);
    stop();
    expect(observed).toHaveBeenCalledTimes(1);
    expect(observed).toHaveReturnedWith(undefined);
  });

  it("filters recovery hints without mutating the shared query snapshot", () => {
    const objects = new Map([
      ["ok", { version: "a".repeat(64) }],
      ["invalid", { version: "legacy" }],
      ["x".repeat(901), { version: "b".repeat(64) }],
    ]);

    const recovery = cachedRecovery(objects);

    expect(recovery.known).toEqual({ ok: "a".repeat(64) });
    expect([...recovery.rows()]).toEqual([["ok", objects.get("ok")]]);
    expect([...objects.keys()]).toEqual(["ok", "invalid", "x".repeat(901)]);
  });

  it("routes history object mutations through the canonical cache owner", () => {
    const observed = { revision: 4, at: 12 };
    const cache: ScopeCache = {
      objects: new Map<string, unknown>([["kept", 1], ["removed", 2]]),
      observed: new Map([["kept", observed], ["removed", observed]]),
    };
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);

    updateScopeObjects(cache, [["history", { rounds: [] }]], []);
    expect(cache.objects).toEqual(new Map<string, unknown>([["kept", 1], ["removed", 2], ["history", { rounds: [] }]]));
    expect(updateScopeObjects(cache, [], ["removed", "missing"])).toBe(true);
    expect(updateScopeObjects(cache, [], ["missing"])).toBe(false);
    expect(cache.objects).toEqual(new Map<string, unknown>([["kept", 1], ["history", { rounds: [] }]]));
    expect(cache.observed).toEqual(new Map([["kept", observed]]));
    expect(notifications).toBe(2);
    const objects = cache.objects;
    expect(updateScopeObjects(cache, [["kept", 1]], [])).toBe(false);
    expect(cache.objects).toBe(objects);
    expect(notifications).toBe(2);
    expect(updateScopeObjects(cache, [["kept", 1]], [], { key: "history", nextCursor: "earlier" })).toBe(false);
    expect(cache.objects).toBe(objects);
    expect(scopeQueryCursor(cache, "history")).toBe("earlier");
    expect(notifications).toBe(3);
    expect(confirmScopeObject(cache, "removed", observed.revision, 3)).toBe(true);
    expect(cache.objects.get("removed")).toBe(3);
  });

  it("reuses the canonical rows for unchanged watch and finite confirmations", () => {
    const value = { counted: true };
    const watchRows = new Map([["known", value]]);
    const cache: ScopeCache = { objects: new Map() };
    const view = scopeView(cache, "directory");
    confirmScopeView(cache, view, watchRows, "1");
    const original = cache.objects;
    const copied = vi.spyOn(original, Symbol.iterator);

    confirmScopeView(cache, view, watchRows, "2");
    confirmScopeReadBatch(cache, [{ key: "page", page: { revision: 2, rows: [["known", value]] } }]);

    expect(cache.objects).toBe(original);
    expect(copied).not.toHaveBeenCalled();
  });

  it("serializes source reads on the canonical owner and continues after a failed read", async () => {
    const cache: ScopeCache = { objects: new Map() };
    const order: string[] = [];
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const first = serializeScopeRead(cache, async () => {
      order.push("first:start");
      await gate;
      order.push("first:end");
      throw new Error("first read failed");
    });
    const second = serializeScopeRead(cache, async () => {
      order.push("second");
      return "confirmed";
    });

    await Promise.resolve();
    expect(order).toEqual(["first:start"]);
    release();
    await expect(first).rejects.toThrow("first read failed");
    await expect(second).resolves.toBe("confirmed");
    await expect(cache.readQueue).resolves.toBeUndefined();
    expect(order).toEqual(["first:start", "first:end", "second"]);
  });

  it("keeps a newer watch value or clear when a trunk point read returns late", () => {
    const old = { text: "old" }, late = { text: "late-read" }, live = { text: "live" };
    const cache: ScopeCache = { objects: new Map([["trunk", old]]) };
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);
    const before = cache.objects;

    updateScopeObjects(cache, [["trunk", live]], []);
    const confirmed = confirmScopeReadBatch(cache, [{ key: "point-read", page: {
      revision: 0, rows: [["trunk", late]], before,
    } }])![0]!;

    expect(confirmed).toEqual([live]);
    expect(cache.objects.get("trunk")).toBe(live);
    expect(notifications).toBe(1);

    const beforeClear = cache.objects;
    updateScopeObjects(cache, [], ["trunk"]);
    const afterClear = confirmScopeReadBatch(cache, [{ key: "point-read", page: {
      revision: 0, rows: [["trunk", late]], before: beforeClear,
    } }])![0]!;
    expect(afterClear).toEqual([]);
    expect(cache.objects.has("trunk")).toBe(false);
    expect(notifications).toBe(2);
  });

  it("keeps a newer confirmed blob and refuses to restore a cleared blob after a late stream read", async () => {
    const releases: ((rows: { id: string; value: unknown }[]) => void)[] = [];
    const client = { stream: async () => new Promise<{ id: string; value: unknown }[]>(resolve => releases.push(resolve)) } as unknown as Client;
    const older = { id: "blob-1", value: { text: "old" } };
    const live = { id: "blob-1", value: { text: "live" } };
    const blobKey = JSON.stringify(["session-history", "s1", "blobs", "blob-1"]);
    const cache = sourceScopeCache(client);
    const otherKey = JSON.stringify(["session-history", "s2", "blobs", "blob-1"]);
    updateScopeObjects(cache, [[blobKey, older], [otherKey, older]], []);
    const pending = readBlobObjects(client, "s1", [{ id: "blob-1", bytes: 1, at: "0:0:1" }], () => true);
    await Promise.resolve();
    updateScopeObjects(cache, [[blobKey, live]], []);
    releases.shift()!([{ id: "blob-1", value: { text: "late" } }]);

    await expect(pending).resolves.toEqual([live]);
    expect(historyFor(client, "s1").blob("blob-1")).toBe(live);

    const inserted = readBlobObjects(client, "s1", [{ id: "blob-2", bytes: 1, at: "0:0:1" }], () => true);
    const secondKey = JSON.stringify(["session-history", "s1", "blobs", "blob-2"]);
    const fresh = { id: "blob-2", value: { text: "fresh" } };
    await Promise.resolve();
    updateScopeObjects(cache, [[secondKey, fresh]], []);
    releases.shift()!([{ id: "blob-2", value: { text: "late insert" } }]);
    await expect(inserted).resolves.toEqual([fresh]);

    const pendingAfterClear = readBlobObjects(client, "s1", [{ id: "blob-1", bytes: 1, at: "0:0:1" }], () => true);
    await Promise.resolve();
    clearHistory(client, ["s1"]);
    releases.shift()!([{ id: "blob-1", value: { text: "late-after-clear" } }]);
    await expect(pendingAfterClear).resolves.toBeNull();
    expect(historyFor(client, "s1").blob("blob-1")).toBeUndefined();
    expect(historyFor(client, "s2").blob("blob-1")).toBe(older);
  });

  it("retains current rounds on older pages and removes only the replaced session's rounds", () => {
    const client = {} as Client;
    const cache = sourceScopeCache(client);
    const current = { roundId: "current", startedAtMs: 5, endedAtMs: 9, trunkCount: 2, outcome: "completed" as const };
    const earlier = { ...current, roundId: "earlier", startedAtMs: 1, endedAtMs: 4 };
    const oldest = { ...earlier, roundId: "oldest", startedAtMs: 0 };
    confirmHistorySnapshot(cache, "s1", { items: [], rounds: [current], historyWindowed: true, historyBefore: "page-1" });
    confirmHistorySnapshot(cache, "s2", { items: [], rounds: [current] });
    confirmHistorySnapshot(cache, "s1", {
      items: [], rounds: [{ ...current, trunkCount: 1 }, earlier, oldest], historyWindowed: true,
    }, "page-1");
    expect(historyFor(client, "s1").rounds).toEqual([oldest, earlier, current]);

    confirmHistorySnapshot(cache, "s1", { items: [], rounds: [{ ...current, endedAtMs: 7 }], historyWindowed: true });
    expect(historyFor(client, "s1").rounds.at(-1)).toBe(current);
    confirmHistorySnapshot(cache, "s1", { items: [], rounds: [earlier] });
    expect(historyFor(client, "s1").rounds).toEqual([earlier]);
    expect(historyFor(client, "s2").rounds).toEqual([current]);
  });

  it.each(["same query", "another query", "seeded query", "completed query"])("fences in-flight pages when confirming %s", async change => {
    const owner = {};
    const cache = sourceScopeCache(owner);
    const prefix = historyPrefix("session-1");
    const key = roundLayerKey("session-1", "round-1");
    if (change === "completed query") {
      confirmScopeReadBatch(cache, [], { version: undefined, query: { key, nextCursor: null } });
    }
    let release!: (value: { round: string }) => void;
    const response = new Promise<{ round: string }>(resolve => { release = resolve; });
    const accepted: string[] = [];
    const pending = readScopeQuery(cache, {
      prefix, source: () => true, read: () => response,
      keyOf: value => value.round === "round-1" ? key : null,
      confirm: value => accepted.push(value.round),
    });

    await Promise.resolve();
    if (change === "seeded query" || change === "completed query") {
      const seed: ScopeCache = { objects: new Map(), queries: new Map([[key, { cursor: "cached" }]]) };
      linkScopeCache(owner, seed);
      expect(scopeQueryCursor(cache, key)).toBe(change === "seeded query" ? "cached" : undefined);
    } else {
      const otherKey = roundLayerKey("session-1", "round-2");
      advanceScopeQuery(cache, change === "same query" ? key : otherKey);
    }
    release({ round: "round-1" });
    await pending;
    expect(accepted).toEqual(change === "another query" || change === "completed query" ? ["round-1"] : []);
  });

  it.each([undefined, '["session-history",'])("rejects an in-flight page after query reset %s", async (cleared) => {
    const cache: ScopeCache = { objects: new Map() };
    const prefix = historyPrefix("session-1");
    const key = roundLayerKey("session-1", "round-1");
    let release!: (value: { round: string }) => void;
    const response = new Promise<{ round: string }>(resolve => { release = resolve; });
    const accepted: string[] = [];
    const pending = readScopeQuery(cache, {
      prefix, source: () => true, read: () => response,
      keyOf: value => value.round === "round-1" ? key : null,
      confirm: value => accepted.push(value.round),
    });

    await Promise.resolve();
    clearScopeQueryState(cache, cleared);
    release({ round: "round-1" });
    await pending;
    expect(accepted).toEqual([]);
  });

  it("keeps historical paging cursors in the shared cache owner", () => {
    const client = {} as Client, sessionId = "session-1", roundId = "round-1";
    const cache = sourceScopeCache(client), pageKey = roundLayerKey(sessionId, roundId);
    const round = { roundId, startedAtMs: 1, endedAtMs: 2, outcome: "completed" };
    cache.version = "19";
    const observed: [string | undefined, unknown][] = [];
    const stop = subscribeScopeCache(cache, () => observed.push([
      scopeQueryCursor(cache, pageKey), historyFor(client, sessionId).layers[roundId]?.trunks,
    ]));
    confirmRoundPage(client, sessionId, { round, trunks: [{ index: 0 }], nextCursor: "cursor-1" } as never);
    confirmRoundPage(client, sessionId, { round, trunks: [{ index: 9 }] } as never, { cursor: "stale" });
    stop();

    expect(cache.version).toBe("19");
    expect(observed).toEqual([["cursor-1", [{ index: 0 }]]]);
    expect(historyFor(client, sessionId).layers[roundId]?.nextCursor).toBe("cursor-1");
    expect(scopeQueryCursor(sourceScopeCache(client), pageKey)).toBe("cursor-1");
    const prefix = historyPrefix("session-1");
    const revision = scopeQueryRevision(sourceScopeCache(client), pageKey, prefix);
    expect(revision).toBe("0:0:1");
    const storedLayer = [...sourceScopeCache(client).objects.entries()]
      .find(([key]) => key.includes('"layers"'))?.[1];
    expect(storedLayer).not.toHaveProperty("nextCursor");
    clearHistory(client, [sessionId]);
    expect(historyFor(client, sessionId).layers[roundId]?.nextCursor).toBeUndefined();
    expect(scopeQueryCursor(sourceScopeCache(client), pageKey)).toBeUndefined();
    expect(scopeQueryRevision(sourceScopeCache(client), pageKey, prefix)).toBe("0:1:0");
    const otherPrefix = historyPrefix("session-2");
    expect(scopeQueryRevision(sourceScopeCache(client), pageKey, otherPrefix)).toBe("0:0:0");
  });

  it("does not install latest-round rows or a cursor from a superseded daemon", () => {
    const owner = {} as Client, sessionId = "s1";
    const round = { roundId: "r1", startedAtMs: 1, endedAtMs: 2, trunkCount: 1, outcome: "completed" as const };
    identifySourceScopeCache(owner, "current-daemon");

    confirmRoundPage(owner, sessionId, { round, trunks: [], nextCursor: "stale-cursor" }, { instance: "old-daemon" });
    expect(historyFor(owner, sessionId).rounds).toEqual([]);
    expect(historyFor(owner, sessionId).layers).toEqual({});

    confirmRoundPage(owner, sessionId, { round, trunks: [], nextCursor: "current-cursor" }, { instance: "current-daemon" });
    expect(historyFor(owner, sessionId).rounds).toEqual([round]);
    expect(historyFor(owner, sessionId).layers.r1?.nextCursor).toBe("current-cursor");
  });

  it("fills a selected round from its cached cursor and skips complete rounds", async () => {
    const sessionId = "s1", roundId = "round-1";
    const round = { roundId, startedAtMs: 1, endedAtMs: 2, outcome: "completed" };
    const readScope = vi.fn().mockResolvedValue({ round, trunks: [{ index: 0 }], nextCursor: null });
    const client = { readScope } as unknown as Client;
    confirmRoundPage(client, sessionId, { round, trunks: [{ index: 1 }], nextCursor: "next" } as never);
    await loadRoundTrunks(client, sessionId, roundId, () => true);
    const history = historyFor(client, sessionId);
    const layer = history.layers[roundId];
    expect(layer?.trunks).toEqual([{ index: 0 }, { index: 1 }]);
    expect(layer?.nextCursor).toBeUndefined();
    expect(readScope).toHaveBeenCalledExactlyOnceWith("round.trunk.list", { sessionId, roundId, cursor: "next", limit: 100 });
    await loadRoundTrunks(client, sessionId, roundId, () => true);
    expect(historyFor(client, sessionId)).toBe(history);
    expect(readScope).toHaveBeenCalledTimes(1);

    await loadRoundTrunks(client, "other-session", roundId, () => false);
    expect(historyFor(client, "other-session").layers[roundId]).toBeUndefined();
    expect(readScope).toHaveBeenCalledTimes(1);
  });

  it("does not treat an unconfirmed round page as complete history", async () => {
    const sessionId = "s1", roundId = "wanted";
    const wrong = { round: { roundId: "another", startedAtMs: 1, endedAtMs: 2, outcome: "completed" }, trunks: [] };
    const readScope = vi.fn().mockResolvedValue(wrong);
    const client = { readScope } as unknown as Client;

    await expect(loadRoundTrunks(client, sessionId, roundId, () => true)).rejects.toThrow("轮次记录正在变化，请重试。");
    expect(historyFor(client, sessionId).layers).toEqual({});
    expect(readScope).toHaveBeenCalledTimes(1);
  });

  it("rejects a repeated cached round cursor before fetching it again", async () => {
    const sessionId = "s1", roundId = "round-1";
    const round = { roundId, startedAtMs: 1, endedAtMs: 2, outcome: "completed" };
    const readScope = vi.fn().mockResolvedValue({ round, trunks: [{ index: 0 }], nextCursor: "next" });
    const client = { readScope } as unknown as Client;
    confirmRoundPage(client, sessionId, { round, trunks: [{ index: 1 }], nextCursor: "next" } as never);
    await expect(loadRoundTrunks(client, sessionId, roundId, () => true)).rejects.toThrow("会话分页游标未推进。");
    expect(readScope).toHaveBeenCalledExactlyOnceWith("round.trunk.list", { sessionId, roundId, cursor: "next", limit: 100 });
  });

  it("publishes a confirmed history cursor and its object rows together", () => {
    const cache: ScopeCache = { objects: new Map() };
    const key = roundLayerKey("session-1", "round-1");
    let notifications = 0;
    subscribeScopeCache(cache, () => notifications++);
    expect(confirmScopeReadBatch(cache, [{ key, page: { revision: 0, rows: [["round-1", { trunks: [1] }]] } }], {
      version: undefined, query: { key, nextCursor: "next" },
    })).not.toBeNull();
    expect(scopeQueryCursor(cache, key)).toBe("next");
    expect(cache.objects.get("round-1")).toEqual({ trunks: [1] });
    expect(notifications).toBe(1);

    expect(confirmScopeReadBatch(cache, [{ key, page: { revision: 0, rows: [["round-1", { trunks: [2] }]] } }], {
      version: undefined, query: { key, expectedCursor: "stale", nextCursor: "ignored" },
    })).toBeNull();
    expect(scopeQueryCursor(cache, key)).toBe("next");
    expect(cache.objects.get("round-1")).toEqual({ trunks: [1] });
    expect(notifications).toBe(1);
  });

  it("replaces a whole row only against the immediately preceding version", () => {
    const key = JSON.stringify(["session", "w", "s"]);
    const value = { summary: { workspaceId: "w", id: "s", title: "after" }, etag: "new", active: true };
    const update = { version: "7", baseVersion: "6", reset: false, complete: true,
      ops: [{ op: "put" as const, key, value }] };
    expect(() => confirmSyncBase(update, true, "6", true)).toThrow("last applied version");
    expect(() => confirmSyncBase({ ...update, baseVersion: "5" }, false, "6", true)).toThrow("last applied version");
    confirmSyncBase(update, false, "6", true);
    const objects = new Map<string, unknown>([[key, { etag: "old", obsolete: true }]]);
    applySyncPart(objects, update);
    expect(objects.get(key)).toEqual(value);
  });
});

// Crypto still completes on real IO turns when an individual case controls its timers.
const settle = () => yieldToIO(0);

function localProof(
  proof = TEST_PEER_SECRET,
  expiresAt = Math.ceil(Date.now() / 1000) + 30,
): LocalServerProof {
  return {
    proof,
    challenge: "c".repeat(64),
    pid: 42,
    machineId: "m_local",
    fingerprint: "FP-LOCAL",
    expiresAt,
  };
}

const localIdentity: FakePeerOptions["identity"] = {
  machineId: "m_local",
  fingerprint: "FP-LOCAL",
  machineName: "本机",
  transport: "loopback",
  rtcSupported: false,
};

async function waitFor(test: () => boolean, turns = 200): Promise<void> {
  for (let turn = 0; turn < turns; turn += 1) {
    if (test()) return;
    await settle();
  }
  throw new Error("condition did not settle");
}

async function connected(options: Partial<ClientOptions> = {}, features?: string[]): Promise<{
  client: Client;
  socket: FakeSocket;
  queue: ReturnType<typeof socketQueue>;
}> {
  const proof = localProof();
  const queue = socketQueue({ secret: proof.proof, identity: { ...localIdentity, ...(features ? { features } : {}) } });
  const client = new Client({
    ...options,
    url: options.url ?? "ws://127.0.0.1:42123/ws",
    localServerProof: options.localServerProof ?? proof,
    socketFactory: options.socketFactory ?? queue.factory,
    rtcEnabled: options.rtcEnabled ?? false,
    backoffMs: options.backoffMs ?? (() => 0),
  });
  client.connect();
  const socket = queue.latest();
  socket.open();
  await waitFor(() => socket.sent.some((message) => message.type === "hello"));
  socket.acceptHandshake();
  await waitFor(() => client.connectionState === "ready");
  return { client, socket, queue };
}

afterEach(() => vi.unstubAllGlobals());

describe("the logical peer connection", () => {
  it("ends admission waits when authentication finishes, a deadline expires, or the client closes", async () => {
    const { client: admitted } = await connected();
    await expect(waitForReady(admitted, 1_000, "preview timeout", "preview closed")).resolves.toBeUndefined();
    admitted.close();
    await expect(waitForReady(admitted, 1_000, "preview timeout", "preview closed")).rejects.toThrow("preview closed");

    const client = new Client({ url: "ws://127.0.0.1:42123/ws" });
    const observe = client.onStateChange.bind(client);
    const removed = vi.fn();
    vi.spyOn(client, "onStateChange").mockImplementation(listener => {
      const stop = observe(listener);
      return () => { stop(); removed(); };
    });
    await expect(waitForReady(client, 1, "preview timeout", "preview closed")).rejects.toThrow("preview timeout");
    const refused = expect(waitForReady(client, 1_000, "invite timeout", "invite closed")).rejects.toThrow("invite closed");
    client.close();
    await refused;
    expect(removed).toHaveBeenCalledTimes(2);
  });

  it("requires the out-of-band loopback PSK and verifies encrypted identity", async () => {
    const proof = localProof();
    const queue = socketQueue({ secret: proof.proof, identity: localIdentity });
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: proof,
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");

    expect(client.identity).toMatchObject({
      machineId: "m_local",
      fingerprint: "FP-LOCAL",
      webProtocol: WEB_PROTOCOL_VERSION,
    });
    const types = queue.latest().sent.map((message) => message.type);
    expect(types.filter(type => type !== "hello")).toEqual(["protocol.identity"]);
    client.close();
  });

  it("shares one scope snapshot and retains the last complete objects until the last observer releases", async () => {
    const { client, socket } = await connected();
    const left = client.watchScope("devices");
    const lost = vi.fn();
    const right = client.watchScope("devices", { onError: lost });
    const first = vi.fn();
    const second = vi.fn();
    const stopFirst = left.subscribe(first);
    const stopSecond = right.subscribe(second);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const objects = new Map([["inventory", { devices: [], remote: { online: false } }]]);
      socket.replyScope(socket.lastOf("sync").id, objects);
      await waitFor(() => first.mock.calls.length === 1 && second.mock.calls.length === 1);
      expect(left.snapshot()).toEqual(objects.get("inventory"));
      expect(right.snapshot()).toBe(left.snapshot());
      expect(socket.sent.filter(message => message.type === "sync")).toHaveLength(1);
      await waitFor(() => lost.mock.calls.length === 1);
      expect(right.snapshot()).toBe(left.snapshot());

      stopFirst();
      expect(right.snapshot()).toEqual(objects.get("inventory"));
      stopSecond();
      expect(right.snapshot()).toBeUndefined();
    } finally {
      stopFirst();
      stopSecond();
      client.close();
    }
  });

  it("shares equivalent file queries and releases their rows after the last observer", async () => {
    const { client, socket } = await connected();
    const left = client.watchScope("file-tree", { query: { workspaceId: "project", path: null, depth: 1 } });
    const right = client.watchScope("file-tree", { query: { depth: 1, path: null, workspaceId: "project" } });
    const first = vi.fn(), second = vi.fn();
    const stopFirst = left.subscribe(first), stopSecond = right.subscribe(second);
    let stopReopened = () => {};
    try {
      const watches = () => socket.sent.filter(message => message.type === "sync");
      await waitFor(() => watches().length === 1);
      socket.replyScope(watches()[0]!.id, new Map([["root", "old"]]), "1", { keepOpen: true });
      await waitFor(() => first.mock.calls.length === 1 && second.mock.calls.length === 1);
      expect(watches()).toHaveLength(1);

      const cache = sourceScopeCache(client);
      const [key, view] = [...cache.views!.entries()][0]!;
      const root = view.objectKey("root");
      stopFirst();
      expect(right.snapshot()?.get("root")).toBe("old");
      expect(cache.objects.get(root)).toBe("old");
      stopSecond();
      expect(cache.views?.has(key)).toBe(false);
      expect(cache.objects.has(root)).toBe(false);

      stopReopened = right.subscribe(() => {});
      await waitFor(() => watches().length === 2);
      expect(cache.views?.get(key)?.version).toBeNull();
      expect(right.snapshot()).toBeUndefined();
      socket.replyScope(watches()[1]!.id, new Map([["root", "new"]]), "2", { keepOpen: true });
      await right.ready();
      expect(right.snapshot()?.get("root")).toBe("new");
    } finally {
      stopFirst();
      stopSecond();
      stopReopened();
      client.close();
    }
  });

  it("retains a newer confirmed detail across a late directory publication and applies its later removal", async () => {
    const { client, socket } = await connected();
    const key = JSON.stringify(["session", "w", "s"]);
    const other = JSON.stringify(["session", "w", "other"]);
    const newer = { summary: { title: "confirmed" } };
    const cache = {
      objects: new Map<string, unknown>([[key, newer]]),
      observed: new Map([[key, { revision: 7, at: 1 }]]),
    };
    const scope = client.watchScope("directory", { cache });
    const stop = scope.subscribe(() => {});
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const first = socket.lastOf("sync").id;
      socket.replyScope(first, new Map([[key, { summary: { title: "older" } }], [other, {}]]), "6");
      await scope.ready();
      expect(scope.snapshot()?.get(key)).toBe(newer);
      expect(scope.snapshot()?.has(other)).toBe(true);

      const refreshed = scope.refresh();
      await waitFor(() => socket.lastOf("sync").id !== first);
      socket.replyScope(socket.lastOf("sync").id, new Map([[other, {}]]), "8");
      await refreshed;
      expect(scope.snapshot()?.has(key)).toBe(false);
      expect(cache.observed.has(key)).toBe(false);
    } finally {
      stop();
      client.close();
    }
  });

  it("delivers the selected directory value and its rows from one cache cut", async () => {
    const { client, socket } = await connected();
    const key = sessionObject("w", "s");
    const cache: ScopeCache = { objects: new Map() };
    const newer = { summary: { title: "updated during notification" } };
    const stopCache = subscribeScopeCache(cache, () => {
      if (cache.objects.has(key) && cache.objects.get(key) !== newer) {
        updateScopeObjects(cache, [[key, newer]], []);
      }
    });
    const seen = vi.fn();
    const stop = client.watchScope("directory", { cache }).subscribe(seen);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      socket.replyScope(socket.lastOf("sync").id, new Map([[key, { summary: { title: "from watch" } }]]), "6");
      await waitFor(() => seen.mock.calls.length === 1);
      const [value, , rows] = seen.mock.calls[0]!;
      expect(value.get(key)).toBe(newer);
      expect(rows.get(key)).toBe(newer);
    } finally {
      stopCache();
      stop();
      client.close();
    }
  });

  it("retries a watched directory if its view is reset during confirmation", async () => {
    const { client, socket } = await connected();
    const key = sessionObject("w", "s");
    const cache = sourceScopeCache(client);
    let reset = false;
    const stopCache = subscribeScopeCache(cache, () => {
      if (reset || !cache.objects.has(key)) return;
      reset = true;
      identifyScopeCache(cache, "replacement");
    });
    const seen = vi.fn();
    const failed = vi.fn();
    const scope = client.watchScope("directory", { cache, onError: failed });
    const stop = scope.subscribe(seen);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const first = socket.lastOf("sync").id;
      socket.replyScope(first, new Map([[key, "retired"]]), "6");
      await waitFor(() => failed.mock.calls.length === 1);
      expect(seen).not.toHaveBeenCalled();
      await vi.waitFor(() => expect(socket.lastOf("sync").id).not.toBe(first));
      socket.replyScope(socket.lastOf("sync").id, new Map([[key, "recovered"]]), "7");
      await scope.ready();
      expect(seen).toHaveBeenCalledExactlyOnceWith(new Map([[key, "recovered"]]), true, new Map([[key, "recovered"]]));
    } finally {
      stopCache();
      stop();
      client.close();
    }
  });

  it("retires pending directory, page and live history together on a source change", async () => {
    const { client, socket } = await connected();
    const cache = sourceScopeCache(client);
    const key = sessionObject("w", "s1");
    const seen = vi.fn(), onSnapshot = vi.fn(), onEvent = vi.fn(), failed = vi.fn();
    const scope = client.watchScope("directory", { cache, onError: failed });
    const stop = scope.subscribe(seen);
    try {
      const page = expect(readSessionPage(client, { workspaceId: "w", cursor: null, limit: 10 }, false))
        .rejects.toThrow("目录正在变化");
      const timeline = expect(client.stream({
        method: "live", timeline: { sessionId: "s1" }, onSnapshot, onEvent,
      })).rejects.toThrow("live history invalidated during read");
      await waitFor(() => ["sync", "session.page", "live"].every(type =>
        socket.sent.some(message => message.type === type)));
      const first = socket.lastOf("sync").id;
      identifyScopeCache(cache, "replacement");
      const stale = { summary: { id: "s1", workspaceId: "w", title: "obsolete" } };
      socket.replyScope(first, new Map([[key, stale]]), "6");
      socket.replyScope(socket.lastOf("session.page").id,
        new Map([["pages", [{ workspaceId: "w", rows: [stale], catalogRevision: 6 }]]]));
      socket.reply(socket.lastOf("live").id, {
        type: "history", data: { seq: 5, items: [], summary: { id: "s1" } } as never,
      }, 4);
      await Promise.all([page, timeline]);
      await waitFor(() => failed.mock.calls.length === 1);
      expect(seen).not.toHaveBeenCalled();
      expect(onSnapshot).not.toHaveBeenCalled();
      expect(onEvent).not.toHaveBeenCalled();
      expect(cache.objects.has(key)).toBe(false);

      await vi.waitFor(() => expect(socket.lastOf("sync").id).not.toBe(first));
      const fresh = { summary: { ...stale.summary, title: "confirmed" } };
      socket.replyScope(socket.lastOf("sync").id, new Map([[key, fresh]]), "7", { keepOpen: true });
      await scope.ready();
      expect(cache.objects.get(key)).toEqual(fresh);
      expect(seen).toHaveBeenCalledTimes(1);
    } finally {
      stop();
      client.close();
    }
  });

  it("does not fan out a view after its query generation changes", async () => {
    const { client, socket } = await connected();
    const cache = sourceScopeCache(client), key = scopeQueryKey("directory", undefined);
    const retire = vi.fn(() => invalidateScopeReads(cache, key));
    const remaining = vi.fn();
    const scope = client.watchScope("directory");
    const stopRetire = scope.subscribe(retire);
    const stopRemaining = scope.subscribe(remaining);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const first = socket.lastOf("sync").id;
      socket.replyScope(first, new Map([[sessionObject("w", "s1"), "old"]]), "6", { keepOpen: true });
      await waitFor(() => retire.mock.calls.length === 1);
      expect(remaining).not.toHaveBeenCalled();
      stopRetire();

      await vi.waitFor(() => expect(socket.lastOf("sync").id).not.toBe(first));
      socket.replyScope(socket.lastOf("sync").id, new Map([[sessionObject("w", "s1"), "fresh"]]), "7", { keepOpen: true });
      await scope.ready();
      expect(remaining).toHaveBeenCalledTimes(1);
    } finally {
      stopRetire();
      stopRemaining();
      client.close();
    }
  });

  it("returns a finite directory read without publishing a second observation", async () => {
    const { client, socket } = await connected();
    const key = sessionObject("w", "s");
    const cache = sourceScopeCache(client);
    const seen = vi.fn();
    const scope = client.watchScope("directory", { cache });
    const stop = scope.subscribe(seen);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      socket.replyScope(socket.lastOf("sync").id, new Map([[key, "watched"]]), "6", { keepOpen: true });
      await scope.ready();

      const read = client.readScope("directory");
      await waitFor(() => socket.sent.some(message => message.type === "directory"));
      socket.replyScope(socket.lastOf("directory").id, new Map([[key, "finite"]]), "7");
      await expect(read).resolves.toEqual(new Map([[key, "finite"]]));
      expect(seen).toHaveBeenCalledTimes(1);
      expect(scope.snapshot()?.get(key)).toBe("watched");
      expect(cache.objects.get(key)).toBe("watched");
    } finally {
      stop();
      client.close();
    }
  });

  it("stops notifying a watched view when an observer closes its source", async () => {
    const { client, socket } = await connected();
    const scope = client.watchScope("devices");
    const first = vi.fn(() => client.close("denied"));
    const second = vi.fn();
    const stopFirst = scope.subscribe(first);
    const stopSecond = scope.subscribe(second);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      socket.replyScope(socket.lastOf("sync").id, new Map([["inventory", { devices: [] }]]), "6", { keepOpen: true });
      await waitFor(() => first.mock.calls.length === 1);
      expect(second).not.toHaveBeenCalled();
      expect(scope.snapshot()).toBeUndefined();
    } finally {
      stopFirst();
      stopSecond();
      client.close();
    }
  });

  it("reports shared watch interruption to the current observer after the first leaves", async () => {
    const { client, socket } = await connected();
    const firstUnavailable = vi.fn(), currentUnavailable = vi.fn();
    const first = client.watchScope("directory", { onUnavailable: firstUnavailable });
    const stopFirst = first.subscribe(() => {});
    const current = client.watchScope("directory", { onUnavailable: currentUnavailable });
    const seen = vi.fn();
    let stopCurrent: (() => void) | undefined;
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      socket.replyScope(socket.lastOf("sync").id, new Map(), "6", { keepOpen: true });
      await first.ready();
      stopCurrent = current.subscribe(seen);
      expect(seen).toHaveBeenCalledTimes(1);
      stopFirst();
      firstUnavailable.mockClear();
      socket.close(1011, "shared stream interrupted");
      await waitFor(() => currentUnavailable.mock.calls.length > 0);
      expect(firstUnavailable).not.toHaveBeenCalled();
    } finally {
      stopFirst();
      stopCurrent?.();
      client.close();
    }
  });

  it("keeps known-object recovery policy local to the watched view", async () => {
    const { client, socket } = await connected();
    const key = JSON.stringify(["session", "w", "s"]);
    const unrelated = JSON.stringify(["scope-row", '["session.drafts",null]', "draft-1"]);
    const cache: ScopeCache = {
      objects: new Map([[key, { version: "a".repeat(64) }], [unrelated, { version: "b".repeat(64) }]]),
      version: "18",
    };
    const directory = client.watchScope("directory", { cache, recoverObjects: true });
    const agents = client.watchScope("agents");
    const devices = client.watchScope("devices", {
      cache: { objects: new Map([["inventory", [{ id: "expired" }]]]), instance: "retired", version: "99" },
    });
    const stopDirectory = directory.subscribe(() => {});
    const stopAgents = agents.subscribe(() => {});
    const received = vi.fn();
    const stopDevices = devices.subscribe(received);
    try {
      await waitFor(() => socket.sent.filter(message => message.type === "sync").length === 3);
      const requests = socket.sent.filter(message => message.type === "sync").map(message =>
        message.payload as { scope: string; known: string | null; knownItems?: Record<string, string> },
      );
      expect(requests.find(request => request.scope === "directory")?.knownItems).toEqual({ [key]: "a".repeat(64) });
      expect(requests.find(request => request.scope === "agents")).toMatchObject({ known: null });
      expect(requests.find(request => request.scope === "devices")).toMatchObject({ known: null });
      expect(requests.filter(request => request.scope !== "directory").every(request => request.knownItems === undefined)).toBe(true);
      const request = socket.sent.find(message => message.type === "sync" && message.payload?.scope === "devices");
      const inventory = { devices: [] };
      socket.replyScope(request!.id, new Map([["inventory", inventory]]));
      await devices.ready();
      expect(received).toHaveBeenCalledExactlyOnceWith(inventory, true, new Map([["inventory", inventory]]));
      expect(cache.version).toBe("18");
    } finally {
      stopDirectory();
      stopAgents();
      stopDevices();
      client.close();
    }
  });

  it("preserves rows confirmed by a finite page ahead of its directory subscription", async () => {
    const { client, socket } = await connected();
    const key = JSON.stringify(["session", "w", "s"]);
    const older = { summary: { title: "old" } }, newer = { summary: { title: "new" } };
    const cache: ScopeCache = { objects: new Map(), version: "6" };
    const scope = client.watchScope("directory", { cache });
    const stop = scope.subscribe(() => {});
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const id = socket.lastOf("sync").id;
      cache.objects = new Map([[key, reconcileScopeObject(cache, key, 8, newer)]]);
      expect(cache.observed?.get(key)).toEqual({ revision: 8 });
      socket.replyScope(id, new Map([[key, older]]), "7");
      await scope.ready();
      expect(scope.snapshot()?.get(key)).toBe(newer);

      const refresh = scope.refresh();
      await waitFor(() => socket.lastOf("sync").id !== id);
      socket.replyScope(socket.lastOf("sync").id, new Map(), "9");
      await refresh;
      expect(scope.snapshot()?.has(key)).toBe(false);
    } finally {
      stop();
      client.close();
    }
  });

  it("retains query-local rows only while their session view has consumers", async () => {
    const { client, socket } = await connected();
    const first = client.watchScope("round.trunk.list", { query: { sessionId: "first" } });
    const second = client.watchScope("round.trunk.list", { query: { sessionId: "second" } });
    const stopFirst = first.subscribe(() => {});
    const stopShared = first.subscribe(() => {});
    const stopSecond = second.subscribe(() => {});
    let stopReopened = () => {};
    try {
      const key = '["trunks",0]';
      const requests = () => socket.sent.filter(message => message.type === "sync");
      const finiteReads = () => socket.sent.filter(message => message.type === "round.trunk.list");
      const rows = (id: string, trunk: unknown) => new Map<string, unknown>([
        ["layer", { round: { roundId: id } }], ["layout", { trunks: [key] }], [key, trunk],
      ]);
      await waitFor(() => requests().length === 2);
      for (const [index, id] of ["first", "second"].entries()) {
        socket.replyScope(requests()[index]!.id, rows(id, { index: 0, note: id }), "1", { keepOpen: true });
        await (index === 0 ? first : second).ready();
      }
      const cache = sourceScopeCache(client);
      const viewKey = JSON.stringify(["round.trunk.list", { sessionId: "first" }]);
      const firstView = cache.views!.get(viewKey)!;
      expect(firstView).toBeDefined();
      expect(scopeViewObjects(cache, firstView).get(key)).toEqual({ index: 0, note: "first" });
      expect(second.snapshot()?.trunks).toEqual([{ index: 0, note: "second" }]);
      const confirmed = { index: 0, note: "finite read" };
      const extra = '["trunks",1]';
      const finite = client.readScope("round.trunk.list", { sessionId: "first" });
      await waitFor(() => finiteReads().length === 1);
      socket.replyScope(finiteReads()[0]!.id, rows("first", confirmed).set(extra, { index: 1 }), "2");
      await expect(finite).resolves.toMatchObject({ trunks: [confirmed] });
      expect(cache.objects.has(firstView.objectKey(extra))).toBe(false);
      expect(cache.observed?.get(firstView.objectKey(key))).toEqual({ revision: 1 });
      updateTimelineNarrative(cache, "first", () => ({ items: [{ type: "assistantMessage", id: "history", text: "confirmed" }] }));
      const historyKeys = [...cache.objects.keys()].filter(key => key.startsWith(historyPrefix("first")));
      expect(historyKeys.length).toBeGreaterThan(0);

      stopFirst();
      expect(first.snapshot()?.trunks).toEqual([{ index: 0, note: "first" }]);
      const late = client.readScope("round.trunk.list", { sessionId: "first" });
      await waitFor(() => finiteReads().length === 2);
      stopShared();
      expect(cache.views?.has(viewKey)).toBe(false);
      expect(cache.observed?.has(firstView.objectKey(key))).toBe(false);
      expect(cache.objects.has(firstView.objectKey(key))).toBe(false);
      expect(second.snapshot()?.trunks).toEqual([{ index: 0, note: "second" }]);
      expect(historyKeys.every(key => cache.objects.has(key))).toBe(true);

      stopReopened = first.subscribe(() => {});
      await waitFor(() => requests().length === 3);
      expect(requests()[2]?.payload).toMatchObject({ sessionId: "first" });
      expect(cache.views?.get(viewKey)?.version).toBeNull();
      expect(first.snapshot()).toBeUndefined();
      const fresh = { index: 0, note: "fresh" };
      socket.replyScope(requests()[2]!.id, rows("new", fresh), "3", { keepOpen: true });
      await first.ready();
      socket.replyScope(finiteReads()[1]!.id, rows("old", confirmed), "4");
      await expect(late).resolves.toMatchObject({ trunks: [confirmed] });
      expect(first.snapshot()?.trunks).toEqual([fresh]);
    } finally {
      stopFirst();
      stopShared();
      stopSecond();
      stopReopened();
      client.close();
    }
  });

  it("keeps point-confirmed metadata when a same-version finite page arrives late", () => {
    const key = JSON.stringify(["session", "w", "s"]);
    const old = { summary: { title: "old" } }, edited = { summary: { title: "edited" } };
    const cache: ScopeCache = { objects: new Map(), version: "7" };
    cache.objects = new Map([[key, reconcileScopeObject(cache, key, 8, edited, 123)]]);
    expect(reconcileScopeObject(cache, key, 8, old, "page")).toBe(edited);
    expect(cache.observed?.get(key)).toEqual({ revision: 8, at: 123 });
    expect(reconcileScopeObject(cache, key, 9, undefined)).toBeUndefined();
    expect(cache.observed?.has(key)).toBe(false);
  });

  it("admits finite reads and conditional replies through one authenticated row cache", async () => {
    const { client, socket } = await connected();
    const key = sessionObject("w", "s"), request = { workspaceId: "w", cursor: null, limit: 10 };
    const confirmed = { summary: { id: "s", workspaceId: "w", title: "edited" }, active: false, version: "edit" };
    const old = { ...confirmed, summary: { ...confirmed.summary, title: "old" } };
    const cache = linkScopeCache(client, { objects: new Map([[key, confirmed]]), version: "7", observed: new Map([[key, { revision: 8, at: 1 }]]) });
    let active = true;
    const accepted = vi.fn();
    catalogSources.set(client, { pages: { active: () => active, accepted } });
    const requests = () => socket.sent.filter(message => message.type === "session.page");
    const reply = (rows: unknown[], notModified = false, etag = "page") => socket.replyScope(socket.lastOf("session.page").id,
      new Map([["pages", [{ rows, notModified, workspaceId: "w", catalogRevision: 8, etag }]]]));
    try {
      const initial = readSessionPage(client, request, false);
      await waitFor(() => requests().length === 1);
      reply([old]);
      expect((await initial).rows[0]).toBe(confirmed);

      const conditional = readSessionPage(client, request, false);
      await waitFor(() => requests().length === 2);
      expect(socket.lastOf("session.page").payload?.requests).toEqual([{ ...request, ifNoneMatch: "page" }]);
      reply([], true);
      expect((await conditional).rows[0]).toBe(confirmed);

      const rejected = expect(readSessionPage(client, request, false)).rejects.toThrow("会话页缺少已确认的缓存。");
      await waitFor(() => requests().length === 3);
      reply([], true, "unrelated");
      await rejected;
      expect(cache.objects.get(key)).toBe(confirmed);
      expect(accepted).toHaveBeenCalledTimes(2);

      const interrupted = readSessionPage(client, request, false);
      await waitFor(() => requests().length === 4);
      expect(socket.lastOf("session.page").payload?.requests).toEqual([{ ...request, ifNoneMatch: "page" }]);
      invalidateScopeReads(cache, "directory.page");
      reply([old]);
      await waitFor(() => requests().length === 5);
      expect(accepted).toHaveBeenCalledTimes(2);
      reply([], true);
      expect((await interrupted).rows[0]).toBe(confirmed);

      const revoked = readSessionPage(client, request, false);
      const rejection = expect(revoked).rejects.toMatchObject({ name: "AbortError" });
      await waitFor(() => requests().length === 6);
      active = false;
      catalogSources.delete(client);
      reply([old]);
      await rejection;
      expect(cache.objects.get(key)).toBe(confirmed);
      expect(accepted).toHaveBeenCalledTimes(3);
    } finally {
      catalogSources.delete(client);
      client.close();
    }
  });

  it("confirms session pages before the source has a directory watch", async () => {
    const { client, socket } = await connected();
    const request = { workspaceId: "w", cursor: null, limit: 10 };
    const row = { summary: { id: "s", workspaceId: "w" }, active: false, version: "s-v1" };
    const read = () => readSessionPage(client, request, false);
    const submitted = () => socket.sent.filter(message => message.type === "session.page").length;
    const reply = (rows: typeof row[], notModified: boolean) => socket.replyScope(socket.lastOf("session.page").id,
      new Map([["pages", [{ rows, notModified, workspaceId: "w", catalogRevision: 1, etag: "page-1" }]]]));
    try {
      const fresh = read();
      await waitFor(() => submitted() === 1);
      reply([row], false);
      const confirmed = (await fresh).rows[0];
      expect(sourceScopeCache(client).objects.get(sessionObject("w", "s"))).toBe(confirmed);
      expect(catalogSources.has(client)).toBe(false);

      const conditional = read();
      await waitFor(() => submitted() === 2);
      expect(socket.lastOf("session.page").payload?.requests).toEqual([{ ...request, ifNoneMatch: "page-1" }]);
      reply([], true);
      expect((await conditional).rows[0]).toBe(confirmed);
    } finally {
      client.close();
    }
  });

  it("rejects a malformed session page without stranding the following read", async () => {
    const { client, socket } = await connected();
    const query = { workspaceId: "w", cursor: null, limit: 10 };
    const requests = () => socket.sent.filter(message => message.type === "session.page");
    try {
      const rejected = expect(readSessionPage(client, query, false))
        .rejects.toThrow("目标机器没有返回所需的会话页。");
      await waitFor(() => requests().length === 1);
      const next = readSessionPage(client, query, false);
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [{ workspaceId: "w" }]]]));
      await rejected;
      await waitFor(() => requests().length === 2);
      const page = { workspaceId: "w", rows: [] };
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [page]]]));
      await expect(next).resolves.toEqual(page);
    } finally {
      client.close();
    }
  });

  it("cancels in-flight and queued pages when the directory binds a new source", async () => {
    const { client, socket } = await connected();
    const request = { workspaceId: "w", cursor: null, limit: 10 };
    const accepted = vi.fn();
    const bind = () => catalogSources.set(client, {
      pages: { active: () => true, accepted },
    });
    const requests = () => socket.sent.filter(message => message.type === "session.page");
    bind();
    try {
      const first = expect(readSessionPage(client, request, false)).rejects.toMatchObject({ name: "AbortError" });
      await waitFor(() => requests().length === 1);
      const queued = expect(readSessionPage(client, request, false)).rejects.toMatchObject({ name: "AbortError" });
      bind();
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [{ rows: [], workspaceId: "w" }]]]));
      await Promise.all([first, queued]);
      expect(requests()).toHaveLength(1);
      expect(accepted).not.toHaveBeenCalled();
    } finally {
      catalogSources.delete(client);
      client.close();
    }
  });

  it("publishes directory page rows and its continuation before notifying the directory owner", async () => {
    const { client, socket } = await connected();
    const request = { workspaceId: null, cursor: "cursor-1", limit: 100 };
    const cache = linkScopeCache(client, {
      objects: new Map(), version: "7", queries: new Map([["directory.page", { cursor: "cursor-1" }]]),
    });
    const observed: Array<[string | null, unknown]> = [];
    const accepted = vi.fn(() => {
      expect(scopeQueryCursor(cache, "directory.page")).toBe("cursor-2");
      expect(cache.objects.get(sessionObject("w", "s"))).toBeDefined();
    });
    subscribeScopeCache(cache, () => observed.push([
      scopeQueryCursor(cache, "directory.page") ?? null,
      cache.objects.get(sessionObject("w", "s")),
    ]));
    catalogSources.set(client, { pages: { active: () => true, accepted } });
    try {
      const reading = readSessionPage(client, request, false, undefined, {
        key: "directory.page", prefix: "directory.page", expectedCursor: "cursor-1",
      });
      await waitFor(() => socket.sent.some(message => message.type === "session.page"));
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [{
        rows: [{ summary: { id: "s", workspaceId: "w", title: "confirmed" }, active: false, version: "v8" }],
        workspaceId: null, catalogRevision: 8, etag: "page-v8", nextCursor: "cursor-2",
      }]]]));

      const page = await reading;
      expect(page.nextCursor).toBe("cursor-2");
      expect(accepted).toHaveBeenCalledExactlyOnceWith(true);
      expect(observed).toEqual([["cursor-2", expect.objectContaining({ summary: { id: "s", workspaceId: "w", title: "confirmed" } })]]);
    } finally {
      catalogSources.delete(client);
      client.close();
    }
  });

  it("does not expose a retired peer's cached settings", async () => {
    const { client, socket } = await connected();
    const scope = client.watchScope("settings");
    const seen = vi.fn();
    const stop = scope.subscribe(seen);
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const settings = { lanEnabled: false, presets: [], providers: [] };
      socket.replyScope(socket.lastOf("sync").id, new Map([["settings", settings]]));
      await waitFor(() => seen.mock.calls.length === 1);
      expect(scope.snapshot()).toEqual(settings);
      client.close();
      expect(scope.snapshot()).toBeUndefined();
    } finally {
      stop();
      client.close();
    }
  });

  it("owns queued request JSON independently of later caller mutation", async () => {
    const proof = localProof();
    const queue = socketQueue({ secret: proof.proof, identity: localIdentity });
    const client = new Client({ url: "ws://127.0.0.1:42123/ws", localServerProof: proof,
      socketFactory: queue.factory, rtcEnabled: false });
    client.connect();
    const socket = queue.latest();
    const args = { root: "/original" };
    const pending = client.act("workspace.open", args);
    void pending.catch(() => {});
    args.root = "/changed-after-admission";
    expect(socket.sent.filter(r => r.type === "workspace.open")).toHaveLength(0);
    try {
      socket.open();
      await waitFor(() => socket.sent.some(r => r.type === "hello"));
      socket.acceptHandshake();
      await waitFor(() => socket.sent.some(r => r.type === "workspace.open"));
      expect(socket.sent.find(r => r.type === "workspace.open")!.payload).toEqual({ root: "/original" });
    } finally {
      client.close();
      await Promise.allSettled([pending]);
    }
  });

  it("owns the admitted transfer bytes and metadata before a waiting peer opens", async () => {
    const proof = localProof();
    const queue = socketQueue({ secret: proof.proof, identity: localIdentity });
    const client = new Client({ url: "ws://127.0.0.1:42123/ws", localServerProof: proof,
      socketFactory: queue.factory, rtcEnabled: false });
    client.connect();
    const socket = queue.latest();
    const body = new Uint8Array([4, 5, 6]);
    const metadata = { uploadId: "original" };
    const pending = client.stream({ method: "upload", body, metadata });
    void pending.catch(() => {});
    body.fill(0);
    metadata.uploadId = "changed";
    try {
      socket.open();
      await waitFor(() => socket.sent.some(r => r.type === "hello"));
      socket.acceptHandshake();
      await waitFor(() => socket.sent.some(r => r.type === "upload"));
      const upload = socket.lastOf("upload");
      expect(upload.payload?.uploadId).toBe("original");
      expect(upload.body).toEqual(new Uint8Array([4, 5, 6]));
      socket.respondExchange(upload.id, 200, null);
      await expect(pending).resolves.toBeUndefined();
    } finally {
      client.close();
      await Promise.allSettled([pending]);
    }
  });

  it("cancels a pending timeline independently of another session", async () => {
    const { client, socket } = await connected();
    const pending: Promise<unknown>[] = [];
    const open = (sessionId: string, signal?: AbortSignal) => {
      const result = client.stream({
        method: "live", timeline: { sessionId, recentRounds: 1 },
        onEvent: () => {}, onSnapshot: () => {}, signal,
      });
      void result.catch(() => {});
      pending.push(result);
      return result;
    };
    try {
      const controller = new AbortController();
      const first = open("s1", controller.signal);
      await waitFor(() => socket.sent.some(r => r.type === "live"));
      controller.abort();
      const replacement = open("s1");
      const independent = open("s2");
      await expect(first).rejects.toBeDefined();
      const requests = (id: string) => socket.sent.filter(row => row.type === "live" && row.payload?.sessionId === id);
      await waitFor(() => requests("s1").length === 2 && requests("s2").length === 1);
      for (const sessionId of ["s1", "s2"]) {
        socket.reply(requests(sessionId).at(-1)!.id, {
          type: "history",
          data: { seq: 4, items: [], summary: { id: sessionId } } as never,
        });
      }
      await expect(replacement).resolves.toMatchObject({ summary: { id: "s1" } });
      await expect(independent).resolves.toMatchObject({ summary: { id: "s2" } });
    } finally {
      client.close();
      await Promise.allSettled(pending);
    }
  });

  it.each([false, true])("admits queued history only while its scope is current (retired=%s)", async retired => {
    const proof = localProof();
    const queue = socketQueue({ secret: proof.proof, identity: localIdentity });
    const client = new Client({ url: "ws://127.0.0.1:42123/ws", localServerProof: proof,
      socketFactory: queue.factory, rtcEnabled: false });
    client.connect();
    const socket = queue.latest();
    const received = vi.fn();
    const opening = client.stream({
      method: "live", timeline: { sessionId: "s1" }, onSnapshot: received, onEvent: vi.fn(),
    });
    let failed = false;
    void opening.catch(() => { failed = true; });
    try {
      await settle();
      if (retired) clearHistory(client, ["s1"]);
      socket.open();
      await waitFor(() => socket.sent.some(message => message.type === "hello"));
      socket.acceptHandshake(undefined, { daemonInstanceId: "authenticated" });
      const live = () => socket.sent.some(message => message.type === "live");
      await waitFor(() => live() || failed);
      if (retired) {
        await expect(opening).rejects.toThrow("live history invalidated during read");
        expect(live()).toBe(false);
        expect(received).not.toHaveBeenCalled();
      } else {
        if (live()) socket.reply(socket.lastOf("live").id, {
          type: "history", data: { seq: 4, items: [], summary: { id: "s1" } } as never,
        });
        await expect(opening).resolves.toMatchObject({ summary: { id: "s1" }, source: "authenticated" });
        expect(received).toHaveBeenCalledTimes(1);
      }
    } finally {
      client.close();
      await Promise.allSettled([opening]);
    }
  });

  it("refuses legacy v3 when protocol.identity is missing", async () => {
    const proof = localProof();
    const queue = socketQueue({
      secret: proof.proof,
      identity: localIdentity,
      autoProtocolIdentity: false,
    });
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: proof,
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "closed");

    expect(queue.latest().lastOf("protocol.identity")).toBeDefined();
    expect(client.failure).toBeDefined();
    client.close();
  });

  it("fail-closes when protocol.identity reports an older generation", async () => {
    const proof = localProof();
    const queue = socketQueue({
      secret: proof.proof,
      identity: { ...localIdentity, webProtocol: 4 },
    });
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: proof,
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    const cache = sourceScopeCache(client);
    const view = scopeView(cache, "agents", { objects: new Map([["a", "previously authorized"]]), version: "1" });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "closed");

    expect(client.failure?.message).toContain("相同版本");
    expect(cache.objects.size).toBe(0);
    expect(view.keys.size).toBe(0);
  });

  it("skips protocol.identity on the invite/claim path", async () => {
    const secret = "i".repeat(64);
    const queue = socketQueue({ secret });
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      inviteCredential: { inviteId: `inv_${"a".repeat(32)}`, secret },
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");

    expect(queue.latest().sent.map((message) => message.type)).not.toContain("protocol.identity");
    client.close();
  });

  it("fail-closes a peer that cannot prove the expected secret", async () => {
    const proof = localProof();
    const queue = socketQueue({ identity: localIdentity });
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: proof,
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake("f".repeat(64));
    await waitFor(() => client.connectionState === "closed");

    expect(client.failure?.code).toBe("unauthorized");
    expect(queue.latest().closed).toBe(true);
  });

  it("rejects an expired local admission before emitting PeerHello", async () => {
    const queue = socketQueue();
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: localProof(TEST_PEER_SECRET, 1),
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => client.connectionState === "closed");
    expect(queue.latest().sent).toEqual([]);
  });

  it("requires a fresh route and E2EE credential on reconnect", async () => {
    const first = localProof("1".repeat(64));
    const second = localProof("2".repeat(64));
    const queue = socketQueue({ secret: first.proof, identity: localIdentity });
    const redial = vi.fn(async () => ({
      url: "ws://127.0.0.1:42124/ws",
      localServerProof: second,
    }));
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: first,
      redial,
      socketFactory: queue.factory,
      rtcEnabled: false,
      backoffMs: () => 0,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake(first.proof);
    await waitFor(() => client.connectionState === "ready");
    queue.latest().close(1012, "restart");
    await waitFor(() => queue.sockets.length === 2);

    expect(redial).toHaveBeenCalledTimes(1);
    expect(queue.urls[1]).toContain("42124");
    client.close();
  });

  it("retries a route request that ignores its cancellation signal", async () => {
    const redial = vi.fn()
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValue({ url: "ws://127.0.0.1:42124/ws", localServerProof: localProof() });
    const { client, queue } = await connected({ redial, redialTimeoutMs: 20 });
    try {
      queue.latest().close(1012, "restart");
      await waitFor(() => queue.sockets.length === 2);
      expect(redial).toHaveBeenCalledTimes(2);
      expect(new URL(queue.urls[1]!).port).toBe("42124");
    } finally {
      client.close();
    }
  });

  it("retires a pending authorization renewal before obtaining the replacement route", async () => {
    let failRenewal!: (error: Error) => void;
    const renewalReply = new Promise<never>((_resolve, reject) => { failRenewal = reject; });
    const redial = vi.fn<NonNullable<ClientOptions["redial"]>>()
      .mockReturnValueOnce(renewalReply)
      .mockResolvedValueOnce({ url: "ws://127.0.0.1:42124/ws", localServerProof: localProof() });
    const { client, queue, socket } = await connected({ redial });
    try {
      const renewal = client["renewAuthorization"]();
      await waitFor(() => redial.mock.calls.length === 1);
      const [oldSignal] = redial.mock.calls[0]!;
      expect(oldSignal?.aborted).toBe(false);

      socket.close(1012, "replacement needed");
      expect(oldSignal?.aborted).toBe(true);
      await waitFor(() => queue.sockets.length === 2);
      const replacement = queue.latest();
      replacement.open();
      await waitFor(() => replacement.sent.some(message => message.type === "hello"));
      replacement.acceptHandshake();
      await waitFor(() => client.connectionState === "ready");

      failRenewal(Object.assign(new Error("the retired route was denied"), { status: 403 }));
      await renewal;
      expect(client.failure).toBeNull();
      expect(client.connectionState).toBe("ready");
      expect(redial).toHaveBeenCalledTimes(2);
    } finally {
      client.close();
    }
  });

  it.each([
    { status: 401 }, { code: "unauthenticated" }, { detail: { code: "forbidden" } },
  ])("retire cached data after a reconnect denial %j", async denial => {
    const redial = vi.fn(async () => {
      throw Object.assign(new Error("route access denied"), denial);
    });
    const { client, queue } = await connected({ redial, backoffMs: () => 0 });
    const cache = sourceScopeCache(client);
    const view = scopeView(cache, "agents", {
      objects: new Map([["agent", "previously authorized"]]), version: "1",
    });
    try {
      queue.latest().close(1012, "restart");
      await waitFor(() => client.connectionState === "closed");

      expect(redial).toHaveBeenCalledTimes(1);
      expect(client.failure?.code).toBe("unauthorized");
      expect(cache.objects.size).toBe(0);
      expect(view.keys.size).toBe(0);
    } finally {
      client.close();
    }
  });

  it("keeps a data channel bound to its original machine after reconnect", async () => {
    const credential = { deviceId: "test-device", secret: TEST_PEER_SECRET };
    const identity = { machineId: "original", fingerprint: "FP-ORIGINAL", rtcSupported: false };
    const queue = socketQueue({ secret: credential.secret, identity });
    const client = new Client({
      url: "wss://control.example/ws", bulk: { url: "wss://body.example/ws" }, credential,
      socketFactory: queue.factory, rtcEnabled: false, backoffMs: () => 0,
    });
    const admit = async (index: number, fields?: Partial<typeof identity>) => {
      await waitFor(() => queue.sockets.length > index);
      const socket = queue.sockets[index]!;
      socket.open();
      await waitFor(() => socket.sent.some(message => message.type === "hello"));
      socket.acceptHandshake(credential.secret, fields);
      return socket;
    };
    try {
      client.connect();
      await admit(0);
      const body = await admit(1);
      const companion = await client.prepareDataChannel();
      expect(companion).not.toBe(client);
      expect(companion.identity?.machineId).toBe(identity.machineId);

      body.close(1012, "route restarted");
      await admit(2, { machineId: "different", fingerprint: "FP-DIFFERENT" });
      await waitFor(() => companion.connectionState !== "reconnecting" && companion.connectionState !== "connecting");
      expect(companion.failure?.code).toBe("unauthorized");
      expect(companion.identity?.machineId).toBe(identity.machineId);
      expect(client.connectionState).toBe("ready");
      expect(await client.prepareDataChannel()).toBe(client);
    } finally {
      client.close();
    }
  });

  it("keeps escalating backoff while fresh encrypted carriers keep flapping", async () => {
    const attempts: number[] = [];
    const { client, queue } = await connected({
      backoffMs: (attempt) => {
        attempts.push(attempt);
        return 0;
      },
    });

    queue.latest().close(1012, "restart");
    await waitFor(() => queue.sockets.length === 2);
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");

    queue.latest().close(1012, "restart again");
    await waitFor(() => queue.sockets.length === 3);

    expect(attempts).toEqual([0, 1]);
    client.close();
  });

  it("retains its logical owner while application heartbeats time out on a progressing carrier", async () => {
    const phases: string[] = [];
    const { client, queue } = await connected({
      heartbeatMs: 20,
      heartbeatTimeoutMs: 40,
      backoffMs: () => 0,
      onDiagnostic(event) {
        if (event.kind === "connection" && typeof event.detail.phase === "string") phases.push(event.detail.phase);
      },
    });
    const owner = client.logicalConnectionId;
    try {
      // The fixture still accepts encrypted records and channel controls. Only
      // application replies stall; this must not masquerade as physical loss.
      queue.latest().silenceRpc();
      await waitFor(() => phases.includes("application-heartbeat-delayed"), 500);
      await waitFor(() => queue.latest().sent.filter(message => message.type === "protocol.identity").length >= 3, 500);
      expect(client.connectionState).toBe("ready");
      expect(queue.sockets).toHaveLength(1);
      expect(client.logicalConnectionId).toBe(owner);
    } finally {
      client.close();
    }
  });

  it("keeps a healthy carrier ready across heartbeat probes", async () => {
    const { client, socket } = await connected({ heartbeatMs: 15 });
    await waitFor(
      () =>
        socket.sent.filter((message) => message.type === "protocol.identity").length >= 3,
      500,
    );
    expect(client.connectionState).toBe("ready");
    client.close();
  });

  it("reconnects immediately when the page returns while reconnecting", async () => {
    const { client, queue } = await connected({ backoffMs: () => 3_600_000 });
    queue.latest().close(1006, "lost");
    await waitFor(() => client.connectionState === "reconnecting");
    expect(queue.sockets.length).toBe(1);

    document.dispatchEvent(new Event("visibilitychange"));
    await waitFor(() => queue.sockets.length === 2);
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");
    client.close();
  });

  it("resets backoff after a stable interval even when the page ran no timers", async () => {
    let clock = 1_000_000;
    const attempts: number[] = [];
    const { client, queue } = await connected({
      now: () => clock,
      backoffMs: (attempt) => {
        attempts.push(attempt);
        return 0;
      },
    });

    queue.latest().close(1006, "lost");
    await waitFor(() => queue.sockets.length === 2);
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");

    // iOS froze the page right after it reconnected: the 30s grace elapsed on
    // the wall clock while no timer could fire.
    clock += 31_000;
    queue.latest().close(1006, "lost after suspension");
    await waitFor(() => queue.sockets.length === 3);

    expect(attempts).toEqual([0, 0]);
    client.close();
  });

  it("starts a fresh connection after a suspended carrier closes", async () => {
    let clock = 1_000_000;
    const events: ClientDiagnosticEvent[] = [];
    const { client, queue } = await connected({
      now: () => clock,
      onDiagnostic: (event) => events.push(event),
    });

    clock += 10 * 60_000;
    queue.latest().close(1006, "suspended for ten minutes");
    await waitFor(() => queue.sockets.length === 2);
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");

    expect(queue.sockets.length).toBe(2);
    expect(events.some((event) => event.detail.phase === "resume-skipped")).toBe(false);
    client.close();
  });

  it("reconnects once with normal backoff when the daemon lost the old connection", async () => {
    const attempts: number[] = [];
    const events: ClientDiagnosticEvent[] = [];
    const { client, queue } = await connected({
      backoffMs: (attempt) => {
        attempts.push(attempt);
        return 0;
      },
      onDiagnostic: (event) => events.push(event),
    });

    queue.latest().close(1006, "lost");
    await waitFor(() => queue.sockets.length === 2);
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();

    await waitFor(() => client.connectionState === "ready");

    expect(attempts).toEqual([0]);
    expect(queue.sockets).toHaveLength(2);
    expect(events.some((event) => event.detail.cause === "session-lost")).toBe(false);
    client.close();
  });

  it("clears finite-read state before a replacement daemon becomes ready without a watch", async () => {
    const { client, queue, socket } = await connected();
    const pageKey = "directory.page";
    const ready = vi.fn();
    const stop = client.onStateChange(state => {
      if (state === "ready") {
        const cache = sourceScopeCache(client);
        ready(cache.instance, cache.objects.size, scopeQueryCursor(cache, pageKey));
      }
    });
    catalogSources.set(client, { pages: { active: () => true, accepted: vi.fn() } });
    try {
      const page = readSessionPage(client, { workspaceId: null, cursor: null, limit: 10 }, false, undefined, {
        key: pageKey, prefix: pageKey, expectedCursor: null,
      });
      await waitFor(() => socket.sent.some(message => message.type === "session.page"));
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [{
        workspaceId: null, catalogRevision: 8, nextCursor: "expired", rows: [
          { summary: { id: "previous", workspaceId: "w" }, active: false, version: "v8" },
        ],
      }]]]));
      await expect(page).resolves.toMatchObject({ nextCursor: "expired" });
      const cache = sourceScopeCache(client);
      expect(cache.instance).toBe(client.identity?.daemonInstanceId);
      expect(cache.objects.has(sessionObject("w", "previous"))).toBe(true);
      expect(scopeQueryCursor(cache, pageKey)).toBe("expired");

      queue.latest().close(1012, "daemon replaced");
      await waitFor(() => queue.sockets.length === 2);
      const replacement = queue.latest();
      replacement.open();
      await waitFor(() => replacement.sent.some(message => message.type === "hello"));
      replacement.acceptHandshake(undefined, { daemonInstanceId: "replacement-daemon" });
      await waitFor(() => client.connectionState === "ready");

      expect(ready).toHaveBeenCalledExactlyOnceWith("replacement-daemon", 0, undefined);
    } finally {
      stop();
      catalogSources.delete(client);
      client.close();
    }
  });

  it("restarts backoff when the page returns shortly before the carrier drops", async () => {
    const attempts: number[] = [];
    const { client, queue } = await connected({
      backoffMs: (attempt) => {
        attempts.push(attempt);
        return 0;
      },
    });
    queue.latest().close(1012, "restart");
    await waitFor(() => queue.sockets.length === 2);
    queue.latest().open();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "hello"));
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "ready");

    document.dispatchEvent(new Event("visibilitychange"));
    queue.latest().close(1006, "carrier died while the page was frozen");
    await waitFor(() => queue.sockets.length === 3);

    expect(attempts).toEqual([0, 0]);
    client.close();
  });

  it("renews Hosted authorization by remaining grant, not on a fixed 30s cadence", () => {
    const now = Date.parse("2026-09-26T00:00:00Z");
    const at = (ms: number) => new Date(now + ms).toISOString();
    expect(authorizationRenewalDelay(at(86_400_000), now)).toBe(43_200_000);
    expect(authorizationRenewalDelay(at(60_000), now)).toBe(30_000);
    expect(authorizationRenewalDelay(at(20_000), now)).toBe(5_000);
    expect(authorizationRenewalDelay(at(-5_000), now)).toBe(1000);
    expect(authorizationRenewalDelay(undefined, now)).toBe(30_000);
  });

  it("settles a fake peer reply that races with closing the carrier", async () => {
    const { client, socket } = await connected();
    const pending = client.readScope<unknown[]>("agents");
    await waitFor(() => socket.sent.some((message) => message.type === "agents"));

    socket.replyScope(socket.lastOf("agents").id, new Map([["agents", []]]));
    client.close();

    await pending.catch(() => undefined);
    // Logical close allows one second to deliver the authenticated terminal frame.
    await waitFor(() => socket.closed, 2000);
    expect(socket.closed).toBe(true);
  });
});

describe("RPC exchanges are independent logical streams", () => {
  it("rejects a completed finite page when its carrier retires before delivery", async () => {
    let peer: FakeSocket | undefined;
    const { client, socket, queue } = await connected({
      onDiagnostic: ({ detail }) => {
        if (detail.operation !== "session.page" || detail.phase !== "finish" || detail.outcome !== "ok") return;
        const retiring = peer;
        peer = undefined;
        retiring?.close(1006, "carrier lost after reading the page");
      },
    });
    peer = socket;
    const request = { workspaceId: "w", cursor: null, limit: 10 };
    const old = { summary: { id: "s", workspaceId: "w", title: "superseded" } };
    const fresh = { summary: { ...old.summary, title: "confirmed" } };
    const key = sessionObject("w", "s");
    const cache = sourceScopeCache(client);
    const reply = (carrier: FakeSocket, row: typeof old) => carrier.replyScope(carrier.lastOf("session.page").id,
      new Map([["pages", [{ workspaceId: request.workspaceId, rows: [row], catalogRevision: 6 }]]]));
    try {
      const page = expect(readSessionPage(client, request, false)).rejects.toBeInstanceOf(ConnectionOutcomeUnknownError);
      await waitFor(() => socket.sent.some(message => message.type === "session.page"));
      reply(socket, old);
      await page;
      expect(cache.objects.has(key)).toBe(false);

      await vi.waitFor(() => expect(queue.latest()).not.toBe(socket));
      const replacement = queue.latest();
      replacement.open();
      await waitFor(() => replacement.sent.some(message => message.type === "hello"));
      replacement.acceptHandshake();
      await waitFor(() => client.connectionState === "ready");
      const confirmed = readSessionPage(client, request, false);
      await waitFor(() => replacement.sent.some(message => message.type === "session.page"));
      reply(replacement, fresh);
      await confirmed;
      expect(cache.objects.get(key)).toEqual(fresh);
    } finally {
      client.close();
    }
  });

  it("queues work until authenticated, then resolves concurrent replies out of order", async () => {
    const proof = localProof();
    const queue = socketQueue({ secret: proof.proof, identity: localIdentity });
    const client = new Client({
      url: "ws://127.0.0.1:42123/ws",
      localServerProof: proof,
      socketFactory: queue.factory,
      rtcEnabled: false,
    });
    const first = client.readScope<unknown[]>("agents");
    const second = client.readScope("workspace-list");
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => queue.latest().sent.some((message) => message.type === "workspace-list"));

    const agent = queue.latest().lastOf("agents");
    const workspace = queue.latest().lastOf("workspace-list");
    queue.latest().replyScope(workspace.id, new Map([["workspaces", []]]));
    queue.latest().replyScope(agent.id, new Map([["agents", []]]));

    expect(await second).toEqual([]);
    expect(await first).toEqual([]);
    client.close();
  });

  it("does not replay a request whose outcome became unknown", async () => {
    const diagnostics: Array<{ kind: string; detail: Record<string, unknown> }> = [];
    const { client, socket } = await connected({
      onDiagnostic: (event) => diagnostics.push(event),
    });
    const request = client.readScope<unknown[]>("agents");
    await waitFor(() => socket.sent.some((message) => message.type === "agents"));
    socket.close(1006, "injected response loss");

    await expect(request).rejects.toBeInstanceOf(ConnectionOutcomeUnknownError);
    expect(socket.sent.filter(message => message.type === "agents")).toHaveLength(1);
    const finish = diagnostics.find(
      (event) =>
        event.kind === "operation" &&
        event.detail.operation === "agents" &&
        event.detail.phase === "finish",
    );
    expect(finish?.detail.outcome).toBe("ConnectionOutcomeUnknownError");
    expect(finish?.detail).toMatchObject({
      closeCode: 1006,
      hasCloseReason: true,
    });
    const error = diagnostics.find(
      (event) => event.kind === "error" && event.detail.operation === "agents",
    );
    expect(error?.detail).toMatchObject({
      errorName: "ConnectionOutcomeUnknownError",
      operation: "agents",
      closeCode: 1006,
      hasCloseReason: true,
    });
    expect(error?.detail.message).toBeUndefined();
    client.close();
  });

  it("clears retained scope data when access is denied after closing", async () => {
    const { client } = await connected();
    const cache = sourceScopeCache(client);
    const key = "directory.page";
    cache.version = "1";
    confirmScopeReadBatch(cache, [{ key, page: { revision: 1, rows: [["session-1", { id: "session-1" }]] } }], {
      version: "1", query: { key, nextCursor: "next" },
    });
    const readIsCurrent = scopeReadFence(cache, key);

    client.close();
    expect(cache.objects.get("session-1")).toEqual({ id: "session-1" });
    expect(scopeQueryCursor(cache, key)).toBe("next");
    expect(cache.version).toBe("1");
    expect(readIsCurrent()).toBe(true);

    client.close("denied");
    expect(cache.objects.has("session-1")).toBe(false);
    expect(scopeQueryCursor(cache, key)).toBeUndefined();
    expect(cache.version).toBeUndefined();
    expect(readIsCurrent()).toBe(false);
  });

  it("maps one response error without closing unrelated streams", async () => {
    const { client, socket } = await connected();
    const denied = client.readScope<unknown[]>("agents");
    const healthy = client.readScope("workspace-list");
    await waitFor(() => socket.sent.some((message) => message.type === "workspace-list"));
    socket.fail(socket.lastOf("agents").id, "forbidden", "not yours");
    socket.replyScope(socket.lastOf("workspace-list").id, new Map([["workspaces", []]]));

    await expect(denied).rejects.toMatchObject({
      detail: { code: "forbidden", message: "not yours" },
    });
    await expect(healthy).resolves.toEqual([]);
    expect(client.connectionState).toBe("ready");
    client.close();
  });

  it("bounds offline queues and applies per-exchange deadlines", async () => {
    // Keep the 5ms deadline, but do not spend it on real crypto scheduling
    // during protocol.identity. Advance time only for the exchange under test.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    let offline: Client | undefined;
    let client: Client | undefined;
    const diagnostics: ClientDiagnosticEvent[] = [];
    try {
      offline = new Client({
        url: "ws://127.0.0.1:1/ws",
        localServerProof: localProof(),
        maxQueuedRequests: 1,
        maxQueueAgeMs: 5,
        onDiagnostic: event => diagnostics.push(event),
        rtcEnabled: false,
      });
      const waiting = offline.readScope<unknown[]>("agents");
      await expect(offline.readScope<unknown[]>("agents")).rejects.toBeInstanceOf(
        ClientQueueFullError,
      );
      await expect(offline.readScope<unknown[]>("agents", "x".repeat(MAX_RPC_BODY_BYTES)))
        .rejects.toBeInstanceOf(ClientRequestTooLargeError);
      const queueExpired = expect(waiting).rejects.toBeInstanceOf(ClientRequestTimeoutError);
      await vi.advanceTimersByTimeAsync(5);
      await queueExpired;
      const admission = diagnostics.filter(event => event.kind === "operation").map(event => event.detail);
      expect(admission.map(event => event.outcome)).toEqual(["queue-full", "too-large", "queue-timeout"]);
      expect(admission.every(event => event.operation === "agents" && Number(event.requestBytes) > 0)).toBe(true);
      expect(new Set(admission.map(event => event.requestId)).size).toBe(3);
      offline.close();

      const ready = await connected({ requestTimeoutMs: 5 });
      client = ready.client;
      const unanswered = client.readScope<unknown[]>("agents");
      const finished = vi.fn();
      void unanswered.then(finished, finished);
      const expired = expect(unanswered).rejects.toBeInstanceOf(ClientRequestTimeoutError);
      await waitFor(() => ready.socket.sent.some((message) => message.type === "agents"));
      await vi.advanceTimersByTimeAsync(4);
      expect(finished).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(1);
      await expired;
      expect(client.connectionState).toBe("ready");
    } finally {
      client?.close(); offline?.close();
      vi.useRealTimers();
    }
  });

  it("emits correlated operation evidence without request bodies", async () => {
    const diagnostics: Array<{ kind: string; detail: Record<string, unknown> }> = [];
    const { client, socket } = await connected({
      onDiagnostic: (event) => diagnostics.push(event),
    });
    const call = client.readScope("file-tree", { workspaceId: "workspace-1", path: "r_root/docs", depth: 2 });
    await waitFor(() => socket.sent.some(message => message.type === "file-tree"));
    socket.replyScope(socket.lastOf("file-tree").id, new Map<string, unknown>([
      ["root", "r_root/docs"],
      ["node/r_root/docs", { name: "docs", path: "r_root/docs", isDir: true }],
      ["children/r_root/docs", []],
    ]));
    await call;

    const operation = diagnostics.filter(
      (event) => event.kind === "operation" && event.detail.operation === "file.tree",
    );
    expect(operation.map((event) => event.detail.phase)).toEqual(["start", "finish"]);
    expect(operation[0]?.detail.requestId).toBe(operation[1]?.detail.requestId);
    expect(operation[1]?.detail.outcome).toBe("ok");
    expect(operation[0]?.detail).toMatchObject({
      workspaceId: "workspace-1",
      path: "r_root/docs",
      transport: "websocket",
    });
    expect(JSON.stringify(operation)).not.toContain("children");
    client.close();
  });

  it("retrieves the daemon's typed bounded diagnostic snapshot", async () => {
    const { client, socket } = await connected();
    const pending = client.readScope("diagnostics.snapshot");
    await waitFor(() => socket.sent.some((message) => message.type === "diagnostics.snapshot"));
    socket.replyScope(socket.lastOf("diagnostics.snapshot").id, new Map([["diagnostics", {
        version: 1,
        daemonVersion: "0.1.0",
        capturedAt: "2026-08-13T00:00:00.000Z",
        os: "linux",
        arch: "x86_64",
        uptimeSeconds: 42,
        hubState: "unpaired",
        remoteState: "disabled",
        droppedEvents: 0,
        events: [],
    }]]));
    await expect(pending).resolves.toMatchObject({ version: 1, uptimeSeconds: 42 });
    client.close();
  });
});

describe("events, Preview and RTC use the same endpoint abstraction", () => {
  it("opens timeline history on the control connection when the body connection has a different instance", async () => {
    const { client, queue, socket } = await connected({ bulk: { url: "ws://127.0.0.1:42124/ws" } });
    try {
      await waitFor(() => queue.sockets.length === 2);
      const body = queue.latest();
      body.open();
      await waitFor(() => body.sent.some(message => message.type === "hello"));
      body.acceptHandshake(undefined, { daemonInstanceId: "body-replacement" });
      const owner = await client.prepareDataChannel();
      expect(owner.identity?.daemonInstanceId).toBe("body-replacement");

      const opening = client.stream({
        method: "live", timeline: { sessionId: "s1" }, onEvent: vi.fn(), onSnapshot: vi.fn(),
      });
      await waitFor(() => socket.sent.some(message => message.type === "live"));
      const snapshot = {
        seq: 4, items: [{ type: "assistantMessage", id: "confirmed", text: "history" }], summary: { id: "s1" },
      };
      socket.reply(socket.lastOf("live").id, { type: "history", data: snapshot as never }, snapshot.seq - 1);
      await expect(opening).resolves.toMatchObject({ ...snapshot, source: client.identity?.daemonInstanceId });
      expect(body.sent.some(message => message.type === "live")).toBe(false);
      expect(timelineNarrative(client, "s1").items).toEqual(snapshot.items);
    } finally {
      client.close();
    }
  });

  it("delivers encrypted live updates once after a synchronized snapshot", async () => {
    const { client, socket } = await connected();
    const seen: TimelineUpdate[] = [];
    const turns: (string | null | undefined)[] = [];
    const bodies: unknown[] = [];
    const phases: string[] = [];
    const subscribing = client.stream({
      method: "live", timeline: { sessionId: "s1" },
      onEvent: (event) => {
        phases.push(`event:${event.seq}`);
        seen.push(event);
        turns.push(timelineExecution(client, "s1")?.activeTurn);
        bodies.push(timelineNarrative(client, "s1").items);
      },
      onSnapshot: (snapshot, initial) => {
        phases.push(`${initial ? "initial" : "recovered"}:${snapshot.seq}`);
        bodies.push(timelineNarrative(client, "s1").items);
      },
    });
    await waitFor(() => socket.sent.some((message) => message.type === "live"));
    clearHistory(client, ["other-session"]);
    identifyScopeCache(sourceScopeCache(client), client.identity?.daemonInstanceId);
    const snapshot = { seq: 4, items: [{ type: "assistantMessage", id: "confirmed", text: "history" }], summary: { id: "s1" } };
    socket.reply(socket.lastOf("live").id, {
      type: "history",
      data: snapshot as never,
    }, snapshot.seq - 1);
    await expect(subscribing).resolves.toMatchObject(snapshot);
    expect(timelineNarrative(client, "s1").items).toEqual(snapshot.items);
    const item = { type: "assistantMessage", id: "a1", text: "hello" } as const;
    const event: TimelineUpdate = {
      seq: 5,
      sessionId: "s1",
      event: {
        type: "item",
        turnId: "t1",
        item,
      },
    };
    socket.event("s1", { type: "turnStarted", turnId: "settled", startedAtMs: 1 });
    socket.event("s1", event.event);
    await waitFor(() => seen.length === 1);
    expect(seen).toEqual([event]);
    expect(phases).toEqual(["initial:4", "event:5"]);
    expect(bodies).toEqual([snapshot.items, [...snapshot.items, item]]);
    socket.event("s1", { type: "turnStarted", turnId: "next", startedAtMs: 2, turnModelId: "exact-model" });
    await waitFor(() => seen.length === 2);
    expect(turns).toEqual([null, "next"]);
    expect(timelineExecution(client, "s1")).toMatchObject({ status: "running", activeTurnModelId: "exact-model" });
    client.close();
  });

  it("coalesces reconnect notifications while the live source already owns history", async () => {
    const { client, socket } = await connected();
    const onEvent = vi.fn(), onSnapshot = vi.fn();
    const opens = () => socket.sent.filter(message => message.type === "live");
    try {
      const opening = client.stream({ method: "live", timeline: { sessionId: "s1" }, onEvent, onSnapshot });
      await waitFor(() => opens().length === 1);
      const subscription = client["subscriptions"].get("s1")!;
      await client["fillGap"](subscription);
      expect(opens()).toHaveLength(1);
      socket.reply(opens()[0]!.id, {
        type: "history", data: { seq: 4, items: [], summary: { id: "s1" } } as never,
      });
      await opening;

      let settled = false;
      const recovery = client["fillGap"](subscription).then(() => { settled = true; });
      await waitFor(() => settled || opens().length > 1);
      expect(opens()).toHaveLength(1);
      await recovery;

      socket.event("s1", { type: "turnStarted", turnId: "t1", startedAtMs: 1 });
      await waitFor(() => onEvent.mock.calls.length === 1);
      expect(onSnapshot).toHaveBeenCalledTimes(1);
      expect(onEvent.mock.calls[0]![0]).toMatchObject({ seq: 5, sessionId: "s1" });

      client["closeLive"](subscription);
      const restoring = client["fillGap"](subscription);
      await waitFor(() => opens().length === 2);
      await client["fillGap"](subscription);
      expect(opens()).toHaveLength(2);
      socket.reply(opens()[1]!.id, {
        type: "history", data: { seq: 5, items: [], summary: { id: "s1" } } as never,
      });
      await restoring;
      expect(onSnapshot.mock.calls.map(([, initial]) => initial)).toEqual([true, false]);
    } finally {
      client.close();
    }
  });

  it("releases view observers if the live selection retires during registration", async () => {
    const { client, socket } = await connected();
    const controller = new AbortController();
    const stopViews = vi.fn();
    try {
      const opening = client.stream({
        method: "live", timeline: { sessionId: "s1" }, signal: controller.signal,
        onEvent: vi.fn(),
        observeViews: () => {
          controller.abort();
          return stopViews;
        },
      });
      const settled = opening.catch(error => error);
      await waitFor(() => socket.sent.some(message => message.type === "live"));
      socket.reply(socket.lastOf("live").id, {
        type: "history", data: { seq: 4, items: [], summary: { id: "s1" } } as never,
      });
      const result = await settled;
      expect(stopViews).toHaveBeenCalledOnce();
      expect(result).toMatchObject({ name: "AbortError" });
      expect(client["subscriptions"].has("s1")).toBe(false);
    } finally {
      client.close();
    }
  });

  it("retires live ownership as soon as the carrier disconnects", async () => {
    const { client, queue, socket } = await connected({ backoffMs: () => 60_000 });
    try {
      const opening = client.stream({ method: "live", timeline: { sessionId: "s1" }, onEvent: vi.fn() });
      await waitFor(() => socket.sent.some(message => message.type === "live"));
      socket.reply(socket.lastOf("live").id, {
        type: "history", data: { seq: 4, items: [], summary: { id: "s1" } } as never,
      });
      await opening;
      const { current } = client["subscriptions"].get("s1")!.streams!;
      expect(current()).toBe(true);

      socket.close(1012, "interrupted before a replacement");
      expect(client.connectionState).toBe("reconnecting");
      expect(queue.sockets).toHaveLength(1);
      expect(current()).toBe(false);
    } finally {
      client.close();
    }
  });

  it("rejects history older than the live stream's admission revision", async () => {
    const { client, socket } = await connected();
    const opening = client.stream({
      method: "live", timeline: { sessionId: "s1" },
      onEvent: () => { throw new Error("the unconfirmed live stream delivered an update"); },
      onSnapshot: () => {},
    });
    const rejected = expect(opening).rejects.toThrow("invalid live history revision");
    await waitFor(() => socket.sent.some((message) => message.type === "live"));
    socket.reply(socket.lastOf("live").id, {
      type: "history", data: { seq: 4, items: [], summary: { id: "s1" } } as never,
    }, 5);
    await rejected;
    client.close();
  });

  it.each(["read", "confirmation"])("rejects live admission history invalidated during %s", async phase => {
    const { client, socket } = await connected();
    const onEvent = vi.fn();
    const stopCache = subscribeScopeCache(sourceScopeCache(client), () => {
      if (phase === "confirmation" && timelineNarrative(client, "s1").items.length) clearHistory(client, ["s1"]);
    });
    try {
      const opening = client.stream({
        method: "live", timeline: { sessionId: "s1" }, onEvent, onSnapshot: () => {},
      });
      const rejected = expect(opening).rejects.toThrow(`live history invalidated during ${phase}`);
      await waitFor(() => socket.sent.some(message => message.type === "live"));
      if (phase === "read") clearHistory(client, ["s1"]);
      socket.reply(socket.lastOf("live").id, {
        type: "history", data: {
          seq: 5, items: [{ type: "assistantMessage", id: "stale", text: "old" }], summary: { id: "s1" },
        } as never,
      }, 4);
      await rejected;
      expect(onEvent).not.toHaveBeenCalled();
      expect(timelineNarrative(client, "s1").items).toEqual([]);
    } finally {
      stopCache();
      client.close();
    }
  });

  it("streams exact Preview bytes and preserves typed failures", async () => {
    const { client, socket } = await connected();
    const bytes = new TextEncoder().encode("# hello");
    const preview = fetchPreview(client, "workspace-1", "r_project/docs/readme.md");
    await waitFor(() => socket.sent.some((message) => message.type === "asset.preview"));
    const exchange = socket.lastOf("asset.preview");
    expect(exchange.payload).toEqual({
      source: {
        kind: "workspaceFile",
        workspaceHandle: "workspace-1",
        path: "r_project/docs/readme.md",
      },
      diagnosticId: expect.stringMatching(/^preview_/),
    });
    socket.respondExchange(exchange.id, 200, {
      version: "0123456789abcdef0123456789abcdef",
      kind: "markdown",
      mediaType: "text/markdown",
      sourceBytes: bytes.byteLength,
    }, bytes);
    const result = await preview;
    expect(Array.from(result.bytes)).toEqual(Array.from(bytes));
    expect(result.transfer).toMatchObject({
      transport: "websocket",
      responseBytes: bytes.byteLength,
      chunkCount: 1,
      largestChunkBytes: bytes.byteLength,
    });
    expect(result.transfer.elapsedMs).toBeGreaterThanOrEqual(0);
    expect(result.transfer.firstByteMs).not.toBeNull();
    expect(result.transfer.transferMs).toBeGreaterThanOrEqual(0);
    if (result.transfer.averageBytesPerSecond !== null) {
      expect(Number.isFinite(result.transfer.averageBytesPerSecond)).toBe(true);
      expect(result.transfer.averageBytesPerSecond).toBeGreaterThan(0);
    }

    const missing = fetchPreview(client, "workspace-1", "r_project/gone.png");
    await waitFor(() => socket.lastOf("asset.preview").id !== exchange.id);
    socket.respondExchange(socket.lastOf("asset.preview").id, 404, {
      error: "notFound",
      limitBytes: 64 * 1024 * 1024,
    });
    await expect(missing).rejects.toBeInstanceOf(AssetPreviewError_);
    client.close();
  });

  it("requires an advertised image capability and rejects a full-size answer to a thumbnail request", async () => {
    const old = await connected();
    await expect(fetchPreview(old.client, "workspace-1", "r_root/picture.png", "image-128"))
      .rejects.toThrow("不支持图片缩略图");
    expect(old.socket.sent.filter((message) => message.type === "asset.preview")).toHaveLength(0);
    old.client.close();

    const { client, socket } = await connected({}, ["asset.preview.image.v1"]);
    const preview = fetchPreview(client, "workspace-1", "r_root/picture.png", "image-128");
    await waitFor(() => socket.sent.some((message) => message.type === "asset.preview"));
    const exchange = socket.lastOf("asset.preview");
    expect(exchange.payload?.representation).toBe("image-128");
    socket.respondExchange(exchange.id, 200, {
      version: "0123456789abcdef0123456789abcdef",
      kind: "image",
      mediaType: "image/png",
      sourceBytes: 7_259_740,
    }, new Uint8Array([1, 2, 3]));
    await expect(preview).rejects.toThrow("requested image representation");

    const valid = fetchPreview(client, "workspace-1", "r_root/picture.png", "image-128");
    await waitFor(() => socket.lastOf("asset.preview").id !== exchange.id);
    socket.respondExchange(socket.lastOf("asset.preview").id, 200, {
      version: "0123456789abcdef0123456789abcdef",
      kind: "image",
      mediaType: "image/png",
      sourceBytes: 7_259_740,
      representation: "image-128",
      width: 128,
      height: 64,
    }, new Uint8Array([1, 2, 3]));
    expect((await valid).bytes.byteLength).toBe(3);
    client.close();
  });

  it("reports a failed Preview read without automatically starting another read", async () => {
    const { client, socket } = await connected({}, ["asset.preview.image.v1"]);
    const pending = fetchPreview(client, "workspace-1", "r_root/picture.png", "image-128");
    await waitFor(() => socket.sent.some(message => message.type === "asset.preview"));
    socket.close(1006, "injected loss after Preview was sent");
    await expect(pending).rejects.toBeInstanceOf(Error);
    expect(socket.sent.filter(message => message.type === "asset.preview")).toHaveLength(1);
    client.close();
  });

  it("cancels a thumbnail while waiting for its response", async () => {
    const { client, socket } = await connected({}, ["asset.preview.image.v1"]);
    const abort = new AbortController();
    const pending = fetchPreview(client, "workspace-1", "r_root/picture.png", "image-128", abort.signal);
    await waitFor(() => socket.sent.some(message => message.type === "asset.preview"));
    abort.abort();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
    expect(socket.sent.filter(message => message.type === "asset.preview")).toHaveLength(1);
    client.close();
  });

  it.each([false, true])("never disposes the active endpoint as an RTC candidate (canceled: %s)", async canceled => {
    vi.stubGlobal("RTCPeerConnection", class {});
    const secret = "r".repeat(64);
    const queue = socketQueue({
      secret,
      identity: {
        machineId: "m_remote",
        fingerprint: "FP-REMOTE",
        transport: "forwarded",
        rtcSupported: true,
      },
    });
    const closeCandidate = vi.fn();
    let release!: () => void;
    const candidate = new Promise<void>(resolve => { release = resolve; });
    const finished = vi.fn();
    const rtcFactory = vi.fn<NonNullable<ClientOptions["rtcFactory"]>>(async base => {
      await candidate;
      return { endpoint: base, peer: {} as RTCPeerConnection, close: closeCandidate };
    });
    const client = new Client({
      url: "wss://relay.example/fabric/v2",
      channelCredential: { capabilityId: "cap-1", secret },
      socketFactory: queue.factory,
      rtcFactory,
      rtcEnabled: true,
      onDiagnostic: ({ detail }) => {
        if (detail.operation === "rtc.negotiate" && detail.phase === "finish") finished();
      },
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => rtcFactory.mock.calls.length === 1);
    if (canceled) client.setRtcEnabled(false);
    release();
    await waitFor(() => finished.mock.calls.length === 1);
    expect(client.rtcState).toBe(canceled ? "disabled" : "failed");
    expect(rtcFactory).toHaveBeenCalledTimes(1);
    expect(rtcFactory.mock.calls[0]?.[3]).toEqual({ policy: "relay-allowed" });
    expect(client.connectionState).toBe("ready");
    expect(closeCandidate).not.toHaveBeenCalled();
    client.setRtcEnabled(false);
    expect(client.rtcState).toBe("disabled");
    client.close();
  });

  it("forwards RTC peer lifecycle details as rtc diagnostics", async () => {
    vi.stubGlobal("RTCPeerConnection", class {});
    const secret = "r".repeat(64);
    const queue = socketQueue({
      secret,
      identity: {
        machineId: "m_remote",
        fingerprint: "FP-REMOTE",
        transport: "forwarded",
        rtcSupported: true,
      },
    });
    const diagnostics: Array<{ kind: string; detail: Record<string, unknown> }> = [];
    let peerDiagnostic: ((detail: ClientDiagnosticDetail) => void) | undefined;
    const rtcFactory = vi.fn(
      async (
        base,
        _diagnosticId?: string,
        onDiagnostic?: (detail: ClientDiagnosticDetail) => void,
      ) => {
        peerDiagnostic = onDiagnostic;
        return {
          endpoint: base,
          peer: {} as RTCPeerConnection,
          close() {},
        };
      },
    );
    const client = new Client({
      url: "wss://relay.example/fabric/v2",
      channelCredential: { capabilityId: "cap-1", secret },
      socketFactory: queue.factory,
      rtcFactory,
      rtcEnabled: true,
      onDiagnostic: (event) => diagnostics.push(event),
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.rtcState === "failed");

    expect(peerDiagnostic).toBeTypeOf("function");
    peerDiagnostic!({ diagnosticId: "rtc_1", iceConnectionState: "checking" });
    const rtc = diagnostics.find(
      (event) => event.kind === "rtc" && "iceConnectionState" in event.detail,
    );
    expect(rtc?.detail.iceConnectionState).toBe("checking");
    client.close();
  });

  it("keeps the failing RTC phase so settings can show more than 直连失败", async () => {
    vi.stubGlobal("RTCPeerConnection", class {});
    const { RtcUpgradeError } = await import("../dataplane/rtc");
    const secret = "r".repeat(64);
    const queue = socketQueue({
      secret,
      identity: {
        machineId: "m_remote",
        fingerprint: "FP-REMOTE",
        transport: "forwarded",
        rtcSupported: true,
      },
    });
    const rtcFactory = vi.fn(async () => {
      throw new RtcUpgradeError("channel", new Error("RTC DataChannel did not open"));
    });
    const client = new Client({
      url: "wss://relay.example/fabric/v2",
      channelCredential: { capabilityId: "cap-1", secret },
      socketFactory: queue.factory,
      rtcFactory,
      rtcEnabled: true,
    });
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.rtcState === "failed");
    expect(client.rtcFailure).toMatchObject({
      phase: "channel",
      message: "RTC DataChannel did not open",
    });
    expect(client.rtcFailure?.durationMs).toBeGreaterThanOrEqual(0);
    client.close();
  });
});
