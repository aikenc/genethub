import * as previewTransport from "../protocol/asset-preview";
import { roundLayerKey } from "../protocol/history-cache";
import { catalogSources, clearHistory, confirmHistorySnapshot, confirmRoundPage, historyFor, readTrunkObjects, sessionObject, timelineNarrative } from "../protocol/scopes";
import { clearSourceScopeCache, sourceScopeCache, subscribeScopeCache, updateScopeObjects } from "../protocol/scope-cache";
import { publishCatalogFixture, setWorkbenchFixture } from "../fixtures/agent-inventory";
import type { TimelineSnapshot, TimelineUpdate } from "../protocol/client";
import { confirmationFixture, fixtureTimeline } from "../fixtures/timeline";
import { normalizeAgentPreferences, resolveTagRoute } from "./capability-preferences";
import { fixtureAgentInventory, publishWorkspaceFixture, setAgentFixtureState, setWorkspaceFixtureState } from "../fixtures/agent-inventory";
import { fixtureCatalogSnapshots, fixtureSessionPage } from "../protocol/testing/fake-socket";
import type { AgentInfo, AgentSelectionPreferences, RoundLayer, RoundTrunk, SessionAgentTarget, SessionNarrativePage, SessionSnapshot, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { Client } from "../protocol/client";
import { ConnectionOutcomeUnknownError, ProtocolError_ } from "../protocol/client";
import { setLandingIntent } from "../location/landing";
import { resolveComposerPhase } from "./Composer";
import { catalogSession } from "../workspace/directory";
import { historySource, readSessions, agentPreferencesOf, readAgents, readWorkspaces, timelineOf, useWorkbench, workbenchForClient } from "./store";
import { emptyTimeline } from "./timeline";
import { savedInputReceipts, saveInputReceipt } from "./localConversation";


vi.mock("../workspace/directory", async (original) => {
  const actual = await original<typeof import("../workspace/directory")>();
  const { fixtureCatalogSource, fixtureCatalogSnapshots } = await import("../protocol/testing/fake-socket");
  return {
    ...actual,
    catalogSourceSnapshot: (client: Client | null) => client && (fixtureCatalogSnapshots.get(client) ?? actual.catalogSourceSnapshot(client)),
    readCatalogSource: (client: Client) => client instanceof Client ? actual.readCatalogSource(client) : fixtureCatalogSource(client),
  };
});

const SESSION: SessionSummary = {
  id: "s1",
  workspaceId: "w1",
  agentId: "genet",
  title: undefined,
  createdAtMs: 0,
  updatedAtMs: 0,
  archived: false,
  status: "idle",
};
const narrativeSource = (sessionId = SESSION.id) => ({ sessionId, digest: "fixture", untrusted: true });


function stubClient(summary = SESSION) {
  let onEvent: ((event: TimelineUpdate) => void) | null = null;
  let observation = 1;
  let onSummary: ((summary: SessionSummary, initial: boolean, objects: ReadonlyMap<string, unknown>) => void) | undefined;
  const client = {
    watchScope: (scope: string) => ({
      subscribe: (changed: NonNullable<typeof onSummary>) => {
        if (scope === "session.summary") onSummary = changed;
        return () => { if (scope === "session.summary") onSummary = undefined; };
      },
    }),
    stream: fixtureTimeline(async (_sessionId, handlers) => {
      onEvent = handlers.onEvent;
      const stop = handlers.observeViews?.(client);
      if (stop) handlers.signal?.addEventListener("abort", stop, { once: true });
      return {
        snapshot: {
          seq: 0,
          items: [],
          pendingPermission: undefined,
          summary,
        },
        replayed: [],
        reset: false,
      };
    }, async () => {}),

  } as unknown as Client;
  fixtureAgentInventory(client);
  return {
    client,
    fire: (event: TimelineUpdate) => onEvent?.(event),
    publishSummary: (patch: Partial<SessionSummary>) => onSummary?.({ ...summary, ...patch }, false, new Map([["catalog.revision", confirmationFixture(++observation)]])),
  };
}

beforeEach(() => {
  // Draft text and identities still live in browser storage, and jsdom keeps
  // one store for the whole file. Agent preferences themselves now live in
  // machine settings and are reset with the Zustand state below.
  localStorage.clear();
  setWorkbenchFixture({
    client: null,

    sessions: [SESSION],
    activeSessionId: null,
    activeWorkspaceId: null,
    draft: null,
    addressScope: "machine",
    tabs: [],
    activeTabId: null,
    notice: null,
    restoreDraft: null,
    composerDraftInserts: [],
    preferenceEdit: null,
    // Fresh, not carried over: a test that leaves a message pending must not
    // hand it to the next one.
    sessionTimelines: {},
    tabLimit: 16,
  });
});

describe("selected Workbench source", () => {
  it("selects a session summary within the requested workspace when IDs are shared", () => {
    const { client } = stubClient();
    const other = { ...SESSION, workspaceId: "w2", title: "same ID in another workspace" };
    publishCatalogFixture(client, { sessions: [SESSION, other] });
    expect(catalogSession(client, SESSION.id)).toBe(SESSION);
    expect(catalogSession(client, SESSION.id, other.workspaceId)).toBe(other);
    expect(catalogSession(client, SESSION.id, "missing-workspace")).toBeUndefined();
  });

  it.each([
    ["s1", "old-daemon"],
    ["another-session", "current-daemon"],
  ])("rejects an initial history snapshot for %s from %s", async (id, snapshotSource) => {
    let reply!: (value: TimelineSnapshot) => void;
    const transport = {
      identity: { machineId: "machine", daemonInstanceId: "old-daemon" },
      stream: () => new Promise<TimelineSnapshot>(resolve => { reply = resolve; }),
    };
    const client = transport as unknown as Client;
    setWorkbenchFixture({ client, connection: "ready", sessions: [SESSION] });
    const pending = useWorkbench.getState().selectSession(SESSION.id);
    transport.identity.daemonInstanceId = "current-daemon";
    const round = {
      roundId: "unconfirmed", startedAtMs: 1, endedAtMs: 2, outcome: "completed" as const, trunkCount: 0,
    };
    reply({
      seq: 0, summary: { ...SESSION, id }, items: [], pendingPermissions: [],
      rounds: [round], source: snapshotSource,
    });
    await pending;
    expect(historyFor(client, SESSION.id).rounds).toEqual([]);
  });

  it("ignores a detail receipt when its source is revoked during summary confirmation", async () => {
    const { client } = stubClient({ ...SESSION, modelId: "retired-source" });
    setWorkbenchFixture({ client, connection: "ready", sessions: [SESSION] });
    const confirm = vi.fn(() => {
      clearSourceScopeCache(client);
      return true;
    });
    catalogSources.set(client, { ...catalogSources.get(client), confirm });

    await useWorkbench.getState().selectSession(SESSION.id);

    expect(confirm).toHaveBeenCalledOnce();
    expect(timelineOf(useWorkbench.getState()).modelId).toBeNull();
  });

  it("keeps a late summary off screen after its directory source denies access", async () => {
    const { client, publishSummary } = stubClient();
    setWorkbenchFixture({ client, connection: "ready", sessions: [SESSION] });
    await useWorkbench.getState().selectSession(SESSION.id);
    const denied = { ...catalogSources.get(client)!.current!, state: "denied" as const, sessions: [] };
    catalogSources.set(client, { current: denied });
    fixtureCatalogSnapshots.set(client, denied);

    publishSummary({ modelId: "retired-model", workspaceId: "retired-workspace" });

    expect(timelineOf(useWorkbench.getState()).modelId).toBeNull();
    expect(useWorkbench.getState().activeWorkspaceId).toBe(SESSION.workspaceId);
  });

  it("observes the owning store directly and ignores off-screen source updates", async () => {
    const source = () => {
      let onState: (state: Client["connectionState"]) => void = () => {};
      const client = {
        connectionState: "ready",
        onStateChange: (listener: typeof onState) => { onState = listener; return () => {}; },
        watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      } as unknown as Client;
      return { client, update: (state: Client["connectionState"]) => onState(state) };
    };
    const first = source(), second = source(), visible = vi.fn();
    const stop = useWorkbench.subscribe(visible);
    try {
      await useWorkbench.getState().attach(first.client);
      expect(useWorkbench.getState()).toBe(workbenchForClient(first.client));
      await useWorkbench.getState().attach(second.client);
      expect(useWorkbench.getState()).toBe(workbenchForClient(second.client));
      visible.mockClear();
      first.update("reconnecting");
      expect(workbenchForClient(first.client)?.connection).toBe("reconnecting");
      expect(visible).not.toHaveBeenCalled();
      second.update("reconnecting");
      expect(visible).toHaveBeenCalledOnce();
      expect(visible.mock.calls[0]?.[0]).toBe(useWorkbench.getState());
    } finally {
      stop();
      useWorkbench.getState().detach(second.client);
    }
  });
});

describe("AgentSpace configuration receipts", () => {
  it("recovers a committed reply without sending the mutation twice", async () => {
    const act = vi.fn().mockRejectedValueOnce(new ConnectionOutcomeUnknownError());
    const readScope = vi.fn().mockResolvedValue({ id: "w1", agentSpace: { revision: 4 } });
    useWorkbench.setState({client: {act, readScope} as unknown as Client});
    await useWorkbench.getState().configureAgentSpace("w1", 3, {kind: "setLifecycle", lifecycle: "persistent"});
    const mutations = act.mock.calls.filter(([name]) => name === "agentSpace.configure");
    expect(mutations).toHaveLength(1);
    const { workspaceId, actionId } = mutations[0]?.[1];
    expect(readScope).toHaveBeenCalledWith("agentSpace.receipt", {workspaceId, actionId});
  });

  it("repeats an interrupted call with the same revision and action id", async () => {
    const act = vi.fn()
      .mockRejectedValueOnce(new ConnectionOutcomeUnknownError())
      .mockResolvedValueOnce({ id: "w1" });
    useWorkbench.setState({ client: { act, readScope: vi.fn().mockResolvedValue(null) } as unknown as Client });
    const operation = { kind: "setLifecycle", lifecycle: "persistent" } as const;

    await useWorkbench.getState().configureAgentSpace("w1", 3, operation);

    const first = act.mock.calls[0];
    expect(first).toEqual([
      "agentSpace.configure", { workspaceId: "w1", expectedRevision: 3, operation, actionId: expect.any(String) },
    ]);
    expect(act.mock.calls[1]).toEqual(first);
  });
});

describe("opening a relative chat preview", () => {
  it.each([
    ["notFound", 404, "/p/front/demos/index.html"],
    ["forbidden", 403, "/p/demos/index.html"],
  ] as const)("handles %s from the workspace-relative path", async (detail, status, path) => {
    const preview = vi.spyOn(previewTransport, "fetchPreview")
      .mockRejectedValueOnce(new previewTransport.AssetPreviewError_(detail, status));
    const client = {
      identity: {machineId: "m_device", features: ["asset.preview.machine-file.v1"]},
    } as unknown as Client;
    useWorkbench.setState({client, previewFloat: null});
    useWorkbench.getState().openPreviewFloat({
      deviceHandle: "m_device",
      workspaceHandle: "w1",
      path: "/p/demos/index.html",
      fallbackPath: "/p/front/demos/index.html",
      docFragment: "#animation",
    });
    try {
      await vi.waitFor(() => expect(useWorkbench.getState().previewFloat).toMatchObject({path, docFragment: "#animation"}));
      expect(preview).toHaveBeenCalledOnce();
    } finally {
      preview.mockRestore();
    }
  });
});

describe("warm chat tabs", () => {
  it("queues composer lines for their session until the composer consumes them", () => {
    const store = useWorkbench.getState();
    store.appendComposerDraftLine("s1", "运行产物Bundle：`first`");
    store.appendComposerDraftLine("s2", "运行产物Bundle：`second`");

    const queued = useWorkbench.getState().composerDraftInserts;
    expect(queued.map(({ sessionId, text }) => ({ sessionId, text }))).toEqual([
      { sessionId: "s1", text: "运行产物Bundle：`first`" },
      { sessionId: "s2", text: "运行产物Bundle：`second`" },
    ]);

    useWorkbench.getState().consumedComposerDraftInsert(queued[0]!.id);
    expect(useWorkbench.getState().composerDraftInserts).toEqual([queued[1]]);
  });

  it("keeps cached tabs while releasing old bodies and reloading the selected snapshot", async () => {
    const other = { ...SESSION, id: "s2" };
    let subscriptions = 0;
    const released: string[] = [];
    const client = {
      stream: fixtureTimeline(async (sessionId: string) => {
        subscriptions += 1;
        return {
          snapshot: { seq: 0, items: [], summary: sessionId === "s2" ? other : SESSION },
          replayed: [],
          reset: false,
        };
      }, async (id: string) => { released.push(id); }),

    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION, other] });

    await useWorkbench.getState().selectSession("s1");
    await useWorkbench.getState().selectSession("s2");
    await useWorkbench.getState().selectSession("s1");

    expect(subscriptions).toBe(3);
    expect(released).toEqual(["s1", "s2"]);
    await useWorkbench.getState().selectSession("s1");
    expect(subscriptions).toBe(3);
    expect(released).toEqual(["s1", "s2"]);
    expect(useWorkbench.getState().tabs.map((tab) => tab.id)).toEqual(["chat:s1", "chat:s2"]);
  });

  it("evicts the least recently used inactive completed tab before a running tab", () => {
    const running = { ...SESSION, id: "s2", status: "running" as const };
    const active = { ...SESSION, id: "s3" };
    setWorkbenchFixture({
      sessions: [SESSION, running, active],
      activeTabId: "chat:s3",
      tabs: [
        { id: "chat:s1", kind: "chat", title: "old", sessionId: "s1", lastActivatedAt: 1 },
        { id: "chat:s2", kind: "chat", title: "running", sessionId: "s2", lastActivatedAt: 2 },
        { id: "chat:s3", kind: "chat", title: "active", sessionId: "s3", lastActivatedAt: 3 },
      ],
    });

    useWorkbench.getState().setTabLimit(2);

    expect(useWorkbench.getState().tabs.map((tab) => tab.id)).toEqual(["chat:s2", "chat:s3"]);
  });

  it("restores a strip in address order and preserves existing tabs without guessing an ambiguous session", () => {
    const first = { ...SESSION, id: "s_123456780001", title: "First" };
    const second = { ...SESSION, id: "s_123456780002" };
    const logs = { id: "logs", kind: "logs" as const, title: "My logs" };
    setWorkbenchFixture({ client: stubClient().client, sessions: [first, second], tabs: [logs] });

    useWorkbench.getState().restoreStrip(["settings", "s-12345678", first.id, "settings", "s-new", first.id]);

    expect(useWorkbench.getState().tabs).toEqual([
      { id: "settings", kind: "settings", title: expect.any(String) },
      { id: `chat:${first.id}`, kind: "chat", title: "会话", sessionId: first.id },
      logs,
    ]);
    expect(catalogSession(useWorkbench.getState().client, first.id)?.title).toBe("First");
  });
});

describe("a session's title arriving after the first message", () => {
  it("repaints the sidebar entry and selected session title without replacing the tab", async () => {
    const { client, publishSummary } = stubClient();
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");
    const tabs = useWorkbench.getState().tabs;

    publishSummary({ title: "Fix the login redirect" });

    expect(readSessions(useWorkbench.getState()).find((s) => s.id === "s1")?.title).toBe(
      "Fix the login redirect",
    );
    expect(catalogSession(client, useWorkbench.getState().activeSessionId)?.title).toBe("Fix the login redirect");
    expect(useWorkbench.getState().tabs).toBe(tabs);
  });

  it("leaves other sessions' tabs alone", async () => {
    const other: SessionSummary = { ...SESSION, id: "s2" };
    setWorkbenchFixture({ sessions: [SESSION, other] });
    const { client, publishSummary } = stubClient();
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");
    useWorkbench.setState((state) => ({
      tabs: [...state.tabs, { id: "chat:s2", kind: "chat" as const, title: "新会话", sessionId: "s2" }],
    }));

    publishSummary({ title: "Fix the login redirect" });

    expect(readSessions(useWorkbench.getState()).find((s) => s.id === "s2")?.title).toBeUndefined();
    expect(catalogSession(client, "s2")?.title).toBeUndefined();
    expect(useWorkbench.getState().tabs.find((t) => t.sessionId === "s2")?.title).toBe("新会话");
  });

  it("replaces a first-prompt title when the agent extracts a better one", async () => {
    const { client, publishSummary } = stubClient();
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");

    publishSummary({ title: "Fix the login redirect" });
    publishSummary({ title: "修复登录跳转" });

    expect(readSessions(useWorkbench.getState()).find((s) => s.id === "s1")?.title).toBe("修复登录跳转");
    expect(catalogSession(client, useWorkbench.getState().activeSessionId)?.title).toBe("修复登录跳转");
  });
});

