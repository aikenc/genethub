import { setWorkbenchFixture } from "../fixtures/agent-inventory";
import { fixtureTimeline } from "../fixtures/timeline";
import { fixtureSessionPage } from "../protocol/testing/fake-socket";
import { Client } from "../protocol/client";
import { seedScopeObjects, type ScopeCache } from "../protocol/scope-cache";
import { sessionObject } from "../protocol/scopes";
import type {
  AgentInfo,
  AgentSelectionPreferences,
  SessionSummary,
  TimelineItem,
  WorkspaceInfo,
} from "@genehub/proto";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { App } from "../App";
import { rememberMachine } from "../devices/machines";
import { browserHost, type Endpoint, type Host } from "../host";
import { useWorkbench } from "../session/store";


vi.mock("../workspace/directory", async (original) => {
  const actual = await original<typeof import("../workspace/directory")>();
  const { fixtureCatalogSource } = await import("../protocol/testing/fake-socket");
  return {
    ...actual,
    readCatalogSource: (client: Client) => client instanceof Client ? actual.readCatalogSource(client) : fixtureCatalogSource(client),
  };
});

function directorySubscription(cache: ScopeCache, summary: SessionSummary, workspace: WorkspaceInfo) {
  return {
    confirmed: () => true,
    ready: async () => {},
    refresh: async () => {},
    subscribe(listener: (objects: ScopeCache["objects"], initial: boolean) => void) {
      seedScopeObjects(cache, [
        [sessionObject(summary.workspaceId, summary.id), { summary, active: false, version: "fixture" }],
        [JSON.stringify(["workspace", workspace.id]), { workspace, version: "fixture" }],
      ]);
      cache.version = "1";
      listener(cache.objects, true);
      return () => {};
    },
  };
}

/**
 * The target switcher: which machine the workbench is pointed at.
 *
 * The behaviour worth pinning is not the dropdown. It is that "local" and
 * "remote" are the same kind of thing here — a desktop app can drive a machine
 * across the room, and a machine that is not this one does not stop being
 * driveable because the daemon on this one restarted.
 */

const REMOTE =
  "wss://relay.example.com/fabric/v2?ticket=client%3Aabc&route=abc";

const preferencesFor = (agentId: string): AgentSelectionPreferences => ({
  selectedTags: ["Flash"],
  modelProfiles: [{ agentId, tags: ["Flash"], cost: "medium" }],
  runtimes: {},
});

const paired = (machineId: string, name: string, endpoint = REMOTE) =>
  rememberMachine({
    machineId,
    name,
    fingerprint: "AAAA-BBBB",
    endpoint,
    deviceId: "d_1",
    secret: "s_1",
    pairedAt: new Date().toISOString(),
  });

/**
 * A stand-in for `App`'s `connect`, typed so that what it was called with —
 * the endpoint, and the redial that asks for a fresh ticket — is inspectable.
 */
/** Enough of a client for the store to attach to without throwing in an effect. */
function stubClient() {
  return {
    setDataChannelEnabled() {},
    setRtcEnabled() {},
    connect() {},
    close() {},
    onStateChange: () => () => {},
    onNotice: () => () => {},
    observeView: () => () => {},
    watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
    onEvent: () => () => {},
    onPty: () => () => {},
    call: async () => null,
    stream: fixtureTimeline(async () => ({ snapshot: undefined }), async () => {}),

  } as never;
}

beforeEach(() => {
  localStorage.clear();
  window.location.hash = "";
  useWorkbench.setState({ connection: "ready", tabs: [], activeTabId: null });
});

afterEach(() => {
  vi.unstubAllGlobals();
  window.location.hash = "";
});

describe("what a shell says it can drive", () => {
  it("carries the pairing credential when switching, or a relayed machine will not answer", async () => {
    paired("m_far", "工作机");
    const host = browserHost({ hash: "" });

    expect(await host.openTarget!("m_far")).toMatchObject({
      url: REMOTE,
      via: "relay",
      label: "工作机",
      credential: { deviceId: "d_1", secret: "s_1" },
    });
    // The address bar follows, so a reload stays where the user is looking.
    expect(decodeURIComponent(window.location.hash)).toContain(REMOTE);
    expect(window.location.pathname).toBe("/d/m_far");
  });

  it("can inspect a fork destination without moving the browser there", async () => {
    paired("m_far", "工作机");
    const host = browserHost({ hash: "" });

    await host.openTarget!("m_far", { remember: false });

    expect(window.location.hash).toBe("");
  });

  it("says so rather than connecting nowhere when the machine was forgotten", async () => {
    await expect(
      browserHost({ hash: "" }).openTarget!("m_gone"),
    ).rejects.toThrow(/名册/);
  });
});

