import { MachineSummaryDirectory } from "../workspace/directory";
import { MachineConnections } from "./machine-connections";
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
import { timelineExecution } from "./history-cache";
import { applySyncPart, confirmSyncBase, scopeQueryKey } from "./sync";
import { confirmScopeObject, confirmScopeReadBatch, identifySourceScopeCache, retireScopeReads, scopeQueryCursor, scopeReadFence, sourceScopeCache, subscribeScopeCache, updateScopeObjects, type ScopeCache } from "./scope-cache";
import { catalogSources, clearHistory, confirmHistorySnapshot, confirmRoundPage, historyFor, loadRoundTrunks, readBlobObjects, readSessionPage, sessionObject, timelineNarrative, updateTimelineNarrative } from "./scopes";

describe("directory state updates", () => {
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

      stopFirst();
      expect(right.snapshot()?.get("root")).toBe("old");
      stopSecond();
      expect(right.snapshot()).toBeUndefined();

      stopReopened = right.subscribe(() => {});
      await waitFor(() => watches().length === 2);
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
    expect(confirmScopeObject(sourceScopeCache(client), key, 7, newer, client.identity?.daemonInstanceId)).toBe(true);
    const scope = client.watchScope("directory");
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
    } finally {
      stop();
      client.close();
    }
  });

  it("delivers the selected directory value and its rows from one cache cut", async () => {
    const { client, socket } = await connected();
    const key = sessionObject("w", "s");
    const cache = sourceScopeCache(client);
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
      identifySourceScopeCache(client, "replacement");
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
      identifySourceScopeCache(client, "replacement");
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
    const retire = vi.fn(() => retireScopeReads(cache, key));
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
    const older = { summary: { id: "s", workspaceId: "w", title: "old" } }, newer = { summary: { id: "s", workspaceId: "w", title: "new" } };
    const cache: ScopeCache = { objects: new Map(), version: "6" };
    const scope = client.watchScope("directory", { cache });
    const stop = scope.subscribe(() => {});
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const id = socket.lastOf("sync").id;
      const read = readSessionPage(client, { workspaceId: "w", cursor: null, limit: 10 }, false);
      await waitFor(() => socket.sent.some(message => message.type === "session.page"));
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [{ workspaceId: "w", rows: [newer], catalogRevision: 8 }]]]));
      const page = await read;
      socket.replyScope(id, new Map([[key, older]]), "7");
      await scope.ready();
      expect(scope.snapshot()?.get(key)).toBe(page.rows[0]);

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
      expect(first.snapshot()?.trunks).toEqual([{ index: 0, note: "first" }]);
      expect(second.snapshot()?.trunks).toEqual([{ index: 0, note: "second" }]);
      const confirmed = { index: 0, note: "finite read" };
      const extra = '["trunks",1]';
      const finite = client.readScope("round.trunk.list", { sessionId: "first" });
      await waitFor(() => finiteReads().length === 1);
      socket.replyScope(finiteReads()[0]!.id, rows("first", confirmed).set(extra, { index: 1 }), "2");
      await expect(finite).resolves.toMatchObject({ trunks: [confirmed] });
      updateTimelineNarrative(cache, "first", () => ({ items: [{ type: "assistantMessage", id: "history", text: "confirmed" }] }));

      stopFirst();
      expect(first.snapshot()?.trunks).toEqual([{ index: 0, note: "first" }]);
      const late = client.readScope("round.trunk.list", { sessionId: "first" });
      await waitFor(() => finiteReads().length === 2);
      stopShared();
      expect(first.snapshot()).toBeUndefined();
      expect(second.snapshot()?.trunks).toEqual([{ index: 0, note: "second" }]);
      expect(timelineNarrative(client, "first").items).toMatchObject([{ id: "history" }]);

      stopReopened = first.subscribe(() => {});
      await waitFor(() => requests().length === 3);
      expect(requests()[2]?.payload).toMatchObject({ sessionId: "first" });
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

  it("admits finite reads and conditional replies through one authenticated row cache", async () => {
    const { client, socket } = await connected();
    const key = sessionObject("w", "s"), request = { workspaceId: "w", cursor: null, limit: 10 };
    const confirmed = { summary: { id: "s", workspaceId: "w", title: "edited" }, active: false, version: "edit" };
    const old = { ...confirmed, summary: { ...confirmed.summary, title: "old" } };
    const cache = sourceScopeCache(client);
    confirmScopeObject(cache, key, 8, confirmed, client.identity?.daemonInstanceId);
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
      retireScopeReads(cache, "directory.page");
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
    const cache = sourceScopeCache(client);
    const scope = client.watchScope("directory", { queryCursor: { key: "directory.page", objectKey: '["page"]' } });
    const stop = scope.subscribe(() => {});
    await waitFor(() => socket.sent.some(message => message.type === "sync"));
    socket.replyScope(socket.lastOf("sync").id, new Map([['["page"]', "cursor-1"]]), "7", { keepOpen: true });
    await scope.ready();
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
      stop();
      catalogSources.delete(client);
      client.close();
    }
  });

  it("publishes a page and its continuation together during a fragmented directory update", async () => {
    const { client, socket } = await connected();
    const target = { id: "m_local", label: "fixture", kind: "local" } as const;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://127.0.0.1:42123/ws", via: "loopback", label: target.label }),
    }, { connect: () => client });
    const directory = new MachineSummaryDirectory(pool);
    const observed = vi.fn();
    const stop = directory.subscribe(observed);
    const page = '["page"]';
    try {
      const ready = directory.refresh();
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      const append = socket.replyScope(socket.lastOf("sync").id, new Map([[page, "cursor-1"]]), "7", { keepOpen: true });
      await ready;

      const loading = directory.loadMore(target);
      await waitFor(() => socket.sent.some(message => message.type === "session.page"));
      expect(socket.lastOf("session.page").payload?.requests).toMatchObject([{ cursor: "cursor-1" }]);

      append({ baseVersion: "7", version: "8", reset: false, complete: false,
        ops: [{ op: "put", key: page, value: "cursor-1" }] });
      // Wait for the part to reach the real Client before replying to the page.
      await settle();
      const summary = { id: "s", workspaceId: "w", title: "next page" };
      socket.replyScope(socket.lastOf("session.page").id, new Map([["pages", [{
        workspaceId: null, catalogRevision: 8, nextCursor: "cursor-2",
        rows: [{ summary, active: false, version: "page-v8" }],
      }]]]));
      await loading;
      expect(observed).toHaveBeenLastCalledWith(expect.objectContaining({ sources: [
        expect.objectContaining({ sessions: [summary], nextCursor: "cursor-2" }),
      ] }));

      append({ baseVersion: "7", version: "8", reset: false, complete: true, ops: [] });
      await waitFor(() => directory.snapshot().sources[0]?.catalogRevision === 8);
      expect(directory.snapshot().sources[0]).toMatchObject({ sessions: [summary], nextCursor: "cursor-2" });
    } finally {
      stop();
      directory.close();
      pool.close();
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
    updateScopeObjects(cache, [["a", "previously authorized"]]);
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "closed");

    expect(client.failure?.message).toContain("相同版本");
    expect(cache.objects.size).toBe(0);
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
    const agents = client.watchScope("agents");
    const unsubscribe = agents.subscribe(() => {});
    const socket = queue.latest();
    try {
      await waitFor(() => socket.sent.some(message => message.type === "sync"));
      socket.replyScope(socket.lastOf("sync").id, new Map([["agents", [{ id: "previously-authorized" }]]]), "1", { keepOpen: true });
      await agents.ready();
      expect(agents.snapshot()).toEqual([{ id: "previously-authorized" }]);
      queue.latest().close(1012, "restart");
      await waitFor(() => client.connectionState === "closed");

      expect(redial).toHaveBeenCalledTimes(1);
      expect(client.failure?.code).toBe("unauthorized");
      expect(cache.objects.size).toBe(0);
      expect(agents.snapshot()).toBeUndefined();
      } finally {
      unsubscribe();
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
    confirmScopeReadBatch(cache, [{ key, page: { revision: 1, rows: [["session-1", { id: "session-1" }]] } }], "1", { key, nextCursor: "next" });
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