describe("re-probing agents after they may have been installed", () => {
  const cursorMissing = {
    id: "cursor",
    label: "Cursor",
    builtin: false,
    probe: { state: "notInstalled" as const },
    capabilities: {
      interrupt: true,
      setModel: true,
      setEffort: false,
      setFast: false,
      setMode: true,
      permissions: true,
      resume: true,
      fork: false,
      attachments: true,
    },
    catalog: {
      models: [],
      modes: [],
      commands: [],
      defaultModel: undefined,
      defaultMode: undefined,
      defaultEffort: undefined,
    },
  } as AgentInfo;

  const cursorReady = {
    ...cursorMissing,
    probe: { state: "ready" as const },
    catalog: {
      ...cursorMissing.catalog,
      models: [{ id: "auto", label: "Auto", contextWindow: undefined, reasoning: false, efforts: [], supportsFast: false }],
      defaultModel: "auto",
    },
  } as AgentInfo;

  async function probingClient() {
    const { client, fire } = stubClient();
    const calls: string[] = [];
    let inventory: ((rows: AgentInfo[]) => void) | undefined;
    const probing = {
      ...client,
      connectionState: "ready",
      onStateChange: () => () => {},
      watchScope: (scope: string) => ({
        snapshot: () => undefined,
        subscribe: (listener: (rows: AgentInfo[]) => void) => {
          if (scope === "agents") {
            inventory = listener;
            listener([cursorMissing]);
          }
          return () => { if (inventory === listener) inventory = undefined; };
        },
      }),
      act: async (type: string) => {
        if (type === "agent.refresh") {
          calls.push(type);
          inventory?.([cursorReady]);
        }
        return null;
      },
    } as unknown as Client;
    fixtureAgentInventory(probing);
    await useWorkbench.getState().attach(probing);
    setWorkbenchFixture({ sessions: [SESSION] });
    return { client: probing, fire, calls };
  }

  it("lands using the first usable Agent inventory without a duplicate read", async () => {
    setLandingIntent(null);
    const base = catalogClient([]);
    const readScope = vi.fn(base.readScope.bind(base));
    let publish: ((agents: AgentInfo[]) => void) | undefined;
    const client = {
      ...base,
      readScope,
      watchScope: (scope: string) => ({
        snapshot: () => undefined,
        subscribe: (listener: (agents: AgentInfo[]) => void) => {
          if (scope === "agents") publish = listener;
          return () => {};
        },
      }),
    } as unknown as Client;

    fixtureAgentInventory(client);
    await useWorkbench.getState().attach(client);
    expect(useWorkbench.getState().draft).toBeNull();
    publish?.([cursorReady]);
    await vi.waitFor(() => expect(useWorkbench.getState().draft?.workspaceId).toBe("w1"));
    expect(readScope.mock.calls.map(([scope]) => scope)).not.toContain("agents");
  });

  it("replaces the cached catalog when refreshAgents is asked", async () => {
    const { client, calls } = await probingClient();
    setAgentFixtureState({ client, agents: [cursorMissing] });
    await useWorkbench.getState().refreshAgents();
    expect(calls).toEqual(["agent.refresh"]);
    expect(readAgents(useWorkbench.getState().client)[0]?.probe.state).toBe("ready");
  });

  it("re-probes after a turn when some Agent is still unusable", async () => {
    const { client, fire, calls } = await probingClient();
    setAgentFixtureState({ client, agents: [cursorMissing] });
    await useWorkbench.getState().selectSession("s1");
    fire({
      seq: 1,
      sessionId: "s1",
      event: {
        type: "turnCompleted",
        turnId: "t1",
        usage: {
          inputTokens: 10,
          outputTokens: 5,
          cacheReadTokens: 0,
          cacheWriteTokens: 0,
          llmRounds: 1,
          toolOutputTokens: 0,
          compactionCount: 0,
          outputRateEstimated: false,
          costUsd: undefined,
        },
      },
    });
    await vi.waitFor(() => {
      expect(readAgents(useWorkbench.getState().client)[0]?.probe.state).toBe("ready");
    });
    expect(calls).toContain("agent.refresh");
  });

  it("does not re-probe after a turn when every Agent is already startable", async () => {
    const { client, fire, calls } = await probingClient();
    setAgentFixtureState({ client, agents: [cursorReady] });
    await useWorkbench.getState().selectSession("s1");
    fire({
      seq: 1,
      sessionId: "s1",
      event: {
        type: "turnCompleted",
        turnId: "t1",
        usage: {
          inputTokens: 10,
          outputTokens: 5,
          cacheReadTokens: 0,
          cacheWriteTokens: 0,
          llmRounds: 1,
          toolOutputTokens: 0,
          compactionCount: 0,
          outputRateEstimated: false,
          costUsd: undefined,
        },
      },
    });
    await Promise.resolve();
    expect(calls).not.toContain("agent.refresh");
  });
});

function deferred<T>() {
  let settle!: { resolve(value: T): void; reject(error: unknown): void };
  const promise = new Promise<T>((resolve, reject) => {
    settle = { resolve, reject };
  });
  return { promise, ...settle };
}

/**
 * The daemon does not echo the user's own message until the agent process is up
 * and the prompt handed over, which is seconds for a cold third-party CLI. Until
 * this existed, the text left the composer and the conversation stayed empty for
 * the whole of that wait — the report was "发送后消息不出现，状态也不对".
 */
describe("a message that has been sent and not yet confirmed", () => {
  /**
   * Lets `send` reach the daemon. The placeholder is written before the first
   * await, but `session.send` itself goes out one turn of the microtask queue
   * later — which is the whole point: the bubble does not wait for it.
   */
  const handedOver = () => new Promise((resolve) => setTimeout(resolve, 0));

  function sendingClient() {
    let onEvent: ((event: TimelineUpdate) => void) | null = null;
    const readScope = vi.fn<(...args: unknown[]) => Promise<unknown>>().mockResolvedValue({ source: narrativeSource(), items: [] });
    const calls: { request: { type: string; payload?: { text?: string; messageId?: string } }; settle: ReturnType<typeof deferred<unknown>> }[] = [];
    const submit = (request: { type: string; payload?: { text?: string; messageId?: string } }) => {
      const settle = deferred<unknown>();
      calls.push({ request, settle });
      return settle.promise;
    };
    const client = {
      identity: { machineId: "m_send" },
      readScope,
      act(type: string, payload: { text?: string; messageId?: string }) { return submit({ type, payload }); },
      stream: fixtureTimeline(async (
        _sessionId: string,
        handlers: { onEvent: (event: TimelineUpdate) => void },
      ) => {
        onEvent = handlers.onEvent;
        return {
          snapshot: { seq: 0, items: [], summary: SESSION },
          replayed: [],
          reset: false,
        };
      }, async () => {}),

      call: submit,
    } as unknown as Client;
    const pending = () => timelineOf(useWorkbench.getState()).inputOutbox ?? [];
    return {
      client, pending, readScope,
      calls,
      sends: () => calls.filter((call) => call.request.type === "session.send"),
      fire: (event: TimelineUpdate) => onEvent?.(event),
    };
  }

  it("is on screen before the daemon has answered, and replaced by the echo", async () => {
    const { client, sends, fire, pending } = sendingClient();
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");
    const objects = sourceScopeCache(client).objects;

    const inFlight = useWorkbench.getState().send("重构存储层");
    // Synchronously, before anything has left this machine.
    expect(pending()[0]?.text).toBe("重构存储层");
    expect(pending()[0]?.error).toBeNull();
    await handedOver();

    // The real item arrives before the reply, which is the order the daemon
    // publishes in; the placeholder must go now rather than sit beside it.
    fire({
      seq: 1,
      sessionId: "s1",
      event: {
        type: "item",
        turnId: "t1",
        item: { type: "userMessage", id: sends()[0]!.request.payload!.messageId, text: "重构存储层", attachments: [] },
      },
    } as unknown as TimelineUpdate);
    expect(pending()).toHaveLength(0);
    expect(timelineOf(useWorkbench.getState()).items).toHaveLength(1);
    expect(timelineNarrative(client, "s1").items).toEqual(timelineOf(useWorkbench.getState()).items);
    expect(sourceScopeCache(client).objects).toBe(objects);
    expect(timelineOf(useWorkbench.getState()).status).toBe("running");

    sends()[0]!.settle.resolve({ type: "ok" });
    await inFlight;
    expect(pending()).toHaveLength(0);
  });

  it("clears on the reply too, so a lost event cannot leave a bubble behind", async () => {
    const { client, sends, pending } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const inFlight = useWorkbench.getState().send("跑一下测试");
    expect(pending()).toHaveLength(1);
    await handedOver();
    sends()[0]!.settle.resolve({ type: "ok" });
    await inFlight;

    expect(pending()).toHaveLength(0);
    expect(timelineOf(useWorkbench.getState()).status).toBe("idle");
  });

  it("saves video attachments when the browser only supplies a filename", async () => {
    const action = vi.fn(async (name: string, _args: unknown) => {
      if (name === "session.artifact.begin") return { uploadId: "upload", maxChunkBytes: 1024 };
      if (name === "session.artifact.finish") return { workspacePath: "workspace/video" };
      return null;
    });
    const client = { act: action, stream: vi.fn().mockResolvedValue(undefined) } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: "s1", notice: null });
    const clip = new File(["clip"], "clip.mov");

    expect(await useWorkbench.getState().saveComposerDraft("draft", [], [clip])).toBe(true);
    expect(action).toHaveBeenCalledWith("session.artifact.begin", expect.objectContaining({
      sessionId: "s1", files: [{ name: "video-1.mov", mime: "video/quicktime", bytes: clip.size }],
    }));
    expect(action).toHaveBeenCalledWith("session.drafts.edit", expect.objectContaining({
      sessionId: "s1", operation: "save",
      draft: expect.objectContaining({
        attachments: [{ name: "clip.mov", mime: "video/quicktime", bytes: clip.size, path: "workspace/video/video-1.mov" }],
      }),
    }));
  });

  it("keeps draft attachments on the admitted machine when switching sources", async () => {
    const finished = deferred<{ workspacePath: string }>();
    const oldAction = vi.fn((name: string) => {
      if (name === "session.artifact.begin") return Promise.resolve({ uploadId: "upload", maxChunkBytes: 1024 });
      if (name === "session.artifact.finish") return finished.promise;
      return Promise.resolve(null);
    });
    const oldClient = { act: oldAction, stream: vi.fn().mockResolvedValue(undefined) } as unknown as Client;
    const otherAction = vi.fn().mockResolvedValue(undefined);
    useWorkbench.setState({ client: oldClient, activeSessionId: "s1" });
    const video = new File(["clip"], "clip.mp4", { type: "video/mp4" });
    const document = new File(["text"], "notes.txt", { type: "text/plain" });

    const saving = useWorkbench.getState().saveComposerDraft("draft", [], [video], [document]);
    await vi.waitFor(() => expect(oldAction.mock.calls.map(([name]) => name)).toEqual([
      "session.artifact.begin", "session.artifact.finish",
    ]));
    useWorkbench.setState({ client: { act: otherAction } as unknown as Client });
    finished.resolve({ workspacePath: "workspace/video" });

    expect(await saving).toBe(false);
    expect(otherAction).not.toHaveBeenCalled();
    expect(oldAction.mock.calls.map(([name]) => name)).toEqual([
      "session.artifact.begin", "session.artifact.finish",
    ]);
  });

  it("parks the placeholder on a draft before the session exists", () => {
    const { client } = sendingClient();
    useWorkbench.setState({
      client,
      activeSessionId: null,
      draft: {
        workspaceId: "w1",
        agentId: "genet",
        modelId: null,
        modeId: null,
        effortId: null,
        runtimeValues: {},
      },
    });

    void useWorkbench.getState().send("新开一场");

    expect(timelineOf(useWorkbench.getState()).pending?.text).toBe("新开一场");
    expect(timelineOf(useWorkbench.getState()).pending?.error).toBeNull();
  });

  it("gives independent queued messages distinct durable identifiers", async () => {
    const { client, sends, pending } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const first = useWorkbench.getState().send("第一条");
    const second = useWorkbench.getState().send("第二条");
    await handedOver();

    expect(sends()).toHaveLength(2);
    expect(pending().map(item => item.text)).toEqual(["第一条", "第二条"]);
    expect(sends()[0]!.request.payload?.messageId).not.toBe(sends()[1]!.request.payload?.messageId);
    sends()[0]!.settle.resolve(null);
    sends()[1]!.settle.resolve(null);
    await Promise.all([first, second]);
  });

  it("keeps a definitely failed message where it can be retried unchanged", async () => {
    const { client, sends } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const inFlight = useWorkbench.getState().send("启动 Cursor 试试");
    await handedOver();
    sends()[0]!.settle.reject(new Error("cursor-agent is not installed"));
    await inFlight;

    const failed = timelineOf(useWorkbench.getState()).inputOutbox?.[0];
    expect(failed?.text).toBe("启动 Cursor 试试");
    expect(failed?.error).toBe("cursor-agent is not installed");
    expect(useWorkbench.getState().notice).toBe("cursor-agent is not installed");

    const retried = useWorkbench.getState().retryPending(failed?.messageId);
    await handedOver();
    expect(sends()).toHaveLength(2);
    expect(sends()[1]!.request.payload).toEqual(sends()[0]!.request.payload);
    sends()[1]!.settle.resolve({ type: "ok" });
    await retried;
  });

  it.each(["matching", "malformed", "foreign"])("does not resend while checking a %s receipt", async kind => {
    const { client, sends, readScope } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });
    const original = useWorkbench.getState().send("核对这条消息");
    await handedOver();
    const messageId = sends()[0]!.request.payload?.messageId;
    expect(messageId).toBeTruthy();
    sends()[0]!.settle.reject(new ConnectionOutcomeUnknownError());
    await original;
    readScope.mockResolvedValue({
      source: narrativeSource(kind === "foreign" ? "other" : SESSION.id),
      items: kind === "malformed" ? null : [{ id: messageId, type: "userMessage", text: "核对这条消息", attachments: [] }],
    });

    const retried = useWorkbench.getState().retryPending(messageId);
    await handedOver();
    expect(sends()).toHaveLength(1);
    await retried;
    expect(readScope).toHaveBeenCalledWith("session.history", { layer: "narrative", sessionId: "s1", itemId: messageId });
    expect(timelineOf(useWorkbench.getState()).inputOutbox).toHaveLength(kind === "matching" ? 0 : 1);
  });

  it("does not use a retired source's missing receipt to resend", async () => {
    const { client, sends, readScope } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1", connection: "ready" });
    const original = useWorkbench.getState().send("核对后再发送");
    await handedOver();
    const messageId = sends()[0]!.request.payload?.messageId;
    expect(messageId).toBeTruthy();
    sends()[0]!.settle.reject(new ConnectionOutcomeUnknownError());
    await original;

    const receipt = deferred<SessionNarrativePage>();
    readScope.mockReturnValueOnce(receipt.promise);
    const retry = useWorkbench.getState().retryPending(messageId);
    await handedOver();
    expect(readScope).toHaveBeenCalledWith("session.history", {
      layer: "narrative", sessionId: "s1", itemId: messageId,
    });
    clearSourceScopeCache(client);
    receipt.reject(new ProtocolError_({ code: "notFound", message: "no such narrative item" }));
    await handedOver();

    sends()[1]?.settle.resolve(null);
    await retry;
    expect(sends()).toHaveLength(1);
    expect(timelineOf(useWorkbench.getState()).inputOutbox?.[0]?.error).toContain("待核对");
    expect(savedInputReceipts("m_send", "s1").map(input => input.messageId)).toContain(messageId);
  });

  it("does not call a lost connection a failed send", async () => {
    const { client, sends } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const inFlight = useWorkbench.getState().send("提交一下");
    await handedOver();
    sends()[0]!.settle.reject(new ConnectionOutcomeUnknownError());
    await inFlight;

    // The prompt may well have been taken. Calling this a failure would put a
    // second bubble next to the real one as soon as the replay lands.
    const pending = timelineOf(useWorkbench.getState()).inputOutbox?.[0];
    expect(pending?.text).toBe("提交一下");
    expect(pending?.error).toContain("待核对");
  });

  it("keeps a retired source's late failure as an unresolved input receipt", async () => {
    const { client, sends, pending } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1", connection: "ready", notice: null });
    const inFlight = useWorkbench.getState().send("核对发送回执");
    await handedOver();
    const [send] = sends();
    const messageId = send!.request.payload?.messageId;
    expect(messageId).toBeTruthy();

    clearSourceScopeCache(client);
    send!.settle.reject(new Error("previous source rejected the send"));

    expect(await inFlight).toBe(false);
    expect(useWorkbench.getState().notice).toBeNull();
    expect(pending()[0]).toMatchObject({ messageId, error: expect.stringContaining("待核对") });
    expect(savedInputReceipts("m_send", "s1").map(receipt => receipt.messageId)).toContain(messageId);
  });

  it("lets a new message through while a failed one is still on screen", async () => {
    const { client, sends } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const failed = useWorkbench.getState().send("第一次");
    await handedOver();
    sends()[0]!.settle.reject(new Error("nope"));
    await failed;
    expect(timelineOf(useWorkbench.getState()).inputOutbox?.[0]?.error).toBe("nope");

    // Typing something else instead of retrying used to be swallowed by the
    // in-flight guard, which counted a failure as a message still on its way.
    const second = useWorkbench.getState().send("第二次");
    await handedOver();
    expect(sends()).toHaveLength(2);
    expect(timelineOf(useWorkbench.getState()).inputOutbox?.[1]?.text).toBe("第二次");
    expect(timelineOf(useWorkbench.getState()).inputOutbox?.[1]?.error).toBeNull();
    sends()[1]!.settle.resolve({ type: "ok" });
    await second;
  });

  it("returns the text to the composer when there was no conversation to send into", async () => {
    const client = {
      identity: { machineId: "m_send" },
      act: async () => undefined,

    } as unknown as Client;
    // A draft, not a session: `session.create` is what fails here, so there is
    // no timeline to hold a failed bubble.
    useWorkbench.setState({
      client,
      activeSessionId: null,
      draft: {
        workspaceId: "w1",
        agentId: "genet",
        modelId: null,
        modeId: null,
        effortId: null,
        runtimeValues: {},
      },
    });

    await useWorkbench.getState().send("开个新会话说这句");

    expect(useWorkbench.getState().restoreDraft).toEqual({
      text: "开个新会话说这句",
      attachments: [],
    });
    expect(timelineOf(useWorkbench.getState()).pending).toBeNull();
  });

  it("preserves the input and attachments until a failed admission is reconciled", async () => {
    const { client, sends } = sendingClient();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const inFlight = useWorkbench
      .getState()
      .send("改这里", [{ name: "shot.png", mime: "image/png", dataBase64: "AAA" }]);
    await handedOver();
    sends()[0]!.settle.reject(new Error("nope"));
    await inFlight;

    const message = timelineOf(useWorkbench.getState()).inputOutbox?.[0];
    useWorkbench.getState().editPending(message?.messageId);

    expect(useWorkbench.getState().notice).toContain("尚未确认");
    expect(useWorkbench.getState().restoreDraft).toBeNull();
    expect(message).toMatchObject({
      text: "改这里",
      attachments: [{ name: "shot.png", mime: "image/png", dataBase64: "AAA" }],
    });

    useWorkbench.getState().restoredDraft();
    expect(useWorkbench.getState().restoreDraft).toBeNull();
  });
});

