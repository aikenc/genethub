import { AssetPreviewError_, fetchPreview } from "./asset-preview";
import { setTimeout as yieldToIO } from "node:timers/promises";
import type { TimelineUpdate } from "./client";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  authorizationRenewalDelay,
  Client,
  ClientQueueFullError,
  ClientRequestTimeoutError,
  ConnectionOutcomeUnknownError,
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
} from "./fake-socket";
import { applySyncPart, confirmSyncBase } from "./sync";
import { reconcileScopeObject, type ScopeCache } from "./scope-cache";
import { catalogSources, readSessionPage, sessionObject } from "./scopes";

describe("directory state updates", () => {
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
      expect(cache.observed.size).toBe(0);
    } finally {
      stop();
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
    const cache: ScopeCache = { objects: new Map([[key, confirmed]]), version: "7", observed: new Map([[key, { revision: 8, at: 1 }]]) };
    const generation = Symbol();
    let active = true;
    const accepted = vi.fn();
    catalogSources.set(client, { pages: { cache, fence: () => active && generation, accepted } });
    const requests = () => socket.sent.filter(message => message.type === "session.page");
    const reply = (rows: unknown[], notModified = false) => socket.replyScope(socket.lastOf("session.page").id,
      new Map([["pages", [{ rows, notModified, workspaceId: "w", catalogRevision: 8, etag: "page" }]]]));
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

      const revoked = readSessionPage(client, request, false);
      const rejection = expect(revoked).rejects.toMatchObject({ name: "AbortError" });
      await waitFor(() => requests().length === 3);
      active = false;
      catalogSources.delete(client);
      reply([old]);
      await rejection;
      expect(cache.objects.get(key)).toBe(confirmed);
      expect(accepted).toHaveBeenCalledTimes(2);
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
        onEvent: () => {}, onResync: () => {}, signal,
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
    client.connect();
    queue.latest().open();
    await waitFor(() => queue.latest().sent.length === 1);
    queue.latest().acceptHandshake();
    await waitFor(() => client.connectionState === "closed");

    expect(client.failure?.message).toContain("相同版本");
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
    try {
      offline = new Client({
        url: "ws://127.0.0.1:1/ws",
        localServerProof: localProof(),
        maxQueuedRequests: 1,
        maxQueueAgeMs: 5,
        rtcEnabled: false,
      });
      const waiting = offline.readScope<unknown[]>("agents");
      await expect(offline.readScope<unknown[]>("agents")).rejects.toBeInstanceOf(
        ClientQueueFullError,
      );
      const queueExpired = expect(waiting).rejects.toBeInstanceOf(ClientRequestTimeoutError);
      await vi.advanceTimersByTimeAsync(5);
      await queueExpired;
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
  it("delivers encrypted live updates once after a synchronized snapshot", async () => {
    const { client, socket } = await connected();
    const seen: TimelineUpdate[] = [];
    const subscribing = client.stream({
      method: "live", timeline: { sessionId: "s1" },
      onEvent: (event) => seen.push(event),
      onResync: () => {},
    });
    await waitFor(() => socket.sent.some((message) => message.type === "live"));
    const snapshot = { seq: 4, items: [], summary: { id: "s1" } };
    socket.reply(socket.lastOf("live").id, {
      type: "history",
      data: snapshot as never,
    }, snapshot.seq - 1);
    await expect(subscribing).resolves.toMatchObject(snapshot);
    const event: TimelineUpdate = {
      seq: 5,
      sessionId: "s1",
      event: {
        type: "item",
        turnId: "t1",
        item: { type: "assistantMessage", id: "a1", text: "hello" },
      },
    };
    socket.event("s1", { type: "turnStarted", turnId: "settled", startedAtMs: 1 });
    socket.event("s1", event.event);
    await waitFor(() => seen.length === 1);
    expect(seen).toEqual([event]);
    client.close();
  });

  it("rejects history older than the live stream's admission revision", async () => {
    const { client, socket } = await connected();
    const opening = client.stream({
      method: "live", timeline: { sessionId: "s1" },
      onEvent: () => { throw new Error("the unconfirmed live stream delivered an update"); },
      onResync: () => {},
    });
    const rejected = expect(opening).rejects.toThrow("invalid live history revision");
    await waitFor(() => socket.sent.some((message) => message.type === "live"));
    socket.reply(socket.lastOf("live").id, {
      type: "history", data: { seq: 4, items: [], summary: { id: "s1" } } as never,
    }, 5);
    await rejected;
    client.close();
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

  it("rejects an RTC provider that tries to reuse the active endpoint", async () => {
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
    const rtcFactory = vi.fn<NonNullable<ClientOptions["rtcFactory"]>>(async base => ({
      endpoint: base, peer: {} as RTCPeerConnection, close() {},
    }));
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
    expect(rtcFactory).toHaveBeenCalledTimes(1);
    expect(rtcFactory.mock.calls[0]?.[3]).toEqual({ policy: "relay-allowed" });
    expect(client.connectionState).toBe("ready");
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