describe("switching from the sidebar", () => {
  const localEndpoint: Endpoint = {
    url: "ws://127.0.0.1:1/ws",
    via: "loopback",
    label: "这台电脑",
  };
  const remoteEndpoint: Endpoint = {
    url: REMOTE,
    via: "relay",
    label: "工作机",
  };

  const host = (overrides: Partial<Host> = {}): Host => ({
    kind: "desktop",
    endpoint: async () => localEndpoint,
    notify: () => {},
    openExternal: () => {},
    targets: async () => [
      { id: "local", label: "这台电脑", kind: "local", online: true },
      { id: "m_far", label: "工作机", kind: "remote" },
    ],
    openTarget: async (id) => (id === "local" ? localEndpoint : remoteEndpoint),
    ...overrides,
  });

  // Machine-switcher cases are replaced by real source-filter/navigation
  // parity: specialty.page-experience.team-summary.{390,1280} and
  // specialty.connectivity.shared-machine-connections.

  it("exports a completed turn, validates the remote catalog, and opens the imported fork", async () => {
    const sourceSession: SessionSummary = {
      id: "source-session",
      workspaceId: "source-workspace",
      agentId: "codex",
      title: "Investigate",
      status: "idle",
      createdAtMs: 1,
      updatedAtMs: 2,
      archived: false,
    };
    const forkedSession: SessionSummary = {
      ...sourceSession,
      id: "forked-session",
      workspaceId: "remote-workspace",
      agentId: "claude",
      title: "Investigate · 分支",
      updatedAtMs: 3,
    };
    const sourceWorkspace: WorkspaceInfo = {
      id: "source-workspace",
      name: "Source",
      root: "/work/source",
      isGitRepo: true,
      folders: [],
    };
    const remoteWorkspace: WorkspaceInfo = {
      id: "remote-workspace",
      name: "Remote",
      root: "/work/remote",
      isGitRepo: true,
      folders: [],
    };
    const agent = (id: string, fork: boolean): AgentInfo => ({
      id,
      label: id === "codex" ? "Codex" : "Claude Code",
      builtin: false,
      source: "user",
      probe: { state: "ready" },
      capabilities: {
        interrupt: false,
        setModel: false,
        setMode: false,
        setEffort: false,
        setFast: false,
        permissions: false,
        resume: false,
        fork,
        attachments: false,
      },
      catalog: { models: [], modes: [], commands: [] },
    });
    const items: TimelineItem[] = [
      { type: "userMessage", id: "u1", text: "继续实现", attachments: [] },
      {
        type: "turnSummary",
        id: "summary-1",
        stats: {
          turnId: "turn-1",
          outcome: "completed",
          startedAtMs: 1,
          finishedAtMs: 2,
          durationMs: 1,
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
          toolCalls: 0,
          forkCheckpoint: "native-only",
        },
      },
    ];
    const sourceCalls: Array<{ type: string; payload?: unknown }> = [];
    const remoteCalls: Array<{ type: string; payload?: unknown }> = [];
    const client = (remote: boolean) => {
      const summary = remote ? forkedSession : sourceSession;
      const calls = remote ? remoteCalls : sourceCalls;
      const inventory = [agent(remote ? "claude" : "codex", !remote)];
      return {
        connectionState: "ready",
        identity: { machineId: remote ? "m_far" : "m_here" },
        setDataChannelEnabled() {},
    setRtcEnabled() {},
    connect() {},
        close() {},
        onStateChange: () => () => {},
        onNotice: () => () => {},
        observeView: () => () => {},
        watchScope: (scope: string, { cache }: { cache?: ScopeCache } = {}) => scope === "directory" && cache
          ? directorySubscription(cache, summary, remote ? remoteWorkspace : sourceWorkspace) : ({
          snapshot: () => scope === "agents" ? inventory : undefined,
          subscribe: (listener: (agents: AgentInfo[]) => void) => {
            if (scope === "agents") listener(inventory);
            return () => {};
          },
        }),
        onEvent: () => () => {},
        onPty: () => () => {},
        readScope: async (scope: string) => scope === "session.page" ? fixtureSessionPage([summary])
          : scope === "workspace-list" ? [remote ? remoteWorkspace : sourceWorkspace]
          : scope === "agents" ? [agent(remote ? "claude" : "codex", !remote)]
          : {presets: [], providers: [], lanEnabled: false, agentPreferences: preferencesFor(remote ? "claude" : "codex")},

        act: async (type: string, payload: unknown) => {
          calls.push({ type, payload });
          return type === "session.fork" ? forkedSession : null;
        },
        stream: fixtureTimeline(async () => ({
          snapshot: {
            seq: 0,
            items,
            pendingPermissions: [],
            summary,
          },
          replayed: [],
          reset: true,
        }), async () => {}, async (request: { method: string; body: Uint8Array }) => {
          calls.push({ type: request.method, payload: JSON.parse(new TextDecoder().decode(request.body)) });
          if (request.method !== "session.forkExport") throw new Error("unexpected stream");
          return {
            sourceSessionId: sourceSession.id,
            sourceTurnId: "turn-1",
            sourceAgentId: sourceSession.agentId,
            title: sourceSession.title,
            items,
            coverage: {
              sourceItemCount: 2,
              retainedItemCount: 2,
              omittedItemCount: 0,
              retrieval: "genehub",
            },
            blobAppendix: [],
          };
        }),

      } as never;
    };
    const connect = vi.fn((endpoint: Endpoint) => client(endpoint.url === REMOTE));
    const openTarget = vi.fn(async (id: string) => id === "local" ? localEndpoint : remoteEndpoint);
    render(
      <App
        host={host({
          targets: async () => [
            {
              id: "local",
              deviceHandle: "m_here",
              label: "这台电脑",
              kind: "local",
              online: true,
            },
            {
              id: "m_far",
              deviceHandle: "m_far",
              label: "工作机",
              kind: "remote",
              online: true,
            },
          ],
          openTarget,
        })}
        connect={connect}
      />,
    );

    await userEvent.click(await screen.findByRole("button", { name: "Fork" }));
    await userEvent.click(await screen.findByRole("button", { name: "选择目标机器" }));
    await userEvent.click(await screen.findByRole("radio", { name: "工作机" }));
    expect(await screen.findByRole("option", { name: /Remote/ })).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Fork 会话" })).toBeInTheDocument();
    expect(useWorkbench.getState().activeSessionId).toBe("source-session");
    await userEvent.click(screen.getByRole("button", { name: "重建到所选目标" }));

    await waitFor(() => expect(sourceCalls).toContainEqual({
      type: "session.forkExport",
      payload: { sessionId: "source-session", turnId: "turn-1" },
    }));
    await waitFor(() => expect(remoteCalls).toContainEqual({
      type: "session.fork",
      payload: {
        source: { kind: "transfer", data: expect.objectContaining({ sourceSessionId: "source-session" }) },
        destination: { target: { agentId: "claude", workspaceId: "remote-workspace", runtimeValues: {} } },
      },
    }));
    // The fork lands without yanking the user onto the other machine: the
    // dialog closes, the source session stays on screen, and the jump is a
    // button on the completion banner, not a side effect of confirming.
    await waitFor(() =>
      expect(screen.queryByRole("dialog", { name: "Fork 会话" })).not.toBeInTheDocument(),
    );
    expect(useWorkbench.getState().activeSessionId).toBe("source-session");
    expect(openTarget).toHaveBeenCalledWith("m_far", { remember: false });
    expect(openTarget).not.toHaveBeenCalledWith("m_far");

    const jump = await screen.findByRole("button", { name: "前往查看" });
    await userEvent.click(jump);
    await waitFor(() => expect(useWorkbench.getState().activeSessionId).toBe("forked-session"));
    expect(openTarget).not.toHaveBeenCalledWith("m_far");
  });

  it("sends an exact target so a non-native Agent can Fork back through a fresh route", async () => {
    const sourceSession: SessionSummary = {
      id: "cursor-session",
      workspaceId: "source-workspace",
      agentId: "cursor",
      title: "Investigate",
      status: "idle",
      createdAtMs: 1,
      updatedAtMs: 2,
      archived: false,
    };
    const forkedSession: SessionSummary = {
      ...sourceSession,
      id: "cursor-fork",
      title: "Investigate · 分支",
      updatedAtMs: 3,
    };
    const workspace: WorkspaceInfo = {
      id: "source-workspace",
      name: "Source",
      root: "/work/source",
      isGitRepo: true,
      folders: [],
    };
    const cursor: AgentInfo = {
      id: "cursor",
      label: "Cursor",
      builtin: false,
      probe: { state: "ready" },
      capabilities: {
        interrupt: false,
        setModel: false,
        setMode: false,
        setEffort: false,
        setFast: false,
        permissions: false,
        resume: false,
        fork: false,
        attachments: false,
      },
      catalog: { models: [], modes: [], commands: [] },
    };
    const items: TimelineItem[] = [
      { type: "userMessage", id: "u1", text: "继续实现", attachments: [] },
      {
        type: "turnSummary",
        id: "summary-1",
        stats: {
          turnId: "turn-1",
          outcome: "completed",
          startedAtMs: 1,
          finishedAtMs: 2,
          durationMs: 1,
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
          toolCalls: 0,
        },
      },
    ];
    const calls: Array<{ type: string; payload?: unknown }> = [];
    const inventory = [cursor];
    const client = {
      connectionState: "ready",
      identity: { machineId: "m_here" },
      setDataChannelEnabled() {},
    setRtcEnabled() {},
    connect() {},
      close() {},
      onStateChange: () => () => {},
      onNotice: () => () => {},
      observeView: () => () => {},
      watchScope: (scope: string, { cache }: { cache?: ScopeCache } = {}) => scope === "directory" && cache
        ? directorySubscription(cache, sourceSession, workspace) : ({
        snapshot: () => scope === "agents" ? inventory : undefined,
        subscribe: (listener: (agents: AgentInfo[]) => void) => {
          if (scope === "agents") listener(inventory);
          return () => {};
        },
      }),
      onEvent: () => () => {},
      onPty: () => () => {},
      readScope: async (scope: string) => scope === "session.page" ? fixtureSessionPage([sourceSession])
        : scope === "workspace-list" ? [workspace]
        : scope === "agents" ? [cursor]
        : {presets: [], providers: [], lanEnabled: false, agentPreferences: preferencesFor("cursor")},
      act: async (type: string, payload: unknown) => {
        calls.push({ type, payload });
        return type === "session.fork" ? forkedSession : null;
      },
      stream: fixtureTimeline(async (sessionId: string) => ({
        snapshot: {
          seq: 0,
          items,
          pendingPermissions: [],
          summary: sessionId === forkedSession.id ? forkedSession : sourceSession,
        },
        replayed: [],
        reset: true,
      }), async () => {}),

    } as never;
    const connect = vi.fn(() => client);
    setWorkbenchFixture({
      activeSessionId: null,
      sessions: [],
      draft: null,
      client: null,
    });
    render(
      <App
        host={host({
          targets: async () => [
            {
              id: "local",
              deviceHandle: "m_here",
              label: "这台电脑",
              kind: "local",
              online: true,
            },
          ],
        })}
        connect={connect}
      />,
    );

    await userEvent.click(await screen.findByRole("button", { name: "Fork" }));
    expect(screen.getByText("重建会话")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "重建到所选目标" }));

    await waitFor(() => expect(calls).toContainEqual({
      type: "session.fork",
      payload: {
        source: { kind: "local", data: { sessionId: "cursor-session", turnId: "turn-1" } },
        destination: { target: { agentId: "cursor", workspaceId: "source-workspace", runtimeValues: {} } },
      },
    }));
    await waitFor(() => expect(useWorkbench.getState().activeSessionId).toBe("cursor-fork"));
  });

  it("stays out of the way where the shell has only one machine to offer", async () => {
    render(
      <App
        host={{
          kind: "browser",
          endpoint: async () => localEndpoint,
          notify: () => {},
          openExternal: () => {},
        }}
        connect={() => stubClient()}
      />,
    );

    await waitFor(() => expect(screen.getByRole("button", { name: "会话" })).toBeInTheDocument());
    expect(
      screen.queryByRole("button", { name: /切换机器/ }),
    ).not.toBeInTheDocument();
  });
});