describe("live session status in the sidebar", () => {
  it("reflects the synchronized status while preserving an unresolved Human request", async () => {
    const { client, fire, publishSummary } = stubClient();
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");

    fire({
      seq: 1,
      sessionId: "s1",
      event: { type: "turnStarted", turnId: "t1", startedAtMs: 1 },
    });
    publishSummary({ status: "running" });
    expect(readSessions(useWorkbench.getState())[0]?.status).toBe("running");

    fire({
      seq: 2,
      sessionId: "s1",
      event: {
        type: "permissionRequested",
        request: { id: "p1", kind: "permission", title: "允许？", options: [] },
      },
    });
    publishSummary({ status: "waiting" });
    expect(readSessions(useWorkbench.getState())[0]?.status).toBe("waiting");

    fire({
      seq: 3,
      sessionId: "s1",
      event: {
        type: "turnFailed",
        turnId: "t1",
        error: { code: "upstream", message: "boom" },
      },
    });
    publishSummary({ status: "failed" });
    expect(readSessions(useWorkbench.getState())[0]?.status).toBe("failed");

    fire({
      seq: 4,
      sessionId: "s1",
      event: {
        type: "turnCompleted",
        turnId: "t1",
        usage: {
          inputTokens: 1,
          outputTokens: 1,
          cacheReadTokens: 0,
          cacheWriteTokens: 0,
          llmRounds: 1,
          toolOutputTokens: 0,
          compactionCount: 0,
          outputRateEstimated: false,
        },
      },
    });
    publishSummary({ status: "waiting" });
    expect(readSessions(useWorkbench.getState())[0]?.status).toBe("waiting");
  });

  it("adopts the updated AgentSpace tree from the directory source", async () => {
    const running: SessionSummary = { ...SESSION, status: "running" };
    const root: WorkspaceInfo = {
      id: "w1",
      name: "game",
      root: "/tmp/game",
      isGitRepo: true,
      folders: [{ name: "game", root: "/tmp/game", rootHandle: "r_game" }],
      agentSpace: {
        revision: 1,
        lifecycle: "persistent",
        components: [{ componentId: "executor", enabled: true, schemaVersion: 1 }],
        guidance: [],
      },
    };
    const executor: WorkspaceInfo = {
      id: "w2",
      name: "executor",
      root: "/tmp/game/spaces/executor",
      isGitRepo: false,
      folders: [
        {
          name: "executor",
          root: "/tmp/game/spaces/executor",
          rootHandle: "r_executor",
        },
      ],
      agentSpace: {
        revision: 1,
        parentWorkspaceId: root.id,
        lifecycle: "pooled",
        components: [{ componentId: "executor", enabled: true, schemaVersion: 1 }],
        guidance: [],
      },
    };
    const calls: string[] = [];
    const client = {
      onStateChange: () => () => {},
      onPty: () => () => {},
      onNotice: () => () => {},
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      readScope: async (scope: string) => {
        calls.push(scope);
        if (scope === "workspace-list") return [root, executor];
        return scope === "session.page" ? fixtureSessionPage([{ ...running, status: "idle" }]) : [];
      },
      call: async (request: { type: string }) => {
        calls.push(request.type);
        return undefined;
      },
    } as unknown as Client;
    await useWorkbench.getState().attach(client);

    expect(calls).toEqual(["workspace-list", "session.page"]);
    expect(readWorkspaces(useWorkbench.getState().client).map(({ id }) => id)).toEqual(["w1", "w2"]);
  });


});

describe("Human interaction acknowledgement", () => {
  it("shows submission immediately and continuation when approval resolves", async () => {
    const stub = stubClient();
    let finish!: (reply: { type: "ack" }) => void;
    const response = new Promise<{ type: "ack" }>((resolve) => {
      finish = resolve;
    });
    const client = {
      ...stub.client,
      call: vi.fn(async () => response),
    } as unknown as Client;
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");
    stub.fire({
      seq: 1,
      sessionId: "s1",
      event: {
        type: "permissionRequested",
        request: {
          id: "plan-1",
          kind: "planApproval",
          title: "初始化 PM 项目",
          options: [{ id: "yes", label: "确认并继续", kind: "allowOnce" }],
        },
      },
    });

    const answering = useWorkbench
      .getState()
      .answerPermission({ outcome: "selected", optionId: "yes" });
    expect(timelineOf(useWorkbench.getState()).permissionProgress).toEqual({
      requestId: "plan-1",
      stage: "submitting",
      message: "正在提交计划确认…",
    });

    stub.fire({
      seq: 2,
      sessionId: "s1",
      event: {
        type: "permissionResolved",
        requestId: "plan-1",
        outcome: { outcome: "selected", optionId: "yes" },
      },
    });
    expect(timelineOf(useWorkbench.getState()).permissionProgress?.message).toBe(
      "计划确认已保存，等待 Agent 恢复执行。",
    );

    finish({ type: "ack" });
    await answering;
  });
});

/**
 * The sidebar shows every project's sessions at once, so the session that was
 * clicked is no longer guaranteed to be in the project on screen. The file
 * tree, the terminal and the diff all read `activeWorkspaceId`, and before this
 * they went on pointing at whichever project the user had navigated away from —
 * a diff of the wrong repository, presented as if it were this one.
 */
describe("opening a session that belongs to another project", () => {
  it("moves the rest of the workbench to that project too", async () => {
    const elsewhere: SessionSummary = { ...SESSION, id: "s9", workspaceId: "w2" };
    const { client } = stubClient();
    setWorkbenchFixture({
      client,
      sessions: [SESSION, elsewhere],
      activeWorkspaceId: "w1",
    });

    await useWorkbench.getState().selectSession("s9");

    expect(useWorkbench.getState().activeWorkspaceId).toBe("w2");
  });

  it("leaves the project alone for a session it has never heard of", async () => {
    const { client } = stubClient();
    setWorkbenchFixture({ client, sessions: [SESSION], activeWorkspaceId: "w1" });

    await useWorkbench.getState().selectSession("unknown");

    expect(useWorkbench.getState().activeWorkspaceId).toBe("w1");
  });

  it("does not let a late subscription overwrite the session opened next", async () => {
    const second: SessionSummary = { ...SESSION, id: "s2" };
    let releaseFirst!: (value: {
      snapshot: unknown;
      replayed: TimelineUpdate[];
      reset: boolean;
    }) => void;
    const first = new Promise<{
      snapshot: unknown;
      replayed: TimelineUpdate[];
      reset: boolean;
    }>((resolve) => {
      releaseFirst = resolve;
    });
    const snapshot = (summary: SessionSummary, text: string) => ({
      snapshot: {
        seq: 0,
        items: [{ type: "assistantMessage", id: `a-${summary.id}`, text }],
        pendingPermissions: [],
        summary,
      },
      replayed: [],
      reset: true,
    });
    const client = {
      stream: fixtureTimeline(async (sessionId: string) =>
        sessionId === "s1" ? first : snapshot(second, "second"), async () => {}),

    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION, second] });

    const openingFirst = useWorkbench.getState().selectSession("s1");
    await useWorkbench.getState().selectSession("s2");
    releaseFirst(snapshot(SESSION, "first"));
    await openingFirst;

    expect(useWorkbench.getState().activeSessionId).toBe("s2");
    expect(timelineOf(useWorkbench.getState()).items).toEqual([
      { type: "assistantMessage", id: "a-s2", text: "second" },
    ]);
  });
});

describe("forking a completed turn", () => {
  it("omits the target when the current Agent should use its native Fork", async () => {
    const calls: unknown[] = [];
    const client = {
      act: async (type: string, payload: unknown) => {
        calls.push({ type, payload });
        return { ...SESSION, id: "s-native" };
      },
      stream: fixtureTimeline(async () => ({
        snapshot: {
          seq: 0,
          items: [],
          pendingPermissions: [],
          summary: { ...SESSION, id: "s-native" },
        },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: SESSION.id });

    await useWorkbench.getState().forkSession("turn-native");

    expect(calls[0]).toEqual({
      type: "session.fork",
      payload: { source: { kind: "local", data: { sessionId: SESSION.id, turnId: "turn-native" } }, destination: { target: undefined } },
    });
  });

  it("asks for the exact turn and opens the independent session returned by the daemon", async () => {
    const forked: SessionSummary = {
      ...SESSION,
      id: "s-fork",
      workspaceId: "w2",
      title: "Fix the redirect · 分支",
      updatedAtMs: 10,
    };
    const calls: unknown[] = [];
    const client = {
      act: async (type: string, payload: unknown) => {
        calls.push({ type, payload });
        return forked;
      },
      stream: fixtureTimeline(async (sessionId: string) => ({
        snapshot: {
          seq: 0,
          items: [],
          pendingPermissions: [],
          summary: sessionId === forked.id ? forked : SESSION,
        },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: SESSION.id });

    await useWorkbench.getState().forkSession("turn-7", { target: { agentId: "claude", workspaceId: "w2" } });

    expect(calls).toContainEqual({
      type: "session.fork",
      payload: {
        source: { kind: "local", data: { sessionId: SESSION.id, turnId: "turn-7" } },
        destination: { target: { agentId: "claude", workspaceId: "w2" } },
      },
    });
    expect(readSessions(useWorkbench.getState())[0]).toEqual(forked);
    expect(useWorkbench.getState().activeSessionId).toBe(forked.id);
    expect(useWorkbench.getState().activeWorkspaceId).toBe("w2");
  });

  it("sends only tags for a daemon-resolved Fork route", async () => {
    const forked: SessionSummary = { ...SESSION, id: "s-routed", workspaceId: "w2" };
    const calls: unknown[] = [];
    const client = {
      act: async (type: string, payload: unknown) => {
        calls.push({ type, payload });
        return forked;
      },
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], pendingPermissions: [], summary: forked },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: SESSION.id });

    await useWorkbench.getState().forkSession("turn-8", { workspaceId: "w2", tags: ["Max", "图片理解"] });

    expect(calls[0]).toEqual({
      type: "session.fork",
      payload: {
        source: { kind: "local", data: { sessionId: SESSION.id, turnId: "turn-8" } },
        destination: { workspaceId: "w2", tags: ["Max", "图片理解"] },
      },
    });
  });
});

/**
 * The user's report was "对话发送后没反应". The daemon had in fact refused the
 * send and said why; the click handler dropped the rejection on the floor, so
 * the only trace was an unhandled rejection in a console nobody has open.
 */
describe("an action the user asked for that fails", () => {
  function refusingClient(message: string) {
    const fail = async () => { throw new Error(message); };
    return {
      identity: { machineId: "m_refused" },
      call: fail,
      act: fail,
      stream: fixtureTimeline(async () => ({ snapshot: { seq: 0, items: [], summary: SESSION }, replayed: [], reset: false }), async () => {}),

    } as unknown as Client;
  }

  it("says why instead of looking like the button did nothing", async () => {
    useWorkbench.setState({
      client: refusingClient("claude 启动失败：找不到可执行文件"),
      activeSessionId: "s1",
    });

    await useWorkbench.getState().send("hello");

    expect(useWorkbench.getState().notice).toBe("claude 启动失败：找不到可执行文件");
  });

  it("does not leave the last failure sitting there during the next attempt", async () => {
    const client = {
      identity: { machineId: "m_send" },
      act: async () => null,
      stream: fixtureTimeline(async () => ({ snapshot: { seq: 0, items: [], summary: SESSION }, replayed: [], reset: false }), async () => {}),

    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: "s1", notice: "上一次的错误" });

    await useWorkbench.getState().send("hello");

    expect(useWorkbench.getState().notice).toBeNull();
  });

  it("does not teach Agents a deployment-bound Preview URL prefix", async () => {
    const calls: Array<{ type: string; payload?: Record<string, unknown> }> = [];
    const client = {
      act: async (type: string, payload: Record<string, unknown>) => {
        calls.push({ type, payload });
        return null;
      },
      identity: { machineId: "m_device" },
      stream: fixtureTimeline(async () => ({ snapshot: { seq: 0, items: [], summary: SESSION }, replayed: [], reset: false }), async () => {}),

    } as unknown as Client;
    setWorkspaceFixtureState({
      client,
      activeSessionId: "s1",
      activeWorkspaceId: "w1",
      sessions: [SESSION],
      workspaces: [{
        id: "w1",
        name: "suite",
        root: "/srv/product",
        isGitRepo: true,
        workspaceFile: "/srv/suite.code-workspace",
        folders: [
          { name: "Product", root: "/srv/product", rootHandle: "r_product" },
          { name: "Docs", root: "/srv/docs", rootHandle: "r_docs" },
        ],
      }],
    });

    await useWorkbench.getState().send("生成报告");

    expect(calls).toContainEqual({
      type: "session.send",
      payload: {
        sessionId: "s1",
        text: "生成报告",
        attachments: [],
        messageId: expect.any(String),
        taskRunId: undefined,
      },
    });
  });

  it("reports a session that could not be opened, rather than staying empty", async () => {
    setWorkbenchFixture({
      client: refusingClient("no adapter registered for 'codex'"),
      sessions: [],
      draft: {
        workspaceId: "w1",
        agentId: "codex",
        modelId: null,
        modeId: null,
        effortId: null,
        runtimeValues: {},
      },
    });

    await useWorkbench.getState().send("hello");

    expect(useWorkbench.getState().notice).toBe("no adapter registered for 'codex'");
    expect(readSessions(useWorkbench.getState())).toEqual([]);
  });
});

/**
 * "新会话即使没有内容也会残留在会话列表中".
 *
 * Pressing "new session" used to write one to the machine on the spot, so
 * every conversation that was opened and not used stayed in the sidebar
 * forever as another indistinguishable row called "新会话".
 */
describe("opening a new conversation", () => {
  function creatingClient() {
    const calls: string[] = [];
    const created: SessionSummary = { ...SESSION, id: "s-new", title: undefined };
    const client = {
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      identity: { machineId: "m_send" },
      act: async (type: string) => {
        calls.push(type);
        return type === "session.create" ? created : null;
      },
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], summary: created },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    return { client, calls };
  }

  it("tells the machine nothing until there is something to say", () => {
    const { client, calls } = creatingClient();
    setWorkbenchFixture({ client, sessions: [], activeWorkspaceId: "w1" });

    useWorkbench.getState().newSession();

    expect(calls).toEqual([]);
    expect(readSessions(useWorkbench.getState())).toEqual([]);
    expect(useWorkbench.getState().draft?.workspaceId).toBe("w1");
  });

  it("creates the session with the first message, and only once", async () => {
    const { client, calls } = creatingClient();
    setWorkbenchFixture({ client, sessions: [], activeWorkspaceId: "w1" });
    useWorkbench.getState().newSession("w1", "genet");

    await useWorkbench.getState().send("hello");
    await useWorkbench.getState().send("again");

    expect(calls.filter((type) => type === "session.create")).toHaveLength(1);
    expect(useWorkbench.getState().activeSessionId).toBe("s-new");
    expect(useWorkbench.getState().draft).toBeNull();
  });

  it("retires the local forward after its new session confirms the saved draft", async () => {
    const { client, calls } = creatingClient();
    setWorkbenchFixture({ client, sessions: [], activeWorkspaceId: "w1" });
    useWorkbench.getState().newSession("w1", "genet");

    await useWorkbench.getState().setForwardDraft({
      sessionId: null, capsule: "Previously confirmed history", itemCount: 1, estimatedTokens: 10,
      sourceSessionId: "s-source", sourceTitle: "Source conversation",
    });

    expect(calls).toEqual(["session.create", "session.drafts.edit"]);
    expect(useWorkbench.getState().activeSessionId).toBe("s-new");
    expect(useWorkbench.getState().forwardDraft).toBeNull();
    await useWorkbench.getState().selectSession("s-new");
    expect(useWorkbench.getState().forwardDraft).toBeNull();
  });

  it("uses ready Codex when the built-in agent is unavailable", async () => {
    const { client } = creatingClient();
    const sent: Array<{ type: string; payload?: { agentId?: string } }> = [];
    const recording = {
      ...client,
      act: async (type: string, payload?: { agentId?: string }) => {
        sent.push({ type, payload });
        return type === "session.create" ? { ...SESSION, id: "s-new", agentId: "codex" } : null;
      },
    } as unknown as Client;
    const agents = [
      {
        id: "genet",
        label: "GeneHub Agent",
        builtin: true,
        probe: { state: "notInstalled" },
        capabilities: {
          interrupt: true,
          setModel: true,
          setEffort: true,
          setFast: false,
          setMode: false,
          permissions: false,
          resume: true,
          fork: false,
          attachments: true,
        },
        catalog: { models: [], modes: [], commands: [] },
      },
      {
        id: "codex",
        label: "Codex",
        builtin: false,
        probe: { state: "ready" },
        capabilities: {
          interrupt: true,
          setModel: true,
          setEffort: true,
          setFast: false,
          setMode: true,
          permissions: true,
          resume: true,
          fork: false,
          attachments: true,
        },
        catalog: {
          models: [
            {
              id: "gpt-5.6-sol",
              label: "GPT-5.6-Sol",
              reasoning: true,
              efforts: ["high"],
              inputModalities: [],
              supportsFast: false,
            },
          ],
          modes: [],
          commands: [],
          defaultModel: "gpt-5.6-sol",
        },
      },
    ] as AgentInfo[];
    setAgentFixtureState({
      client: recording,
      agents,
      sessions: [],
      activeWorkspaceId: "w1",
    });
    useWorkbench.getState().newSession("w1");

    await useWorkbench.getState().send("hello");

    expect(sent.find((request) => request.type === "session.create")?.payload).toEqual({
      workspaceId: "w1",
      agentId: "codex",
      modelId: "gpt-5.6-sol",
      effortId: "high",
      modeId: null,
      runtimeValues: {},
      title: null,
      cwd: null,
    });
  });

  it("lets a script Agent use its own default even when discovery returned no models", () => {
    const external = {
      id: "opencode",
      label: "OpenCode",
      builtin: false,
      source: "user",
      probe: { state: "ready" },
      capabilities: {
        interrupt: true,
        setModel: true,
        setEffort: false,
        setFast: false,
        setMode: false,
        permissions: false,
        resume: true,
        fork: false,
        attachments: true,
      },
      catalog: {
        models: [],
        modes: [],
        commands: [],
        defaultModel: undefined,
        defaultMode: undefined,
        defaultEffort: undefined,
      },
    } as AgentInfo;
    const route = (agents: AgentInfo[]) => resolveTagRoute(normalizeAgentPreferences(undefined, agents), [], agents);
    expect(route([external])).toMatchObject({ agent: { id: "opencode" }, modelId: null });

    const catalogued = {
      ...external,
      id: "codex",
      label: "Codex",
      catalog: {
        ...external.catalog,
        models: [{ id: "gpt-5.6-sol", label: "GPT-5.6-Sol", reasoning: true, efforts: [], supportsFast: false }],
      },
    } as AgentInfo;
    expect(route([catalogued])).toMatchObject({ agent: { id: "codex" }, modelId: "gpt-5.6-sol" });

    const unconfiguredGenet = {
      ...external,
      id: "genet",
      builtin: true,
    } as AgentInfo;
    expect(route([unconfiguredGenet])).toBeNull();
  });

  it("remembers selected filters while creating the exact chosen model", async () => {
    const { client } = creatingClient();
    const sent: unknown[] = [];
    const recording = {
      ...client,
      act: async (type: string, payload: unknown) => {
        sent.push({ type, payload });
        return type === "session.create" ? { ...SESSION, id: "s-new" } : null;
      },
    } as unknown as Client;
    setWorkbenchFixture({ client: recording, sessions: [], activeWorkspaceId: "w1" });
    useWorkbench.getState().newSession("w1", "genet");

    await useWorkbench.getState().setAgentTarget({ agentId: "genet", runtimeValues: {} }, ["Max", "私有"]);
    await useWorkbench.getState().send("hello");

    expect(sent).toContainEqual({
      type: "settings.setAgentPreferences",
      payload: expect.objectContaining({ selectedTags: ["Max", "私有"] }),
    });
    expect(sent).toContainEqual({
      type: "session.create",
      payload: {
        workspaceId: "w1",
        agentId: "genet",
        modelId: null,
        modeId: null,
        runtimeValues: {},
        title: null,
        cwd: null,
      },
    });
  });

  it("starts from the configured ready Agent without a legacy capability list", () => {
    const { client } = creatingClient();
    const claude = {
      id: "claude",
      label: "Claude Code",
      builtin: false,
      source: "user",
      probe: { state: "ready" },
      capabilities: {
        interrupt: true,
        setModel: true,
        setEffort: true,
        setFast: false,
        setMode: true,
        permissions: false,
        resume: true,
        fork: false,
        attachments: true,
      },
      catalog: { models: [], modes: [], commands: [] },
    } as AgentInfo;
    setAgentFixtureState({
      client,
      agents: [claude],
      sessions: [{ ...SESSION, agentId: "claude" }],
      activeSessionId: "s1",
      activeWorkspaceId: "w1",
      preferenceEdit: {
        selectedTags: ["Flash"],
        modelProfiles: [{ agentId: "claude", tags: ["Flash"], cost: "medium" }],
        runtimes: {},
      },
    });

    useWorkbench.getState().newSession();

    expect(useWorkbench.getState().draft?.agentId).toBe("claude");
  });

  it("leaves no second 新会话 tab behind once it is a real conversation", async () => {
    const { client } = creatingClient();
    setWorkbenchFixture({ client, sessions: [], activeWorkspaceId: "w1" });
    useWorkbench.getState().newSession("w1", "genet");

    await useWorkbench.getState().send("hello");

    expect(useWorkbench.getState().tabs.map((tab) => tab.id)).toEqual(["chat:s-new"]);
  });
});

/**
 * "选择思考强度或者权限感觉有延时，是有网络通讯吗？"
 *
 * There is one, and it is unavoidable — the daemon owns the value and an ACP
 * agent may take a round trip of its own to accept it. What is avoidable is
 * waiting for it before the radio the finger is on moves.
 */
describe("switching a runtime axis mid-conversation", () => {
  const pick = (choice: Partial<SessionAgentTarget>) =>
    useWorkbench.getState().setAgentTarget({ agentId: SESSION.agentId, runtimeValues: {}, ...choice }, []);

  const watchScope = () => ({ snapshot: () => undefined, subscribe: () => () => {} });

  function held(confirmed: SessionSummary | null = null) {
    let settle: (() => void) | null = null;
    const client = {
      watchScope,
      act: (name: string) => name !== "session.configure" ? Promise.resolve(null) :
        new Promise((resolve) => { settle = () => resolve(confirmed); }),
    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: "s1" });
    return { release: () => settle?.() };
  }

  it("shows the new level before the machine has answered", async () => {
    const { release } = held();

    const sent = pick({ effortId: "high" });
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("high");

    release();
    await sent;
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("high");
  });

  it("settles an optimistic control on the value the machine confirmed", async () => {
    const { release } = held({ ...SESSION, effortId: "medium" });
    const sent = pick({ effortId: "high" });
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("high");
    release();
    await sent;
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("medium");
  });

  it("puts the old one back when the machine refuses", async () => {
    const client = {
      watchScope,
      act: () => Promise.reject(new Error("agent rejected the mode")),
    } as unknown as Client;
    setWorkbenchFixture({
      client,
      sessions: [SESSION],
      activeSessionId: "s1",
      sessionTimelines: { s1: { ...emptyTimeline(), modeId: "read-only" } },
    });

    await pick({ modeId: "full-access" });

    expect(timelineOf(useWorkbench.getState()).modeId).toBe("read-only");
    expect(useWorkbench.getState().notice).toBe("agent rejected the mode");
  });

  async function refuseEarlierEffort(earlier: string, refuseLatest = false) {
    const outcomes: Array<(value: unknown) => void> = [];
    const rejects: Array<(reason: Error) => void> = [];
    const client = {
      watchScope,
      act: (name: string) => name !== "session.configure" ? Promise.resolve(null) :
        new Promise((resolve, reject) => {
          outcomes.push(resolve);
          rejects.push(reject);
        }),
    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: "s1" });

    const first = pick({ effortId: earlier });
    const second = pick({ effortId: "high" });
    rejects[0]!(new Error("too slow"));
    await first;
    if (refuseLatest) rejects[1]!(new Error("too high"));
    else outcomes[1]!(null);
    await second;

    expect(timelineOf(useWorkbench.getState()).effortId).toBe(refuseLatest ? null : "high");
  }

  it("leaves a later choice alone when an earlier one fails", () => refuseEarlierEffort("medium"));

  it("does not undo a newer pick of the same value", () => refuseEarlierEffort("high"));

  it("restores the confirmed effort when both overlapping picks are refused", () => refuseEarlierEffort("medium", true));

  it("ignores a delayed refusal after switching to another source", async () => {
    let refuse!: (reason: Error) => void;
    const source = { watchScope, act: () => new Promise((_resolve, reject) => { refuse = reject; }) } as unknown as Client;
    setWorkbenchFixture({ client: source, sessions: [SESSION], activeSessionId: "s1" });
    const changing = pick({ effortId: "high" });
    useWorkbench.setState({ client: {} as Client, notice: null });
    refuse(new Error("first daemon refused"));
    await changing;
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("high");
    expect(useWorkbench.getState().notice).toBeNull();
  });

  it("does not install runtime replies or preferences after the same client loses its source", async () => {
    const reply = deferred<SessionSummary>();
    const act = vi.fn((name: string) => name === "session.configure" ? reply.promise : Promise.resolve(null));
    const client = { watchScope, act } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: "s1" });
    const changing = pick({ effortId: "high" });
    clearSourceScopeCache(client);
    reply.resolve({ ...SESSION, effortId: "medium" });
    await changing;
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("high");
    expect(act).toHaveBeenCalledExactlyOnceWith("session.configure", { sessionId: "s1", effortId: "high" });
    expect(useWorkbench.getState().notice).toBeNull();
  });

  it("rolls back only to a confirmed value from the current source", async () => {
    const earlier = deferred<SessionSummary>(), latest = deferred<SessionSummary>();
    const client = {
      watchScope,
      act: vi.fn().mockReturnValueOnce(earlier.promise).mockReturnValueOnce(latest.promise),
    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: "s1" });
    const old = pick({ effortId: "high" });
    clearSourceScopeCache(client);
    useWorkbench.setState({ sessionTimelines: { s1: { ...emptyTimeline(), effortId: "medium" } } });
    const change = pick({ effortId: "extra-high" });
    latest.reject(new Error("new source refused the change"));
    await change;
    earlier.resolve({ ...SESSION, effortId: "high" });
    await old;
    expect(timelineOf(useWorkbench.getState()).effortId).toBe("medium");
    expect(useWorkbench.getState().notice).toBe("new source refused the change");
  });

  it("rolls back a refused runtime change in its original warm tab", async () => {
    let reject!: (error: Error) => void;
    const response = new Promise((_, fail) => { reject = fail; });
    const client = { watchScope, act: () => response } as unknown as Client;
    setWorkbenchFixture({
      client,
      sessions: [SESSION],
      activeSessionId: "s1",
      sessionTimelines: { s1: { ...emptyTimeline(), modeId: "read-only" } },
    });
    const change = pick({ modeId: "full-access" });
    expect(timelineOf(useWorkbench.getState()).modeId).toBe("full-access");
    useWorkbench.setState({ activeSessionId: "s2" });
    reject(new Error("mode refused"));
    await change;
    expect(timelineOf(useWorkbench.getState()).modeId).toBeNull();
    expect(timelineOf(useWorkbench.getState(), "s1").modeId).toBe("read-only");
  });

  it("switches a generic runtime axis optimistically with opaque ids", async () => {
    const calls: unknown[] = [];
    const client = {
      watchScope,
      act: async (type: string, payload: unknown) => {
        calls.push({ type, payload });
        return null;
      },
    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: "s1" });

    await pick({ runtimeValues: { fast: "max" } });

    expect(timelineOf(useWorkbench.getState()).runtimeValues).toEqual({ fast: "max" });
    expect(calls).toContainEqual({
      type: "session.configure",
      payload: { sessionId: "s1", axisId: "fast", valueId: "max" },
    });
  });
  it("rolls back a refused axis without disturbing another confirmed selection", async () => {
    let reject!: (error: Error) => void;
    const client = {
      watchScope: () => ({ snapshot: () => undefined }),
      act: vi.fn((_name: string, args: { axisId: string }) =>
        args.axisId === "speed" ? new Promise((_resolve, refuse) => { reject = refuse; }) : Promise.resolve(null)),
    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: "s1" });
    const failed = pick({ runtimeValues: { speed: "fast" } });
    await pick({ runtimeValues: { detail: "full" } });
    expect(timelineOf(useWorkbench.getState()).runtimeValues).toEqual({ speed: "fast", detail: "full" });

    reject(new Error("speed refused"));
    await failed;
    expect(timelineOf(useWorkbench.getState()).runtimeValues).toEqual({ detail: "full" });
    expect(useWorkbench.getState().notice).toBe("speed refused");
  });

});

describe("machine-global model selection", () => {
  const claude = {
    id: "claude",
    label: "Claude Code",
    builtin: false,
    probe: { state: "ready" },
    capabilities: {
      interrupt: true,
      setModel: true,
      setEffort: true,
      setFast: false,
      setMode: true,
      permissions: false,
      resume: true,
      fork: false,
      attachments: true,
    },
    catalog: {
      models: [
        { id: "sonnet", label: "Sonnet", reasoning: true, efforts: ["low", "high"], inputModalities: [], supportsFast: false },
        { id: "opus", label: "Opus", reasoning: true, efforts: [], inputModalities: [], supportsFast: false },
      ],
      modes: [],
      commands: [],
    },
  } as unknown as AgentInfo;
  const codex = {
    ...claude,
    id: "codex",
    label: "Codex",
    catalog: {
      ...claude.catalog,
      models: [{ id: "gpt-5.6-sol", label: "GPT-5.6-Sol", reasoning: true, efforts: [], inputModalities: ["image", "video"], supportsFast: false }],
    },
  } as AgentInfo;

  const preferences: AgentSelectionPreferences = {
    selectedTags: ["Pro"],
    modelProfiles: [
      { agentId: "claude", modelId: "sonnet", tags: ["Pro"], cost: "high" },
      { agentId: "claude", modelId: "opus", tags: ["Pro"], cost: "medium" },
      {
        agentId: "codex",
        modelId: "gpt-5.6-sol",
        tags: ["Pro", "图片理解", "视频理解"],
        cost: "high",
      },
    ],
    runtimes: { claude: { effortId: "high", runtimeValues: {} } },
  };

  beforeEach(() => {
    setAgentFixtureState({
      agents: [claude, codex],
      sessions: [],
        preferenceEdit: preferences,
    });
  });

  it("uses the same selected tag contract in every workspace", () => {
    useWorkbench.getState().newSession("w1");
    expect(useWorkbench.getState().draft).toMatchObject({
      workspaceId: "w1",
      tags: ["Pro"],
      agentId: "claude",
      modelId: "opus",
    });

    useWorkbench.getState().newSession("w2");
    expect(useWorkbench.getState().draft).toMatchObject({
      workspaceId: "w2",
      tags: ["Pro"],
      agentId: "claude",
      modelId: "opus",
    });
  });

  it("says whether the machine stored the preferences, and puts the old ones back when it did not", async () => {
    let refused = false;
    const client = {
      act: async () => {
        if (refused) throw new Error("机器拒绝了");
        return null;
      },
    } as unknown as Client;
    const before = { presets: [], providers: [], lanEnabled: false, agentPreferences: { ...preferences, selectedTags: ["Max"] } };
    Object.assign(client, {
      watchScope: () => ({ snapshot: () => before, subscribe: () => () => {} }),
    });
    setAgentFixtureState({ agents: [claude, codex], client, preferenceEdit: null });

    expect(await useWorkbench.getState().setAgentPreferences(preferences)).toBe(true);

    refused = true;
    useWorkbench.setState({ preferenceEdit: null });
    const next = { ...preferences, selectedTags: ["Flash"] };
    expect(await useWorkbench.getState().setAgentPreferences(next)).toBe(false);
    expect(agentPreferencesOf(useWorkbench.getState())).toBe(before.agentPreferences);
  });

  it("returns to confirmed settings after two overlapping saves are refused", async () => {
    const earlier = deferred<null>();
    const later = deferred<null>();
    const confirmed = { ...preferences, selectedTags: ["Max"] };
    const client = {
      act: vi.fn().mockReturnValueOnce(earlier.promise).mockReturnValueOnce(later.promise),
      watchScope: () => ({ snapshot: () => ({ agentPreferences: confirmed }), subscribe: () => () => {} }),
    } as unknown as Client;
    setAgentFixtureState({ agents: [claude, codex], client, preferenceEdit: null });

    const first = useWorkbench.getState().setAgentPreferences({ ...preferences, selectedTags: ["Pro"] });
    const second = useWorkbench.getState().setAgentPreferences({ ...preferences, selectedTags: ["Flash"] });
    earlier.reject(new Error("first save refused"));
    await expect(first).resolves.toBe(false);
    expect(agentPreferencesOf(useWorkbench.getState())?.selectedTags).toEqual(["Flash"]);
    later.reject(new Error("second save refused"));
    await expect(second).resolves.toBe(false);
    expect(agentPreferencesOf(useWorkbench.getState())).toBe(confirmed);
  });

  it.each(["unavailable", "absent", "catalog-missing"] as const)(
    "preserves saved models hidden by %s when saving a visible model edit",
    async (hiddenBy) => {
      // The Beta settings editor omitted three saved Claude rows when its
      // probe was unavailable. Inspect the persistence request, not the draft.
      const calls: AgentSelectionPreferences[] = [];
      const client = {
        act: async (_name: string, preferences: AgentSelectionPreferences) => {
          calls.push(preferences);
          return null;
        },
      } as unknown as Client;
      const hiddenAgent = hiddenBy === "unavailable"
        ? { ...claude, probe: { state: "unavailable" } }
        : { ...claude, catalog: { ...claude.catalog, models: [] } };
      setAgentFixtureState({
        client,
        agents: hiddenBy === "absent" ? [codex] : [hiddenAgent as AgentInfo, codex],
      });
      const visible = { ...preferences.modelProfiles![2]!, cost: "low" as const };
      const next = { ...preferences, modelProfiles: [visible] };

      expect(await useWorkbench.getState().setAgentPreferences(next)).toBe(true);

      const expected = { ...next, modelProfiles: [visible, ...preferences.modelProfiles!.slice(0, 2)] };
      expect(calls).toEqual([expected]);
      expect(agentPreferencesOf(useWorkbench.getState())).toEqual(expected);
    },
  );

  it("removes visible catalog models without resurrecting them as hidden settings", async () => {
    const calls: AgentSelectionPreferences[] = [];
    setAgentFixtureState({ agents: [claude, codex], client: {
      act: async (_name: string, preferences: AgentSelectionPreferences) => {
        calls.push(preferences);
        return null;
      },
    } as unknown as Client });
    const next = { ...preferences, modelProfiles: [preferences.modelProfiles![2]!] };
    expect(await useWorkbench.getState().setAgentPreferences(next)).toBe(true);
    expect(calls).toEqual([next]);
    expect(agentPreferencesOf(useWorkbench.getState())?.modelProfiles).toEqual(next.modelProfiles);
  });

  it("restores hidden profiles and visible edits together when a save is refused", async () => {
    setAgentFixtureState({
      agents: [codex],
      preferenceEdit: null,
      client: {
        act: async () => { throw new Error("save refused"); },
        watchScope: () => ({ snapshot: () => ({ agentPreferences: preferences }), subscribe: () => () => {} }),
      } as unknown as Client,
    });
    const next = { ...preferences, modelProfiles: [{ ...preferences.modelProfiles![2]!, cost: "low" as const }] };
    expect(await useWorkbench.getState().setAgentPreferences(next)).toBe(false);
    expect(agentPreferencesOf(useWorkbench.getState())).toBe(preferences);
  });

  it("changes filter tags without silently replacing the draft model", async () => {
    const calls: Array<{ type: string; payload?: unknown }> = [];
    const client = {
      act: async (type: string, payload: AgentSelectionPreferences) => {
        calls.push({ type, payload });
        return null;
      },
      call: async (request: { type: string; payload?: unknown }) => {
        calls.push(request);
        return undefined;
      },
    } as unknown as Client;
    setAgentFixtureState({ agents: [claude, codex], client });
    useWorkbench.getState().newSession("w1");

    await useWorkbench.getState().setAgentTarget({ agentId: "claude", modelId: "opus", runtimeValues: {} }, ["Flash"]);

    expect(useWorkbench.getState().draft).toMatchObject({
      tags: ["Flash"],
      agentId: "claude",
      modelId: "opus",
    });
    expect(calls.map((request) => request.type)).toEqual(["settings.setAgentPreferences"]);
    expect(agentPreferencesOf(useWorkbench.getState())?.modelProfiles).toEqual(
      preferences.modelProfiles,
    );
    expect(localStorage.getItem("genehub.runtime.by-workspace")).toBeNull();
  });

  it("does not re-resolve an open draft when live costs change", async () => {
    const sent: Array<{ type: string; payload?: Record<string, unknown> }> = [];
    const client = {
      identity: { machineId: "m_send" },
      act: async (type: string, payload: Record<string, unknown>) => {
        sent.push({ type, payload });
        return type === "session.create" ? { ...SESSION, id: "s-ranked", agentId: "claude", modelId: "opus" } : null;
      },
      stream: fixtureTimeline(async () => ({
        snapshot: {
          seq: 0,
          items: [],
          summary: { ...SESSION, id: "s-ranked", agentId: "claude", modelId: "opus" },
        },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    setAgentFixtureState({ agents: [claude, codex], client });
    useWorkbench.getState().newSession("w1");

    const reordered: AgentSelectionPreferences = {
      ...preferences,
      modelProfiles: preferences.modelProfiles?.map((profile) => ({
        ...profile,
        cost:
          profile.agentId === "codex"
            ? ("veryLow" as const)
            : profile.modelId === "opus"
              ? ("veryHigh" as const)
              : profile.cost,
      })),
    };
    await useWorkbench.getState().setAgentPreferences(reordered);

    expect(useWorkbench.getState().draft).toMatchObject({
      tags: ["Pro"],
      agentId: "claude",
      modelId: "opus",
    });

    await useWorkbench.getState().send("keep the model I picked");
    expect(sent.find((request) => request.type === "session.create")?.payload).toEqual({
      workspaceId: "w1",
      agentId: "claude",
      modelId: "opus",
      modeId: null,
      runtimeValues: {},
      title: null,
      cwd: null,
    });
  });

  it("creates the chosen model, then migrates for an unsupported image", async () => {
    const sent: Array<{ type: string; payload?: Record<string, unknown> }> = [];
    const client = {
      act: async (type: string, payload: Record<string, unknown>) => {
        sent.push({ type, payload });
        if (type === "session.route") {
          return {
            ...SESSION,
            id: "s-media",
            agentId: "codex",
            modelId: "gpt-5.6-sol",
            routingTags: ["Pro"],
            mediaTags: ["图片理解"],
          };
        }
        return type === "session.create" ? { ...SESSION, id: "s-media", agentId: "claude", modelId: "opus" } : null;
      },
      identity: { machineId: "machine-1", features: ["agent-tag-routing.v1"] },
      stream: fixtureTimeline(async () => ({
        snapshot: {
          seq: 0,
          items: [],
          summary: { ...SESSION, id: "s-media", agentId: "claude", modelId: "opus" },
        },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    setAgentFixtureState({
      agents: [claude, codex],
      client,
      preferenceEdit: preferences,
    });
    useWorkbench.getState().newSession("w1");

    await useWorkbench.getState().send("看一下这张图", [
      { name: "screen.png", mime: "image/png", dataBase64: "AAA" },
    ]);

    expect(sent.find((request) => request.type === "session.create")?.payload).toEqual({
      workspaceId: "w1",
      agentId: "claude",
      modelId: "opus",
      modeId: null,
      runtimeValues: {},
      title: null,
      cwd: null,
    });
    expect(sent.find((request) => request.type === "session.route")?.payload).toEqual({
      sessionId: "s-media",
      tags: ["Pro"],
      mediaTags: ["图片理解"],
    });
  });

  it("keeps an existing conversation on its model when only filters change", async () => {
    const calls: Array<{ type: string; payload?: unknown }> = [];
    const client = {
      act: async (type: string, payload: AgentSelectionPreferences) => {
        calls.push({ type, payload });
        return null;
      },
      call: async (request: { type: string; payload?: unknown }) => {
        calls.push(request);
        return undefined;
      },
    } as unknown as Client;
    setAgentFixtureState({
      agents: [claude, codex],
      client,
      sessions: [{ ...SESSION, agentId: "claude" }],
      activeSessionId: "s1",
      activeWorkspaceId: "w1",
      draft: null,
    });

    await useWorkbench.getState().setAgentTarget({ agentId: "claude", runtimeValues: {} }, ["Flash"]);

    expect(useWorkbench.getState().activeSessionId).toBe("s1");
    expect(useWorkbench.getState().draft).toBeNull();
    expect(calls.map((request) => request.type)).toEqual(["settings.setAgentPreferences"]);
    expect(readSessions(useWorkbench.getState())[0]).toMatchObject({ agentId: "claude" });
  });

  it("switches the exact Agent and model in place when the user chooses one", async () => {
    const calls: Array<{ type: string; payload?: unknown }> = [];
    const original = { ...SESSION, agentId: "claude", modelId: "opus" };
    const { client, publishSummary } = stubClient(original);
    client.act = vi.fn(async (type: string, payload: unknown) => {
      calls.push({ type, payload });
      if (type !== "session.switchAgent") return null;
      const selected = { ...SESSION, agentId: "codex", modelId: "gpt-5.6-sol" };
      publishSummary(selected);
      return selected;
    }) as Client["act"];
    setAgentFixtureState({
      agents: [claude, codex],
      client,
      sessions: [original],
      activeSessionId: "s1",
      activeWorkspaceId: "w1",
      draft: null,
    });

    await useWorkbench.getState().selectSession(SESSION.id);
    await useWorkbench.getState().setAgentTarget(
      { agentId: "codex", modelId: "gpt-5.6-sol", effortId: "high", runtimeValues: {} },
      ["Pro"],
    );

    expect(useWorkbench.getState().activeSessionId).toBe("s1");
    expect(useWorkbench.getState().draft).toBeNull();
    expect(readSessions(useWorkbench.getState())[0]).toMatchObject({
      id: "s1",
      agentId: "codex",
      modelId: "gpt-5.6-sol",
    });
    expect(calls[0]).toEqual({
      type: "session.switchAgent",
      payload: {
        sessionId: "s1",
        target: {
          agentId: "codex",
          modelId: "gpt-5.6-sol",
          effortId: "high",
          runtimeValues: {},
        },
      },
    });
    expect(calls.map((request) => request.type)).toEqual([
      "session.switchAgent",
      "settings.setAgentPreferences",
    ]);
  });

  it("retargets the same Agent in place instead of switching while a turn runs", async () => {
    const calls: Array<{ type: string; payload?: unknown }> = [];
    const client = {
      act: async (type: string, payload: AgentSelectionPreferences) => {
        calls.push({ type, payload });
        return null;
      },
    } as unknown as Client;
    setAgentFixtureState({
      agents: [claude, codex],
      client,
      sessions: [
        {
          ...SESSION,
          agentId: "codex",
          modelId: "gpt-5.6-sol",
          effortId: "medium",
          runtimeValues: { verbosity: "normal" },
        },
      ],
      activeSessionId: "s1",
      activeWorkspaceId: "w1",
      draft: null,
      preferenceEdit: { selectedTags: [], runtimes: {} },
    });

    await useWorkbench.getState().setAgentTarget(
      {
        agentId: "codex",
        modelId: "gpt-5.7",
        effortId: "high",
        fast: true,
        runtimeValues: { verbosity: "brief" },
      },
      ["Pro"],
    );

    // The daemon retargets model, effort and runtime axes on a live session
    // without rebinding the Agent-native context, so no switchAgent is issued.
    expect(calls.find((request) => request.type === "session.switchAgent")).toBeUndefined();
    expect(calls.filter(request => request.type === "session.configure").map(request => request.payload)).toEqual([
      { sessionId: "s1", modelId: "gpt-5.7" },
      { sessionId: "s1", effortId: "high" },
      { sessionId: "s1", fast: true },
      { sessionId: "s1", axisId: "verbosity", valueId: "brief" },
    ]);
    const preferencesWrites = calls.filter(request => request.type === "settings.setAgentPreferences");
    expect(preferencesWrites).toHaveLength(1);
    expect(preferencesWrites[0]?.payload).toMatchObject({ selectedTags: ["Pro"] });
    expect(timelineOf(useWorkbench.getState())).toMatchObject({
      modelId: "gpt-5.7",
      effortId: "high",
      fast: true,
      runtimeValues: { verbosity: "brief" },
    });
  });

  it("stops applying one model pick when the user switches to another session", async () => {
    let accept!: () => void;
    const paused = new Promise<null>(resolve => { accept = () => resolve(null); });
    const act = vi.fn(() => paused);
    const client = { act } as unknown as Client;
    setAgentFixtureState({
      agents: [codex],
      client,
      sessions: [{ ...SESSION, agentId: "codex", modelId: "gpt-5.6-sol", effortId: "medium" }],
      activeSessionId: SESSION.id,
      activeWorkspaceId: "w1",
      draft: null,
    });

    const choosing = useWorkbench.getState().setAgentTarget({
      agentId: "codex", modelId: "gpt-5.7", effortId: "high", runtimeValues: {},
    }, ["Pro"]);
    expect(act).toHaveBeenCalledWith("session.configure", { sessionId: SESSION.id, modelId: "gpt-5.7" });
    useWorkbench.setState({ activeSessionId: "s-other" });
    accept();
    await choosing;
    expect(act).toHaveBeenCalledTimes(1);
  });

  it("migrates an existing non-image conversation before its next image", async () => {
    const calls: Array<{ type: string; payload?: Record<string, unknown> }> = [];
    const original = { ...SESSION, agentId: "claude" };
    const { client, publishSummary } = stubClient(original);
    Object.assign(client, { identity: { machineId: "m_send", features: ["agent-tag-routing.v1"] } });
    client.act = vi.fn(async (type: string, payload: Record<string, unknown>) => {
      calls.push({ type, payload });
      if (type !== "session.route") return null;
      const routed = {
        ...SESSION, agentId: "codex", modelId: "gpt-5.6-sol",
        routingTags: ["Pro"], mediaTags: ["图片理解"],
      };
      publishSummary(routed);
      return routed;
    }) as Client["act"];
    setAgentFixtureState({
      agents: [claude, codex],
      client,
      sessions: [original],
      activeSessionId: "s1",
      activeWorkspaceId: "w1",
      draft: null,
    });

    await useWorkbench.getState().selectSession(SESSION.id);
    await useWorkbench.getState().send("继续看图", [
      { name: "legacy.png", mime: "image/png", dataBase64: "AAA" },
    ]);

    expect(calls.map((request) => request.type)).toEqual(["session.route", "session.send"]);
    expect(calls[0]?.payload).toEqual({
      sessionId: "s1",
      tags: ["Pro"],
      mediaTags: ["图片理解"],
    });
    expect(readSessions(useWorkbench.getState())[0]).toMatchObject({
      id: "s1",
      agentId: "codex",
      routingTags: ["Pro"],
      mediaTags: ["图片理解"],
    });
  });

  it("keeps an unmatched custom tag visible without inventing a fallback Agent", () => {
    useWorkbench.getState().newSession("w1", null, { tags: ["私有且未配置"] });
    expect(useWorkbench.getState().draft).toMatchObject({
      tags: ["私有且未配置"],
      agentId: null,
      modelId: null,
    });
  });
});

/** "会话没有删除和重命名功能" — both go through the daemon and come back here. */
describe("renaming and deleting a conversation", () => {
  function answering(reply: (type: string) => unknown) {
    const asked: string[] = [];
    return {
      asked,
      client: {
        act: async (name: string) => {
          asked.push(name);
          return reply(name);
        },
        stream: fixtureTimeline(async () => ({
          snapshot: { seq: 0, items: [], summary: SESSION },
          replayed: [],
          reset: false,
        }), async () => {}),

      } as unknown as Client,
    };
  }

  it("shows the name the machine stored in the list and selected session", async () => {
    const { client, publishSummary } = stubClient();
    let reply!: (summary: SessionSummary) => void;
    client.act = vi.fn(() => new Promise<SessionSummary>(resolve => { reply = resolve; })) as Client["act"];
    useWorkbench.setState({ client });
    await useWorkbench.getState().selectSession("s1");

    const rename = useWorkbench.getState().editSessionMetadata({ sessionId: "s1", title: "  发布收尾  " });
    expect(client.act).toHaveBeenCalledWith("session.updateMeta", { sessionId: "s1", title: "发布收尾" });
    expect(readSessions(useWorkbench.getState())[0]?.title).toBeUndefined();
    publishSummary({ title: "发布收尾" });
    expect(readSessions(useWorkbench.getState())[0]?.title).toBe("发布收尾");
    expect(catalogSession(client, useWorkbench.getState().activeSessionId)?.title).toBe("发布收尾");

    publishSummary({ title: "已由另一端更新" });
    reply({ ...SESSION, title: "发布收尾" });
    expect(await rename).toBe(true);
    expect(readSessions(useWorkbench.getState())[0]?.title).toBe("已由另一端更新");
    expect(catalogSession(client, useWorkbench.getState().activeSessionId)?.title).toBe("已由另一端更新");
  });

  it("names an untitled session when a forward is parked, before anything is sent", async () => {
    const untitled = { ...SESSION, id: "s-new", title: undefined };
    const published = { ...untitled, title: "转发自「给我编写一个小游戏来体验」" };
    const client = stubClient(untitled);
    const action = vi.fn(async () => {
      client.publishSummary(published);
      return null;
    });
    client.client.act = action as Client["act"];
    setWorkbenchFixture({
      client: client.client,
      sessions: [untitled],
      activeSessionId: "s-new",
      tabs: [{ id: "chat:s-new", kind: "chat", title: "新会话", sessionId: "s-new" }],
    });
    await useWorkbench.getState().selectSession("s-new");

    await useWorkbench.getState().setForwardDraft({
      sessionId: "s-new",
      capsule: "<genehub-chat-history>\nSource session: s-src\n</genehub-chat-history>",
      itemCount: 2,
      estimatedTokens: 20,
      sourceSessionId: "s-src",
      sourceTitle: "给我编写一个小游戏来体验",
    });

    expect(readSessions(useWorkbench.getState()).find((entry) => entry.id === "s-new")?.title).toBe(
      "转发自「给我编写一个小游戏来体验」",
    );
    expect(catalogSession(client.client, useWorkbench.getState().activeSessionId)?.title).toBe("转发自「给我编写一个小游戏来体验」");
  });

  it("does not rename a session that already has a name when a forward is parked", async () => {
    const named = { ...SESSION, id: "s-old", title: "既有会话" };
    const asked = vi.fn(async () => null);
    const client = { act: asked } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [named], activeSessionId: "s-old" });

    await useWorkbench.getState().setForwardDraft({
      sessionId: "s-old",
      capsule: "<genehub-chat-history>\n</genehub-chat-history>",
      itemCount: 1,
      estimatedTokens: 10,
      sourceSessionId: "s-src",
      sourceTitle: "另一段",
    });

    expect(asked).toHaveBeenCalledOnce();
    expect(asked).toHaveBeenCalledWith("session.drafts.edit", expect.objectContaining({ nameSession: true }));
    expect(readSessions(useWorkbench.getState())[0]?.title).toBe("既有会话");
  });

  it("does not ask the machine to call a session nothing", async () => {
    const { client, asked } = answering(() => undefined);
    useWorkbench.setState({ client });

    await useWorkbench.getState().editSessionMetadata({ sessionId: "s1", title: "   " });

    expect(asked).toEqual([]);
  });

  it("takes the row, its tab and the open conversation with it", async () => {
    const { client, asked } = answering(type => type === "session.delete" ? null : undefined);
    setWorkbenchFixture({
      client, sessions: [SESSION],
      activeSessionId: "s1",
      tabs: [{ id: "chat:s1", kind: "chat", title: "新会话", sessionId: "s1" }],
      activeTabId: "chat:s1",
    });

    await useWorkbench.getState().deleteSession("s1");

    expect(asked).toContain("session.delete");
    expect(readSessions(useWorkbench.getState())).toEqual([SESSION]);
    publishCatalogFixture(client, { sessions: [] });
    expect(readSessions(useWorkbench.getState())).toEqual([]);
    expect(useWorkbench.getState().tabs).toEqual([]);
    expect(useWorkbench.getState().activeSessionId).toBeNull();
  });
  it("leaves the newly selected machine untouched when a deletion reply arrives late", async () => {
    let complete!: () => void;
    const { client } = answering(() => new Promise<null>(resolve => {
      complete = () => resolve(null);
    }));
    const replacement = answering(() => undefined).client;
    setWorkbenchFixture({ client, sessions: [SESSION], activeSessionId: SESSION.id });
    const pending = useWorkbench.getState().deleteSession(SESSION.id);
    setWorkbenchFixture({ client: replacement, sessions: [SESSION] });
    complete();

    expect(await pending).toBe(false);
    expect(readSessions(useWorkbench.getState())).toEqual([SESSION]);
    expect(useWorkbench.getState().activeSessionId).toBe(SESSION.id);
  });

  it("keeps the row and active tab when deletion was not acknowledged", async () => {
    const {client} = answering(() => undefined);
    setWorkbenchFixture({client, sessions:[SESSION], activeSessionId:"s1",tabs:[{id:"chat:s1",kind:"chat",title:"新会话",sessionId:"s1"}],activeTabId:"chat:s1"});
    expect(await useWorkbench.getState().deleteSession("s1")).toBe(false);
    expect(readSessions(useWorkbench.getState()).map(s => s.id)).toEqual(["s1"]);
    expect(useWorkbench.getState().activeSessionId).toBe("s1");
    expect(useWorkbench.getState().tabs.map(tab => tab.id)).toEqual(["chat:s1"]);
  });

});

/**
 * A daemon answers one request per connection at a time and drops the whole
 * connection once too many go unanswered. Both of the ways this store used to
 * outrun it ended the same way: a turn cut off mid-flight, and a person told
 * only that the outcome was unknown.
 */
it.each([
  { id: "other", archived: true },
  { id: "s1", archived: false },
  { id: "s1" },
])("does not confirm an archive with the wrong receipt: %j", async receipt => {
  const client = { act: vi.fn(async () => receipt) } as unknown as Client;
  setWorkbenchFixture({ client, sessions: [SESSION] });
  await expect(useWorkbench.getState().editSessionMetadata({ sessionId: "s1", archived: true })).resolves.toBe(false);
  expect(client.act).toHaveBeenCalledWith("session.updateMeta", { sessionId: "s1", archived: true });
});

describe("asking the machine about rounds", () => {
  it.each(["item", "page"] as const)("discards a late history %s after access is revoked", async kind => {
    let deliver!: (value: SessionSnapshot & Pick<SessionNarrativePage, "source">) => void;
    const client = {
      readScope: () => new Promise(resolve => { deliver = resolve; }),
    } as unknown as Client;
    const timeline = emptyTimeline();
    useWorkbench.setState({ client, connection: "ready", activeSessionId: "s1", sessionTimelines: { s1: timeline } });
    confirmHistorySnapshot(sourceScopeCache(client), "s1", { items: [], historyWindowed: true, historyBefore: "current" });
    const confirmed = publishCatalogFixture(client, { sessions: [SESSION] });

    const state = useWorkbench.getState();
    const pending = kind === "item" ? state.loadNarrativeItem("older") : state.loadHistory();
    await vi.waitFor(() => expect(deliver).toBeTypeOf("function"));
    fixtureCatalogSnapshots.set(client, { ...confirmed, state: "denied" });
    deliver({ source: narrativeSource(), summary: SESSION, seq: 1, pendingPermissions: [],
      items: [{ id: "older", type: "userMessage", text: "No longer accessible", attachments: [] }], historyWindowed: true });
    await pending;

    expect(useWorkbench.getState().sessionTimelines.s1).toBe(timeline);
    expect(timelineNarrative(client, "s1").items).toEqual([]);
    expect(historyFor(client, "s1").rounds).toEqual([]);
  });

  it.each(["item", "page"] as const)("discards an in-flight history %s after the selected session cache is cleared", async kind => {
    let deliver!: (value: SessionSnapshot & Pick<SessionNarrativePage, "source">) => void;
    const client = { readScope: () => new Promise(resolve => { deliver = resolve; }) } as unknown as Client;
    const timeline = emptyTimeline();
    useWorkbench.setState({ client, connection: "ready", activeSessionId: "s1", sessionTimelines: { s1: timeline } });
    confirmHistorySnapshot(sourceScopeCache(client), "s1", { items: [], historyWindowed: true, historyBefore: "current" });
    const state = useWorkbench.getState();
    const pending = kind === "item" ? state.loadNarrativeItem("older") : state.loadHistory();
    await vi.waitFor(() => expect(deliver).toBeTypeOf("function"));
    clearHistory(client, ["s1"]);
    deliver({ source: narrativeSource(), summary: SESSION, seq: 1, pendingPermissions: [],
      historyWindowed: true, items: [{ id: "older", type: "userMessage", text: "Obsolete history", attachments: [] }] });
    await pending;
    expect(useWorkbench.getState().sessionTimelines.s1).toBe(timeline);
    expect(timelineNarrative(client, "s1").items).toEqual([]);
  });

  it("discards a different session's history without consuming the cursor", async () => {
    const foreign: SessionSnapshot = {
      summary: { ...SESSION, id: "different" },
      seq: 2, pendingPermissions: [], historyWindowed: true, historyBefore: "foreign",
      items: [{ id: "older", type: "userMessage", text: "Different session", attachments: [] }],
    };
    const readScope = vi.fn().mockResolvedValueOnce(foreign)
      .mockResolvedValueOnce({ ...foreign, summary: SESSION, items: [], historyBefore: null });
    const client = { readScope } as unknown as Client;
    useWorkbench.setState({ client, connection: "ready", activeSessionId: "s1" });
    confirmHistorySnapshot(sourceScopeCache(client), "s1", { items: [], historyWindowed: true, historyBefore: "current" });

    await expect(useWorkbench.getState().loadHistory()).rejects.toThrow("目标机器没有返回所需会话的历史");
    expect(historyFor(client, "s1").before).toBe("current");
    expect(timelineNarrative(client, "s1").items).toEqual([]);
    await useWorkbench.getState().loadHistory();
    expect(historyFor(client, "s1").before).toBeUndefined();
  });

  it("retains the accepted page cursor on an overlapping reconnect and consumes it once", async () => {
    const user = (id: string) => ({ id, type: "userMessage" as const, text: id, attachments: [] });
    const snapshot = (items: SessionSnapshot["items"], historyBefore?: string): SessionSnapshot => ({
      summary: SESSION, seq: 1, pendingPermissions: [], historyWindowed: true, historyBefore, items,
    });
    let resume: ((value: TimelineSnapshot) => void) | undefined;
    let deliver!: (value: SessionSnapshot) => void;
    const readScope = vi.fn(() => new Promise<SessionSnapshot>(resolve => { deliver = resolve; }));
    const client = {
      readScope,
      stream: fixtureTimeline(async (_id, handlers) => {
        resume = snapshot => handlers.onSnapshot?.(snapshot, false);
        return { snapshot: snapshot([user("current")], "current") };
      }),
    } as unknown as Client;
    useWorkbench.setState({ client, connection: "ready" });
    await useWorkbench.getState().selectSession("s1");
    const state = useWorkbench.getState();
    expect(state.sessionTimelines.s1).not.toHaveProperty("items");
    const admitted: Array<[string | undefined, string[]]> = [];
    const stop = subscribeScopeCache(sourceScopeCache(client), () => admitted.push([
      historyFor(client, "s1").before, timelineNarrative(client, "s1").items.map(item => item.id),
    ]));
    const earlier = state.loadHistory();
    await vi.waitFor(() => expect(readScope).toHaveBeenCalledTimes(1));
    deliver(snapshot([user("older")], "older"));
    await earlier;
    stop();
    expect(admitted).toEqual([["older", ["older", "current"]]]);
    expect(useWorkbench.getState().sessionTimelines.s1).toBe(state.sessionTimelines.s1);
    resume?.({ ...snapshot([user("current"), user("newest")], "current"), observation: confirmationFixture(2) });
    expect(historyFor(client, "s1").before).toBe("older");

    const done = Promise.all([state.loadHistory(), state.loadHistory()]);
    await vi.waitFor(() => expect(readScope).toHaveBeenCalledTimes(2));
    expect(readScope).toHaveBeenLastCalledWith("session.history", { sessionId: "s1", recentRounds: 10, beforeItemId: "older" });
    deliver(snapshot([user("first")]));
    await done;
    expect(readScope).toHaveBeenCalledTimes(2);
    expect(historyFor(client, "s1").before).toBeUndefined();
    expect(timelineOf(useWorkbench.getState(), "s1").items.map(item => item.id)).toEqual(["first", "older", "current", "newest"]);
  });

  it("keeps newer live content when an exact history read returns late", async () => {
    const item = (text: string) => ({ id: "message", type: "assistantMessage" as const, text });
    let deliver!: (value: SessionNarrativePage) => void;
    let fire: ((value: TimelineUpdate) => void) | undefined;
    const client = {
      readScope: () => new Promise(resolve => { deliver = resolve; }),
      stream: fixtureTimeline(async (_id, handlers) => {
        fire = handlers.onEvent;
        return { snapshot: { summary: SESSION, seq: 1, pendingPermissions: [], items: [item("excerpt")], historyExcerptIds: ["message"] } };
      }),
    } as unknown as Client;
    useWorkbench.setState({ client, connection: "ready" });
    await useWorkbench.getState().selectSession("s1");
    const pending = useWorkbench.getState().loadNarrativeItem("message");
    await vi.waitFor(() => expect(deliver).toBeTypeOf("function"));
    fire?.({ sessionId: "s1", seq: 2, event: { type: "itemDelta", turnId: "turn", itemId: "message", delta: { kind: "text", delta: " missing prefix" } } });
    expect(timelineNarrative(client, "s1").items).toEqual([item("excerpt")]);
    fire?.({ sessionId: "s1", seq: 3, event: { type: "item", turnId: "turn", item: item("latest") } });
    const runtime = useWorkbench.getState().sessionTimelines.s1;
    fire?.({ sessionId: "s1", seq: 4, event: { type: "itemDelta", turnId: "turn", itemId: "message", delta: { kind: "text", delta: " live" } } });
    expect(useWorkbench.getState().sessionTimelines.s1).toBe(runtime);
    expect(timelineNarrative(client, "s1").items).toEqual([item("latest live")]);
    deliver({ source: narrativeSource(), items: [item("older full body")] });
    await pending;
    expect(timelineOf(useWorkbench.getState(), "s1").items).toEqual([item("latest live")]);
    fire?.({ sessionId: "s1", seq: 5, event: { type: "sessionStatusChanged", status: "running" } });
    expect(timelineOf(useWorkbench.getState(), "s1").status).toBe("running");
    expect(useWorkbench.getState().sessionTimelines.s1).not.toHaveProperty("status");
    clearHistory(client, ["s1"]);
    expect(timelineOf(useWorkbench.getState(), "s1").status).toBe("idle");
  });

  it("keeps older trunks in place when the live page refreshes", async () => {
    const round = {
      roundId: "r1",
      userItemId: "u1",
      startedAtMs: 1,
      endedAtMs: 0,
      outcome: "running" as const,
      trunkCount: 4,
    };
    const trunk = (index: number) => ({
      index,
      firstItemId: `t${index}`,
      blobCount: 1,
      title: `trunk ${index}`,
      batches: [],
    });
    const timeline = emptyTimeline();
    const client = {
      readScope: async (_scope: string, query: { cursor?: string }) => query.cursor
        ? { round, trunks: [trunk(0), trunk(1)], nextCursor: undefined }
        : { round, trunks: [trunk(2), trunk(3)], nextCursor: "before:2" },
    } as unknown as Client;
    useWorkbench.setState({
      client,
      activeSessionId: "s1",
      sessionTimelines: { s1: timeline },
    });

    confirmHistorySnapshot(sourceScopeCache(client), "s1", { items: [], rounds: [round] });
    const cache = sourceScopeCache(client);
    const pageKey = roundLayerKey("s1", "r1");
    (cache.queries ??= new Map()).set(pageKey, { ...cache.queries?.get(pageKey), cursor: "before:2" });
    updateScopeObjects(cache, [[pageKey, { trunks: [trunk(2)] }]], []);

    const loadOlder = () => useWorkbench.getState().loadRound("r1", "before:2");
    await Promise.all([loadOlder(), loadOlder()]);
    expect(historyFor(client, "s1").layers.r1?.trunks.map(({ index }) => index)).toEqual([0, 1, 2]);

    await useWorkbench.getState().loadRound("latest");

    expect(historyFor(client, "s1").layers.r1?.trunks.map(({ index }) => index)).toEqual(
      [0, 1, 2, 3],
    );
    expect(historyFor(client, "s1").layers.r1?.nextCursor).toBeUndefined();
  });

  it("does not let a slow first page replace the confirmed round observation", async () => {
    let reply!: (layer: RoundLayer) => void;
    const client = {
      readScope: () => new Promise<RoundLayer>(resolve => { reply = resolve; }),
    } as unknown as Client;
    const round: RoundLayer["round"] = {
      roundId: "r1", userItemId: "u1", startedAtMs: 1, endedAtMs: 2, outcome: "completed", trunkCount: 1,
    };
    const trunk = { index: 0, firstItemId: "t0", title: "confirmed", blobCount: 0, batches: [] };
    useWorkbench.setState({ client, activeSessionId: "s1", connection: "ready" });

    const pending = useWorkbench.getState().loadRound("r1");
    await Promise.resolve();
    confirmRoundPage(client, "s1", { round, trunks: [trunk] });
    reply({ round: { ...round, outcome: "running" }, trunks: [{ ...trunk, title: "stale" }] });
    await pending;

    expect(historyFor(client, "s1").layers.r1?.trunks).toEqual([trunk]);
  });

  it("keeps settled round details when a running page arrives later", async () => {
    const running: RoundLayer["round"] = {
      roundId: "r1", userItemId: "u1", startedAtMs: 1, endedAtMs: 0, outcome: "running", trunkCount: 1,
    };
    const settled = { ...running, endedAtMs: 9, outcome: "completed" as const };
    const page = (round: RoundLayer["round"], title: string): RoundLayer => {
      const summary = { index: 0, firstItemId: "t0", title, blobCount: 0, batches: [] };
      return { round, trunks: [summary], expandedTrunk: { summary, batches: [] } };
    };
    const client = { readScope: async () => page(running, "running body") } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: "s1", connection: "ready" });
    const confirmed = page(settled, "settled body");
    confirmRoundPage(client, "s1", confirmed);

    await useWorkbench.getState().loadRound("latest");

    expect(historyFor(client, "s1").trunk("r1:0")).toEqual(confirmed.expandedTrunk);
    expect(confirmRoundPage(client, "s1", page(running, "old watch body"))).toBeNull();
    expect(historyFor(client, "s1").rounds).toEqual([settled]);
    expect(historyFor(client, "s1").layers.r1?.trunks).toEqual(confirmed.trunks);
    expect(historyFor(client, "s1").trunk("r1:0")).toEqual(confirmed.expandedTrunk);
  });

  it("does not republish a page after its session history was cleared", async () => {
    let reply!: (layer: RoundLayer) => void;
    const client = {
      readScope: () => new Promise<RoundLayer>(resolve => { reply = resolve; }),
    } as unknown as Client;
    const round: RoundLayer["round"] = {
      roundId: "r1", userItemId: "u1", startedAtMs: 1, endedAtMs: 2, outcome: "completed", trunkCount: 1,
    };
    useWorkbench.setState({ client, activeSessionId: "s1", connection: "ready" });

    const pending = useWorkbench.getState().loadRound("r1");
    await Promise.resolve();
    clearHistory(client, ["s1"]);
    reply({ round, trunks: [{ index: 0, firstItemId: "t0", title: "stale", blobCount: 0, batches: [] }] });
    await pending;

    expect(historyFor(client, "s1").rounds).toEqual([]);
    expect(historyFor(client, "s1").layers).toEqual({});
  });

  it("does not republish an older page after its session history was cleared", async () => {
    let reply!: (layer: RoundLayer) => void;
    const client = {
      readScope: () => new Promise<RoundLayer>(resolve => { reply = resolve; }),
    } as unknown as Client;
    const round: RoundLayer["round"] = {
      roundId: "r1", userItemId: "u1", startedAtMs: 1, endedAtMs: 2, outcome: "completed", trunkCount: 2,
    };
    useWorkbench.setState({ client, activeSessionId: "s1", connection: "ready" });
    confirmRoundPage(client, "s1", { round, trunks: [{
      index: 1, firstItemId: "t1", blobCount: 0, title: "newer", batches: [],
    }], nextCursor: "cursor-1" });

    const pending = useWorkbench.getState().loadRound("r1", "cursor-1");
    await Promise.resolve();
    clearHistory(client, ["s1"]);
    reply({ round, trunks: [{
      index: 0, firstItemId: "t0", blobCount: 0, title: "stale", batches: [],
    }], nextCursor: "cursor-0" });
    await pending;

    expect(historyFor(client, "s1").rounds).toEqual([]);
    expect(historyFor(client, "s1").layers).toEqual({});
  });

  it("keeps the open trunk body when a live summary changes", async () => {
    const round = {
      roundId: "r1",
      userItemId: "u1",
      startedAtMs: 1,
      endedAtMs: 0,
      outcome: "running" as const,
      trunkCount: 1,
    };
    const summary = {
      index: 0,
      firstItemId: "t0",
      blobCount: 1,
      title: "先看",
      batches: [{ index: 0, firstItemId: "b0", blobCount: 1, text: "先看一下。" }],
      llmRounds: 1,
      startedAtMs: 1,
      durationMs: 10,
    };
    const nextSummary = { ...summary, blobCount: 2, llmRounds: 2, durationMs: 40 };
    const detail = {
      summary,
      batches: [
        {
          summary: summary.batches[0]!,
          monologue: "先看一下。",
          blobs: [],
        },
      ],
    };
    const timeline = emptyTimeline();
    const client = {
      readScope: async () => ({ round, trunks: [nextSummary] }),
    } as unknown as Client;
    useWorkbench.setState({
      client,
      activeSessionId: "s1",
      sessionTimelines: { s1: timeline },
    });
    confirmHistorySnapshot(sourceScopeCache(client), "s1", { items: [], rounds: [round] });
    updateScopeObjects(sourceScopeCache(client), [
      [JSON.stringify(["session-history", "s1", "layers", "r1"]), { trunks: [summary] }],
      [JSON.stringify(["session-history", "s1", "trunks", "r1:0"]), detail],
    ], []);

    await useWorkbench.getState().loadRound("latest");

    expect(historyFor(client, "s1").layers.r1?.trunks[0]).toEqual(nextSummary);
    expect(historyFor(client, "s1").trunk("r1:0")).toEqual(detail);
  });

  it("keeps the open trunk body when a running round settles", async () => {
    const running = {
      roundId: "r1",
      userItemId: "u1",
      startedAtMs: 1,
      endedAtMs: 0,
      outcome: "running" as const,
      trunkCount: 1,
    };
    const settled = { ...running, outcome: "completed" as const, endedAtMs: 9 };
    const summary = {
      index: 0,
      firstItemId: "t0",
      blobCount: 1,
      title: "先看",
      batches: [],
    };
    const detail = { summary, batches: [] };
    const timeline = emptyTimeline();
    const client = {
      readScope: async () => ({ round: settled, trunks: [{ ...summary, durationMs: 8 }] }),
    } as unknown as Client;
    useWorkbench.setState({
      client,
      activeSessionId: "s1",
      sessionTimelines: { s1: timeline },
    });
    confirmHistorySnapshot(sourceScopeCache(client), "s1", { items: [], rounds: [running] });
    updateScopeObjects(sourceScopeCache(client), [
      [JSON.stringify(["session-history", "s1", "layers", "r1"]), { trunks: [summary] }],
      [JSON.stringify(["session-history", "s1", "trunks", "r1:0"]), detail],
    ], []);

    await useWorkbench.getState().loadRound("latest");

    expect(historyFor(client, "s1").rounds.find(round => round.roundId === "r1")?.outcome).toBe("completed");
    expect(historyFor(client, "s1").trunk("r1:0")).toEqual(detail);
  });

  it("publishes the expanded trunk once so the last gallery can hoist", async () => {
    const round = {
      roundId: "r1",
      userItemId: "u1",
      startedAtMs: 1,
      endedAtMs: 2,
      outcome: "completed" as const,
      trunkCount: 1,
    };
    const summary = {
      index: 0,
      firstItemId: "t1",
      blobCount: 1,
      title: "画",
      batches: [{ index: 0, firstItemId: "t1:img:0", blobCount: 1, text: "1 张图片" }],
    };
    const expanded = {
      summary,
      batches: [
        {
          summary: summary.batches[0]!,
          monologue: "",
          blobs: [
            {
              itemId: "t1:img:0",
              kind: "image" as const,
              overview: "山",
              path: ".genethub/sessions/s1/images/aa.png",
            },
          ],
        },
      ],
    };
    const client = {
      readScope: async () => ({ round, trunks: [summary], expandedTrunk: expanded }),
    } as unknown as Client;
    useWorkbench.setState({
      client,
      activeSessionId: "s1",
      sessionTimelines: { s1: emptyTimeline() },
    });

    await useWorkbench.getState().loadRound("r1");

    expect(historyFor(client, "s1").trunk("r1:0")).toEqual(expanded);
    expect(historyFor(client, "s1").layers.r1).not.toHaveProperty("expandedTrunk");
  });

  function counting() {
    let inFlight = 0;
    let peak = 0;
    const waiting: (() => void)[] = [];
    const client = {
      readScope: async (scope: string, query: { roundId?: string }) => {
        inFlight += 1;
        peak = Math.max(peak, inFlight);
        await new Promise<void>((resolve) => waiting.push(resolve));
        inFlight -= 1;
        if (scope !== "round.trunk.list") return undefined;
        return {
          round: {
            roundId: query.roundId,
            userItemId: "u1",
            startedAtMs: 1,
            endedAtMs: 2,
            outcome: "completed",
            trunkCount: 0,
          },
          trunks: [],
        };
      },
    } as unknown as Client;
    return {
      client,
      peak: () => peak,
      // Answers everything, whether it arrived one at a time or all at once,
      // so an unserialized store fails on the count rather than on a timeout.
      settle: async () => {
        for (let step = 0; step < 40; step += 1) {
          while (waiting.length > 0) waiting.shift()?.();
          await Promise.resolve();
          await Promise.resolve();
        }
      },
    };
  }

  it("reads one round at a time however many panels want one at once", async () => {
    const { client, peak, settle } = counting();
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const reads = ["r1", "r2", "r3", "r4", "r5", "r6"].map((round) =>
      useWorkbench.getState().loadRound(round),
    );
    await settle();
    await Promise.all(reads);

    expect(peak()).toBe(1);
  });

  it("owes one more read after a burst, not one per event in it", async () => {
    let onEvent: ((event: TimelineUpdate) => void) | null = null;
    const fire = (event: TimelineUpdate) => onEvent?.(event);
    let asked = 0;
    const held: (() => void)[] = [];
    let holding = true;
    const client = {
      stream: fixtureTimeline(async (
        _sessionId: string,
        handlers: { onEvent: (event: TimelineUpdate) => void },
      ) => {
        onEvent = handlers.onEvent;
        return {
          snapshot: { seq: 0, items: [], summary: SESSION },
          replayed: [],
          reset: false,
        };
      }, async () => {}),

      call: async () => {
        asked += 1;
        if (holding) await new Promise<void>((resolve) => held.push(resolve));
        return undefined;
      },
    } as unknown as Client;

    vi.useFakeTimers();
    try {
      useWorkbench.setState({ client });
      await useWorkbench.getState().selectSession("s1");

      // A fast agent, with the machine still working on the first question.
      for (let seq = 1; seq <= 40; seq += 1) {
        fire({
          seq,
          event: {
            type: "item",
            turnId: "t1",
            item: { type: "toolCall", id: `tool${seq}`, name: "shell", status: "ok" },
          },
        } as unknown as TimelineUpdate);
        await vi.advanceTimersByTimeAsync(300);
      }

      // It answers, and whatever was owed comes due. A store that kept one
      // debt per event pays out a burst here — the very shape that filled the
      // queue on the far side.
      holding = false;
      while (held.length > 0) held.shift()?.();
      await vi.advanceTimersByTimeAsync(2000);
    } finally {
      vi.useRealTimers();
    }

    expect(asked).toBeLessThanOrEqual(3);
  });
});

describe("returning after a disconnection", () => {
  function reconnectable(close: { code: number; reason: string }) {
    let listener: ((state: string) => void) | null = null;
    const client = {
      onStateChange: (fn: (state: string) => void) => {
        listener = fn;
      },
      onNotice: () => {},
      observeView: () => () => {},
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      readScope: async () => [],
      call: async () => undefined,
      lastCloseReason: close,
      failure: undefined,
    } as unknown as Client;
    return { client, go: (state: string) => listener?.(state) };
  }

  it("stops saying it is reconnecting once it has reconnected", async () => {
    const { client, go } = reconnectable({ code: 1000, reason: "channel receive queue exceeded" });
    await useWorkbench.getState().attach(client);

    const observed: Array<{ connection: string; notice: string | null }> = [];
    const stop = useWorkbench.subscribe(state => {
      observed.push({ connection: state.connection, notice: state.notice });
    });
    try {
      go("reconnecting");
      go("ready");
      expect(observed).toContainEqual({ connection: "ready", notice: null });
      expect(observed).toContainEqual({ connection: "reconnecting", notice: expect.stringContaining("正在重连") });
      for (const { connection, notice } of observed) {
        if (connection === "ready") expect(notice).toBeNull();
        if (connection === "reconnecting") expect(notice).toEqual(expect.stringContaining("正在重连"));
      }
    } finally {
      stop();
    }
  });

  it("publishes the revoked connection and cleared selection together", async () => {
    const { client, go } = reconnectable({ code: 1008, reason: "revoked" });
    await useWorkbench.getState().attach(client);
    useWorkbench.setState({ activeSessionId: "s1", activeWorkspaceId: "w1", connection: "ready" });
    Object.assign(client, { failure: { code: "forbidden", message: "设备授权已撤销" } });
    const closedSelections: Array<{ id: string | null; notice: string | null }> = [];
    const stop = useWorkbench.subscribe(state => {
      if (state.connection === "closed") {
        closedSelections.push({ id: state.activeSessionId, notice: state.notice });
      }
    });
    try {
      go("closed");
      expect(closedSelections.length).toBeGreaterThan(0);
      closedSelections.forEach(selection =>
        expect(selection).toEqual({ id: null, notice: "设备授权已撤销" }));
    } finally {
      stop();
      useWorkbench.getState().detach(client);
    }
  });

  it("leaves anything said since the drop alone", async () => {
    const { client, go } = reconnectable({ code: 1001, reason: "relay shutting down" });
    await useWorkbench.getState().attach(client);

    go("reconnecting");
    useWorkbench.setState({ notice: "claude 启动失败：找不到可执行文件" });
    go("ready");

    expect(useWorkbench.getState().notice).toBe("claude 启动失败：找不到可执行文件");
  });

  it("withdraws the connection-loss sentence once the connection is back", async () => {
    const { client, go } = reconnectable({ code: 1006, reason: "" });
    // The requests the drop took down reject the way a lost request does.
    (client as { readScope: unknown }).readScope = async () => {
      throw new ConnectionOutcomeUnknownError({ code: 1006 });
    };
    await useWorkbench.getState().attach(client);

    expect(useWorkbench.getState().notice).toContain("the connection was lost");

    go("ready");
    expect(useWorkbench.getState().notice).toBeNull();
  });

  it("keeps a failure that is not the connection speaking", async () => {
    const { client, go } = reconnectable({ code: 1006, reason: "" });
    (client as { readScope: unknown }).readScope = async () => {
      throw new Error("session.list 失败：磁盘已满");
    };
    await useWorkbench.getState().attach(client);

    expect(useWorkbench.getState().notice).toBe("session.list 失败：磁盘已满");

    go("ready");
    expect(useWorkbench.getState().notice).toBe("session.list 失败：磁盘已满");
  });
});

describe("renaming a workspace", () => {
  it("uses the project source publication after a rename", async () => {
    const workspace = {
      id: "w1",
      name: "project",
      root: "/tmp/project",
      isGitRepo: false,
      folders: [{ name: "project", root: "/tmp/project", rootHandle: "r_project" }],
    };
    const updated = { ...workspace, name: "核心项目" };
    const act = vi.fn(async () => updated);
    const client = { act } as unknown as Client;
    setWorkspaceFixtureState({ client, workspaces: [workspace] });

    await useWorkbench.getState().renameWorkspace("w1", "  核心项目  ");

    expect(act).toHaveBeenCalledWith("workspace.rename", { workspaceId: "w1", name: "核心项目" });
    expect(readWorkspaces(client)).toEqual([workspace]);
    publishWorkspaceFixture(client, [updated]);
    expect(readWorkspaces(client)).toEqual([updated]);
  });
});

describe("removing a workspace registration", () => {
  it("drops removed-project navigation and cached rows while retaining the other project", async () => {
    const first = {
      id: "w1",
      name: "first",
      root: "/tmp/first",
      isGitRepo: false,
      folders: [{ name: "first", root: "/tmp/first", rootHandle: "r_first" }],
    };
    const second = {
      id: "w2",
      name: "second",
      root: "/tmp/second",
      isGitRepo: false,
      folders: [{ name: "second", root: "/tmp/second", rootHandle: "r_second" }],
    };
    const other = { ...SESSION, id: "s2", workspaceId: "w2" };
    const closed = vi.fn();
    const client = {
      watchScope: () => ({ snapshot: () => undefined }),
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], pendingPermissions: [], summary: SESSION },
      }), closed),
      act: async (name: string, args: { operation: string }) => {
        if (name !== "workspace.lifecycle" || args.operation !== "remove") return null;
        publishWorkspaceFixture(client, [second]);
        setWorkbenchFixture({ sessions: [other] });
        return ["w1"];
      },
    } as unknown as Client;
    setWorkspaceFixtureState({
      client,
      workspaces: [first, second],
      activeWorkspaceId: "w2",
      sessions: [SESSION, other],
      activeSessionId: "s2",
      tabs: [
        { id: "chat:s1", kind: "chat", title: "first", sessionId: "s1" },
        { id: "chat:s2", kind: "chat", title: "second", sessionId: "s2" },
      ],
      activeTabId: "chat:s2",
    });

    await useWorkbench.getState().selectSession("s1");
    await useWorkbench.getState().removeWorkspace("w1");

    expect(readWorkspaces(useWorkbench.getState().client)).toEqual([second]);
    // Removing registration clears presentation caches; durable history is
    // independently exercised through the real daemon/browser removal case.
    expect(readSessions(useWorkbench.getState())).toEqual([other]);
    expect(useWorkbench.getState().tabs.filter(tab => tab.sessionId).map(tab => tab.id)).toEqual(["chat:s2"]);
    expect(useWorkbench.getState().activeWorkspaceId).toBe("w2");
    expect(closed).toHaveBeenCalledExactlyOnceWith("s1");
  });
});

describe("landing from a bookmark", () => {
  it("discards a delayed bookmark page once the user opens another tab", async () => {
    const talk = { ...SESSION, id: "s_a1b2c3d4e5f6789012345678abcdef01" };
    let deliver!: (rows: ReturnType<typeof fixtureSessionPage>) => void;
    const delayed = new Promise<ReturnType<typeof fixtureSessionPage>>(resolve => { deliver = resolve; });
    const readBookmark = vi.fn(() => delayed);
    const client = catalogClient([]);
    client.readScope = (async (scope: string, query?: { requests?: Array<{ workspaceId: string | null }> }) => {
      if (scope === "workspace-list") return [docsWorkspace()];
      if (scope !== "session.page") return [];
      return query?.requests?.[0]?.workspaceId ? readBookmark() : fixtureSessionPage([]);
    }) as Client["readScope"];
    const accepted = vi.fn();
    catalogSources.set(client, { pages: { active: () => true, accepted } });
    setLandingIntent({ workspaceId: "w1", sessionId: "s-a1b2c3d4", previewPath: null });

    const attached = useWorkbench.getState().attach(client);
    await vi.waitFor(() => expect(readBookmark).toHaveBeenCalledOnce());
    useWorkbench.getState().openTab("terminal");
    const selected = useWorkbench.getState().activeTabId;
    deliver([{ ...fixtureSessionPage([talk])[0]!, workspaceId: "w1", catalogRevision: 1 }]);
    await attached;

    expect(useWorkbench.getState().activeTabId).toBe(selected);
    expect(useWorkbench.getState().activeSessionId).toBeNull();
    expect(useWorkbench.getState().notice).toBeNull();
    expect(sourceScopeCache(client).objects.has(sessionObject("w1", talk.id))).toBe(false);
    expect(accepted).not.toHaveBeenCalled();
  });

  it("opens the session named in the address instead of the newest one", async () => {
    const older = { ...SESSION, id: "s_old", updatedAtMs: 1 };
    const newer = { ...SESSION, id: "s_new", updatedAtMs: 9 };
    setLandingIntent({ workspaceId: "w1", sessionId: "s_old", previewPath: null });
    const client = {
      identity: { machineId: "dev_7k2" },
      onStateChange: () => () => {},
      onNotice: () => {},
      observeView: () => () => {},
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      readScope: async (scope: string) => {
        if (scope === "workspace-list") return [docsWorkspace()];
        return scope === "session.page" ? fixtureSessionPage([older, newer]) : [];
      },
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], pendingPermission: undefined, summary: older },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;

    await useWorkbench.getState().attach(client);

    expect(useWorkbench.getState().activeSessionId).toBe("s_old");
  });

  it("expands an 8-hex session token and restores tabs without stealing focus", async () => {
    const talk = {
      ...SESSION,
      id: "s_a1b2c3d4e5f6789012345678abcdef01",
      title: "短码会话",
      updatedAtMs: 1,
    };
    setLandingIntent({
      workspaceId: "w1",
      sessionId: "s-a1b2c3d4",
      previewPath: null,
      tabs: ["s-a1b2c3d4", "term"],
    });
    const client = {
      identity: { machineId: "m_17ef85c530554af9bb7de6c19116aff0" },
      onStateChange: () => () => {},
      onNotice: () => {},
      observeView: () => () => {},
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      readScope: async (scope: string) => {
        if (scope === "workspace-list") return [docsWorkspace()];
        return scope === "session.page" ? fixtureSessionPage([talk]) : [];
      },
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], pendingPermission: undefined, summary: talk },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;

    await useWorkbench.getState().attach(client);

    expect(useWorkbench.getState().activeSessionId).toBe(talk.id);
    expect(useWorkbench.getState().activeTabId).toBe(`chat:${talk.id}`);
    expect(useWorkbench.getState().tabs.map((tab) => tab.kind)).toEqual(["chat", "terminal"]);
  });

  it("refuses to guess when two sessions share an 8-hex prefix", async () => {
    const first = {
      ...SESSION,
      id: "s_a1b2c3d4e5f6789012345678abcdef01",
      updatedAtMs: 1,
    };
    const second = {
      ...SESSION,
      id: "s_a1b2c3d4ffffffffffffffffffffffff",
      updatedAtMs: 2,
    };
    setLandingIntent({ workspaceId: "w1", sessionId: "s-a1b2c3d4", previewPath: null });
    const client = {
      identity: { machineId: "m_17ef85c530554af9bb7de6c19116aff0" },
      onStateChange: () => () => {},
      onNotice: () => {},
      observeView: () => () => {},
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      readScope: vi.fn(async (scope: string) => {
        if (scope === "workspace-list") return [docsWorkspace()];
        return scope === "agents" ? [] : [
          { ...fixtureSessionPage([first, second])[0]!, workspaceId: "w1" },
        ];
      }),
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], pendingPermission: undefined, summary: second },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;

    await useWorkbench.getState().attach(client);

    expect(client.readScope).toHaveBeenCalledWith("session.page", {
      requests: [{ workspaceId: "w1", limit: 100, cursor: null }],
      includeArchived: true,
    }, { timeoutMs: 30_000 });
    expect(useWorkbench.getState().notice).toBe("这个会话已经不在了。");
    expect(useWorkbench.getState().activeSessionId).not.toBe(first.id);
  });

  it("keeps a machine homepage as a new conversation in the most recent workspace", async () => {
    const older = { ...SESSION, id: "s_old", updatedAtMs: 1, workspaceId: "w1" };
    const newer = { ...SESSION, id: "s_new", updatedAtMs: 9, workspaceId: "w2" };
    setLandingIntent({ workspaceId: null, sessionId: null, previewPath: null });
    await useWorkbench.getState().attach(catalogClient([older, newer], [docsWorkspace(), docsWorkspace("w2", "app")]));

    expect(useWorkbench.getState().addressScope).toBe("machine");
    expect(useWorkbench.getState().draft?.workspaceId).toBe("w2");
    expect(useWorkbench.getState().activeSessionId).toBeNull();
  });

  it("keeps a workspace homepage as a new conversation instead of the newest session", async () => {
    const older = { ...SESSION, id: "s_old", updatedAtMs: 1 };
    const newer = { ...SESSION, id: "s_new", updatedAtMs: 9 };
    setLandingIntent({ workspaceId: "w1", sessionId: null, previewPath: null });
    await useWorkbench.getState().attach(catalogClient([older, newer]));

    expect(useWorkbench.getState().addressScope).toBe("workspace");
    expect(useWorkbench.getState().draft?.workspaceId).toBe("w1");
    expect(useWorkbench.getState().activeSessionId).toBeNull();
  });

  it("opens the workspace homepage when the sidebar picks a project", async () => {
    const newer = { ...SESSION, id: "s_new", updatedAtMs: 9 };
    setAgentFixtureState({
      client: catalogClient([SESSION, newer]),
      agents: [],
      workspaces: [docsWorkspace()],
      sessions: [SESSION, newer],
      activeWorkspaceId: "w1",
      activeSessionId: "s_new",
      addressScope: "session",
    });

    await useWorkbench.getState().selectWorkspace("w1");

    expect(useWorkbench.getState().addressScope).toBe("workspace");
    expect(useWorkbench.getState().draft?.workspaceId).toBe("w1");
    expect(useWorkbench.getState().activeSessionId).toBeNull();
  });
});

function docsWorkspace(id = "w1", name = "docs") {
  return {
    id,
    name,
    root: `/tmp/${name}`,
    isGitRepo: false,
    folders: [{ name, root: `/tmp/${name}`, rootHandle: `r_${name}` }],
  };
}

function catalogClient(
  sessions: SessionSummary[],
  workspaces: ReturnType<typeof docsWorkspace>[] = [docsWorkspace()],
) {
  return {
    identity: { machineId: "m_17ef85c530554af9bb7de6c19116aff0" },
    onStateChange: () => () => {},
    onNotice: () => {},
    observeView: () => () => {},
    watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
    readScope: async (scope: string) => {
      if (scope === "workspace-list") return workspaces;
      return scope === "session.page" ? fixtureSessionPage(sessions) : [];
    },
    stream: fixtureTimeline(async () => ({
      snapshot: {
        seq: 0,
        items: [],
        pendingPermission: undefined,
        summary: sessions[0] ?? SESSION,
      },
      replayed: [],
      reset: false,
    }), async () => {}),

  } as unknown as Client;
}

describe("batch content reads", () => {
  const TRUNK = {
    summary: {
      index: 0,
      first_item_id: "i0",
      blob_count: 0,
      title: "阶段 0",
      batches: [],
    },
    batches: [],
  } as never;

  const readRequestedTrunk = (client: Client) => readTrunkObjects(client, "s1",
    [{ roundId: "r1", trunkIndex: 0 }], historySource(useWorkbench.getState, client, "s1"));

  it("reports an unsupported batch without issuing individual fetches", async () => {
    const calls: string[] = [];
    const client = {
      readScope: async (scope: string) => {
        calls.push(scope);
        throw new Error("unsupported batch operation");
      },
      stream: async (request: { method: string }) => {
        calls.push(request.method);
        throw new Error("unsupported batch operation");
      },
    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: "s1" });

    await expect(readRequestedTrunk(client)).rejects.toThrow("unsupported batch operation");
    const blobs = await useWorkbench.getState().fetchBlobPayloads("s1", [{ id: "b1", kind: "toolCall" } as never]);
    expect(blobs).toBeNull();
    expect(calls).toEqual(["round.trunk.read", "blob.read"]);
    expect(useWorkbench.getState().notice).toContain("unsupported batch operation");
  });

  it("applies all returned trunks from one batch", async () => {
    const calls: string[] = [];
    const client = {
      readScope: async (scope: string) => {
        calls.push(scope);
        if (scope === "round.trunk.read") {
          return [TRUNK];
        }
        return undefined;
      },
    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: "s1" });

    const trunks = await readRequestedTrunk(client);
    expect(trunks).toHaveLength(1);
    expect(calls).toEqual(["round.trunk.read"]);
  });

  it("keeps a confirmed trunk when a slower fetch returns an older body", async () => {
    let reply!: (value: RoundTrunk[]) => void;
    const client = {
      readScope: () => new Promise<RoundTrunk[]>(resolve => { reply = resolve; }),
    } as unknown as Client;
    useWorkbench.setState({ client, connection: "ready", activeSessionId: "s1" });
    const pending = readRequestedTrunk(client);
    await Promise.resolve();
    const current = { summary: { index: 0, firstItemId: "i0", title: "confirmed", blobCount: 0, batches: [] }, batches: [] };
    updateScopeObjects(sourceScopeCache(client), [[JSON.stringify(["session-history", "s1", "trunks", "r1:0"]), current]], []);
    reply([TRUNK]);

    expect(await pending).toEqual([current]);
    expect(historyFor(client, "s1").trunk("r1:0")).toBe(current);
  });

  it("discards a late body when the session's source is replaced", async () => {
    let reply!: (value: RoundTrunk[]) => void;
    const client = {
      readScope: () => new Promise<RoundTrunk[]>(resolve => { reply = resolve; }),
    } as unknown as Client;
    const next = {} as Client;
    useWorkbench.setState({ client, connection: "ready", activeSessionId: "s1" });
    const pending = readRequestedTrunk(client);
    await Promise.resolve();
    useWorkbench.setState({ client: next });
    reply([TRUNK]);

    expect(await pending).toBeNull();
    expect(historyFor(client, "s1").trunks).toEqual([]);
    expect(historyFor(next, "s1").trunks).toEqual([]);
  });

  it.each([
    ["trunk", "daemon restart"], ["blob", "daemon restart"],
    ["trunk", "cache clear"], ["blob", "cache clear"],
  ] as const)("discards a late %s body after %s", async (kind, invalidate) => {
    let deliver!: (value: unknown) => void;
    const source = {
      identity: { daemonInstanceId: "before-restart" },
      [kind === "trunk" ? "readScope" : "stream"]: () => new Promise(resolve => { deliver = resolve; }),
    };
    const client = source as unknown as Client;
    useWorkbench.setState({ client, connection: "ready", activeSessionId: "s1" });
    const pending = kind === "trunk"
      ? readRequestedTrunk(client)
      : useWorkbench.getState().fetchBlobPayloads("s1", [{ id: "b1", bytes: 1, at: "01:0:1" }]);
    await Promise.resolve();
    if (invalidate === "daemon restart") source.identity = { daemonInstanceId: "after-restart" };
    else clearHistory(client, ["s1"]);
    deliver(kind === "trunk" ? [TRUNK] : [{ id: "b1", value: 1 }]);

    expect(await pending).toBeNull();
    expect(historyFor(client, "s1").trunks).toEqual([]);
    expect(historyFor(client, "s1").blob("b1")).toBeUndefined();
  });

  it("reports a connection failure during the batch", async () => {
    const calls: string[] = [];
    const client = {
      readScope: async (scope: string) => {
        calls.push(scope);
        throw new Error("connection lost");
      },
    } as unknown as Client;
    useWorkbench.setState({ client, activeSessionId: "s1" });

    await expect(readRequestedTrunk(client)).rejects.toThrow("connection lost");
    expect(calls).toEqual(["round.trunk.read"]);
  });
});

/**
 * A reconnect that could not be filled in is the one moment the event stream
 * cannot be trusted: the daemon says so by answering with a snapshot and
 * `reset`, and the events it could not replay are exactly the ones that would
 * have moved the status. Every freeze report we have looks like this from the
 * outside — the turn is over on the daemon, and the client still shows a
 * running session with a composer that will not send.
 */
describe("a reconnect the daemon could not fill in", () => {
  /**
   * What the composer would put on screen, computed the way `App` computes it.
   *
   * Asserting the store field a fix happens to write is how the last attempt at
   * this passed while the reported symptom stayed: the session list was already
   * correct — the sidebar repolls it every two seconds — and the thing that will
   * not let the user send is the timeline. Only this answers "can they type
   * again", so only this is worth asserting.
   */
  function composerPhase(sessionId: string) {
    const state = useWorkbench.getState();
    return resolveComposerPhase({
      pending: timelineOf(state).pending,
      timelineStatus: timelineOf(state).status,
      activeTurn: timelineOf(state).activeTurn,
      sessionStatus: readSessions(state).find((session) => session.id === sessionId)?.status,
    });
  }

  function subscribingClient(summary: SessionSummary, machineId?: string) {
    let resync: ((snapshot: SessionSnapshot) => void) | null =
      null;
    let subscribes = 0;
    const client = {
      identity: machineId ? { machineId } : undefined,
      stream: fixtureTimeline(async (
        _sessionId: string,
        handlers: {
          onEvent: (event: TimelineUpdate) => void;
          onSnapshot?: (snapshot: SessionSnapshot, initial: boolean) => void;
        },
      ) => {
        subscribes += 1;
        resync = snapshot => handlers.onSnapshot?.(snapshot, false);
        return {
          snapshot: { seq: 7, items: [], pendingPermission: undefined, summary },
          replayed: [],
          reset: false,
        };
      }, async () => {}),

    } as unknown as Client;
    return {
      client,
      subscribes: () => subscribes,
      /**
       * A gap the daemon believes it has nothing to fill.
       *
       * `reset: false` with no events is not a corner case: a status change that
       * publishes no event and takes no sequence number — which is what closing
       * a channel does today — leaves the daemon answering "you are current"
       * while its own snapshot says the turn is over.
       */
      resyncSayingNothingWasMissed: (nextSummary: SessionSummary, items: SessionSnapshot["items"] = [], rounds?: SessionSnapshot["rounds"]) =>
        resync?.(
          { seq: 7, items, pendingPermissions: [], summary: nextSummary, observation: confirmationFixture(2), rounds } as TimelineSnapshot,
        ),
    };
  }

  it("takes the status from a snapshot the daemon thinks changes nothing", async () => {
    const running: SessionSummary = { ...SESSION, status: "running" };
    const { client, resyncSayingNothingWasMissed } = subscribingClient(running);
    setWorkbenchFixture({ client, sessions: [running] });

    await useWorkbench.getState().selectSession("s1");
    expect(composerPhase("s1")).toBe("running");

    // The turn ended while the connection was down, so `turnCompleted` is among
    // the events that were dropped.
    resyncSayingNothingWasMissed({ ...SESSION, status: "idle" });

    expect(composerPhase("s1")).toBe("idle");
  });

  it("publishes the recovered narrative before the selected title becomes visible", async () => {
    const { client, resyncSayingNothingWasMissed } = subscribingClient(SESSION);
    setWorkbenchFixture({ client, sessions: [SESSION] });
    await useWorkbench.getState().selectSession(SESSION.id);
    const visible: string[][] = [];
    const stop = subscribeScopeCache(sourceScopeCache(client), () => {
      if (catalogSession(client, SESSION.id)?.title === "Recovered title") {
        visible.push(timelineOf(useWorkbench.getState()).items.map(item => item.id));
      }
    });
    try {
      resyncSayingNothingWasMissed({ ...SESSION, title: "Recovered title" }, [
        { type: "userMessage", id: "recovered-input", text: "Recover this input", attachments: [] },
      ]);
      expect(visible.length).toBeGreaterThan(0);
      expect(visible.every(ids => ids.length === 1 && ids[0] === "recovered-input")).toBe(true);
    } finally {
      stop();
    }
  });

  it("keeps a confirmed terminal round when a late history cut reports it as running", async () => {
    const { client, resyncSayingNothingWasMissed } = subscribingClient(SESSION);
    setWorkbenchFixture({ client, sessions: [SESSION] });
    await useWorkbench.getState().selectSession(SESSION.id);
    const round: RoundLayer["round"] = {
      roundId: "r-settled", startedAtMs: 1, endedAtMs: 9, outcome: "completed", trunkCount: 1,
    };
    confirmRoundPage(client, SESSION.id, { round, trunks: [] });
    resyncSayingNothingWasMissed(SESSION, [], [{ ...round, endedAtMs: 0, outcome: "running", trunkCount: 0 }]);
    expect(historyFor(client, SESSION.id).rounds).toEqual([round]);
  });

  it("evicts confirmed round history with its inactive tab", async () => {
    const next = { ...SESSION, id: "s2" };
    const { client } = subscribingClient(next);
    setWorkbenchFixture({ client, sessions: [SESSION, next],
      activeSessionId: SESSION.id, activeTabId: "chat:s1",
      tabs: [{ id: "chat:s1", sessionId: SESSION.id, kind: "chat", title: "先前会话" }],
    });
    useWorkbench.getState().setTabLimit(1);
    const round: RoundLayer["round"] = {
      roundId: "r-settled", startedAtMs: 1, endedAtMs: 9, outcome: "completed", trunkCount: 1,
    };
    confirmRoundPage(client, SESSION.id, { round, trunks: [] });

    await useWorkbench.getState().selectSession(next.id);
    expect(useWorkbench.getState().tabs.map(tab => tab.sessionId)).toEqual([next.id]);
    expect(historyFor(client, SESSION.id).rounds).toEqual([]);
    expect(historyFor(client, SESSION.id).layers).toEqual({});
  });

  it("retires the saved retry after the original input appears in a reconnect snapshot", async () => {
    const machine = "m_reconnect_receipt";
    const { client, resyncSayingNothingWasMissed } = subscribingClient(SESSION, machine);
    const input = { messageId: "u_recovered", text: "original", attachments: [], sentAtMs: 1, error: null };
    saveInputReceipt(machine, SESSION.id, input);
    setWorkbenchFixture({ client, sessions: [SESSION] });
    try {
      await useWorkbench.getState().selectSession(SESSION.id);
      expect(timelineOf(useWorkbench.getState()).inputOutbox?.map(row => row.messageId)).toEqual([input.messageId]);
      resyncSayingNothingWasMissed(SESSION, [{ type: "userMessage", id: input.messageId, text: input.text, attachments: [] }]);
      expect(timelineOf(useWorkbench.getState()).inputOutbox).toEqual([]);
      expect(savedInputReceipts(machine, SESSION.id)).toEqual([]);
    } finally {
      saveInputReceipt(machine, SESSION.id, input, true);
    }
  });

  it("uses a confirmed Agent binding even when a history repair carries the older binding", async () => {
    const previous = { ...SESSION, agentId: "former", modelId: "former-model", effortId: "low", description: "old optional field" };
    const current = {
      ...SESSION, agentId: "current", modelId: "current-model", modeId: "plan", effortId: "high",
      fast: true, runtimeValues: { speed: "max" },
    };
    const initial = { seq: 2, items: [], pendingPermissions: [], summary: previous };
    let watches: ((summary: SessionSummary, initial: boolean, objects: ReadonlyMap<string, unknown>) => void) | undefined;
    let repair: ((snapshot: SessionSnapshot) => void) | undefined;
    const client = {
      watchScope: (scope: string) => ({
        subscribe(change: typeof watches) {
          if (scope === "session.summary") watches = change;
          return () => {};
        },
      }),
      stream: fixtureTimeline(async (_id, handlers) => {
        handlers.observeViews?.(client);
        repair = snapshot => handlers.onSnapshot?.(snapshot, false);
        return { snapshot: initial };
      }),
    } as unknown as Client;
    setWorkbenchFixture({ client, sessions: [previous] });

    await useWorkbench.getState().selectSession(SESSION.id);
    watches!(current, false, new Map([["catalog.revision", confirmationFixture(2)]]));
    repair!(initial);
    expect(readSessions(useWorkbench.getState())[0]).toBe(current);
    expect(readSessions(useWorkbench.getState())[0]?.agentId).toBe("current");
    expect(timelineOf(useWorkbench.getState())).toMatchObject({
      modelId: "current-model", modeId: "plan", effortId: "high", fast: true, runtimeValues: { speed: "max" },
    });
    expect(useWorkbench.getState().sessionTimelines[SESSION.id]).not.toHaveProperty("runtimeValues");
    expect(useWorkbench.getState().sessionTimelines[SESSION.id]).not.toHaveProperty("modelId");
    publishCatalogFixture(client, { sessions: [{ ...current, modelId: "updated-by-another-window" }] });
    expect(timelineOf(useWorkbench.getState()).modelId).toBe("updated-by-another-window");
  });

  /**
   * Switching machines builds a whole new client (`App` tears the old one down
   * and dials the new target), and the subscription bookkeeping is global to the
   * store. A session opened before the switch is therefore still listed as
   * subscribed — on a client that no longer exists — so selecting it again takes
   * the warm path and never subscribes, and the transcript it shows is whatever
   * was on screen before.
   *
   * This is the shape of fb_PT1yf1Q-UB9p: the pack has six hundred `session.list`
   * calls and not one `subscribe` in the ten minutes around the switch, with the
   * daemon reporting the session idle the whole time.
   */
  it("subscribes again after a machine switch replaces the client", async () => {
    const running: SessionSummary = { ...SESSION, status: "running" };
    const before = subscribingClient(running);
    setWorkbenchFixture({ client: before.client, sessions: [running] });
    await useWorkbench.getState().selectSession("s1");
    expect(before.subscribes()).toBe(1);
    expect(composerPhase("s1")).toBe("running");

    // The user switches machines. Everything the old client knew goes with it.
    const after = subscribingClient({ ...SESSION, status: "idle" });
    setWorkbenchFixture({ client: after.client, sessions: [{ ...SESSION, status: "idle" }] });
    await useWorkbench.getState().selectSession("s1");

    expect(after.subscribes()).toBe(1);
    expect(composerPhase("s1")).toBe("idle");
  });
});
