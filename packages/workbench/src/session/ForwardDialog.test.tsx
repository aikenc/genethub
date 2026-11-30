import { setWorkbenchFixture } from "../fixtures/agent-inventory";
import { fixtureTimeline } from "../fixtures/timeline";
import { setAgentFixtureState } from "../fixtures/agent-inventory";
import type {
  AgentInfo,
  AgentSelectionPreferences,
  RoundLayer,
  RoundSummary,
  RoundTrunk,
  SessionSummary,
  WorkspaceInfo,
} from "@genehub/proto";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { Client } from "../protocol/client";
import { clearHistory, historyFor } from "../protocol/scopes";
import { ForwardDialog } from "./ForwardDialog";
import type { CapsuleMessage, ForwardSource } from "./forwardCapsule";
import type { MachineOption } from "./MachineCatalogPicker";
import { useWorkbench } from "./store";
import type { ForwardController } from "./TimelineView";

function agent(id: string, label: string): AgentInfo {
  return {
    id,
    label,
    builtin: false,
    // Every third-party Agent is a script Agent, which owns its defaults.
    source: "user",
    probe: { state: "ready" },
    capabilities: {
      interrupt: false,
      setModel: false,
      setEffort: false,
      setFast: false,
      setMode: false,
      permissions: false,
      resume: false,
      fork: false,
      attachments: false,
    },
    catalog: { models: [], modes: [], commands: [] },
  };
}

function workspace(id: string, name: string): WorkspaceInfo {
  return { id, name, root: `/work/${id}`, isGitRepo: true, folders: [] };
}

function preferences(
  agentId: string,
  selectedTags: string[] = ["Flash"],
): AgentSelectionPreferences {
  return {
    selectedTags,
    modelProfiles: [{ agentId, tags: selectedTags, cost: "medium" }],
    runtimes: {},
  };
}

function session(
  id: string,
  title: string,
  agentId = "codex",
  workspaceId = "w1",
): SessionSummary {
  return {
    id,
    workspaceId,
    agentId,
    title,
    status: "idle",
    createdAtMs: 0,
    updatedAtMs: 1,
    archived: false,
  };
}

const sourceMachine: MachineOption = {
  id: "m_here",
  routeId: "local",
  label: "开发机",
  kind: "local",
  online: true,
};

const remoteMachine: MachineOption = {
  id: "m_far",
  routeId: "m_far",
  label: "工作机",
  kind: "remote",
  online: true,
};

const SOURCE: ForwardSource = {
  sessionId: "s1",
  agentLabel: "Codex",
  sessionTitle: "源会话",
  spanMs: null,
};

const MESSAGES: CapsuleMessage[] = [
  { id: "u1", role: "user", text: "你好", attachments: [], roundId: null, atMs: null },
];

function stubClient() {
  return {
    watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
    readScope: async (scope: string) => {
      if (scope === "round.trunk.list") {
        return { trunks: [], nextCursor: null };
      }
      return undefined;
    },
    stream: fixtureTimeline(async () => ({
      snapshot: { seq: 0, items: [], pendingPermission: undefined, summary: session("s2", "既有会话") },
      replayed: [],
      reset: false,
    }), async () => {}),

  } as unknown as Client;
}

beforeEach(() => {
  localStorage.clear();
  setAgentFixtureState({
    client: stubClient(),
    agents: [agent("codex", "Codex")],
    workspaces: [workspace("w1", "GeneHub")],
    sessions: [session("s1", "源会话"), session("s2", "既有会话")],
    activeSessionId: "s1",
    activeWorkspaceId: "w1",
    preferenceEdit: preferences("codex"),
    draft: null,
    tabs: [],
    activeTabId: null,
    notice: null,
    forwardDraft: null,
    completionNotice: null,
    sessionTimelines: {},
  });
});

async function waitForBuilt() {
  await waitFor(() =>
    expect(screen.getByRole("button", { name: /放入输入框|直接发送|创建并发送/ })).toBeEnabled(),
  );
}

describe("ForwardDialog", () => {
  it("closes only the budget details on the first Escape", async () => {
    const onClose = vi.fn();
    render(<ForwardDialog source={SOURCE} messages={MESSAGES} rounds={[]} onClose={onClose} />);
    await userEvent.click(screen.getByRole("button", { name: /预算和细节/ }));
    expect(screen.getByRole("dialog", { name: "预算和细节" })).toBeInTheDocument();

    await userEvent.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "预算和细节" })).toBeNull();
    expect(screen.getByRole("dialog", { name: "转发 1 条消息" })).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();

    await userEvent.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("parks the capsule on the draft composer for a same-machine new session", async () => {
    const onConfirmed = vi.fn();
    const onNewSession = vi.fn();
    render(
      <ForwardDialog
        source={SOURCE}
        messages={MESSAGES}
        rounds={[]}
        onClose={vi.fn()}
        onConfirmed={onConfirmed}
        onNewSession={onNewSession}
      />,
    );

    await waitForBuilt();
    await userEvent.click(screen.getByRole("button", { name: "放入输入框" }));

    const draft = useWorkbench.getState().forwardDraft;
    expect(draft?.sessionId).toBeNull();
    expect(draft?.capsule).toContain("你好");
    expect(useWorkbench.getState().draft?.workspaceId).toBe("w1");
    expect(onNewSession).toHaveBeenCalledOnce();
    expect(onConfirmed).toHaveBeenCalled();
  });

  it("parks the capsule on an existing same-machine session and opens it", async () => {
    render(
      <ForwardDialog
        source={SOURCE}
        messages={MESSAGES}
        rounds={[]}
        onClose={vi.fn()}
        onConfirmed={vi.fn()}
      />,
    );

    await waitForBuilt();
    await userEvent.click(screen.getByRole("radio", { name: "既有会话" }));
    const row = await screen.findByRole("option", { name: /既有会话/ });
    // The row carries its workspace so same-named sessions stay tellable apart.
    expect(row).toHaveTextContent("GeneHub");
    await userEvent.click(row);
    await userEvent.click(screen.getByRole("button", { name: "放入输入框" }));

    await waitFor(() =>
      expect(useWorkbench.getState().forwardDraft?.sessionId).toBe("s2"),
    );
    expect(useWorkbench.getState().activeSessionId).toBe("s2");
  });

  it("delivers cross-machine forwards immediately and offers the jump instead of teleporting", async () => {
    const deliver = vi.fn(async () => ({ sessionId: "remote-s" }));
    const jumpTo = vi.fn();
    const controller: ForwardController = {
      sourceMachine,
      listMachines: async () => [sourceMachine, remoteMachine],
      loadCatalog: async () => ({
        agents: [agent("claude", "Claude Code")],
        workspaces: [workspace("rw", "远程项目")],
        agentPreferences: preferences("claude"),
      }),
      loadSessions: async () => [session("remote-s", "远端会话", "claude", "rw")],
      deliver,
      jumpTo,
    };
    const onConfirmed = vi.fn();
    render(
      <ForwardDialog
        source={SOURCE}
        messages={MESSAGES}
        rounds={[]}
        controller={controller}
        onClose={vi.fn()}
        onConfirmed={onConfirmed}
      />,
    );

    await waitForBuilt();
    await userEvent.click(screen.getByRole("radio", { name: "既有会话" }));
    await userEvent.click(await screen.findByRole("button", { name: "选择目标机器" }));
    await userEvent.click(await screen.findByRole("radio", { name: "工作机" }));
    const remoteRow = await screen.findByRole("option", { name: /远端会话/ });
    // Remote rows resolve the workspace from the remote machine's own catalog.
    expect(remoteRow).toHaveTextContent("远程项目");
    await userEvent.click(remoteRow);
    await userEvent.click(screen.getByRole("button", { name: "直接发送" }));

    await waitFor(() =>
      expect(deliver).toHaveBeenCalledWith(
        remoteMachine,
        { kind: "session", sessionId: "remote-s" },
        expect.stringContaining("你好"),
      ),
    );
    // Nothing is parked locally and nobody navigates; the banner offers the jump.
    expect(useWorkbench.getState().forwardDraft).toBeNull();
    expect(useWorkbench.getState().activeSessionId).toBe("s1");
    const notice = useWorkbench.getState().completionNotice;
    expect(notice?.text).toContain("工作机");
    notice?.onAction?.();
    expect(jumpTo).toHaveBeenCalledWith(remoteMachine, "remote-s");
    expect(onConfirmed).toHaveBeenCalled();
  });

  it.each(["machine switch", "route refresh"])("rejects late catalog and session options after a %s", async change => {
    const switching = change === "machine switch";
    const nextMachine = { ...remoteMachine, id: switching ? "m_next" : remoteMachine.id, routeId: "m_next", label: "第二台机器" };
    const catalog = (name: string) => ({
      agents: [agent("claude", "Claude Code")],
      workspaces: [workspace("project", name)],
      agentPreferences: preferences("claude"),
    });
    let finishCatalog!: (value: ReturnType<typeof catalog>) => void;
    let finishSessions!: (value: SessionSummary[]) => void;
    const oldCatalog = new Promise<ReturnType<typeof catalog>>(resolve => { finishCatalog = resolve; });
    const oldSessions = new Promise<SessionSummary[]>(resolve => { finishSessions = resolve; });
    const retiredReads = new Set<AbortSignal>();
    const deliver = vi.fn(async () => ({ sessionId: "next-session" }));
    const controller: ForwardController = {
      sourceMachine,
      listMachines: async () => switching ? [sourceMachine, remoteMachine, nextMachine] : [sourceMachine, remoteMachine],
      loadCatalog: async (machine, signal) => {
        if (machine.routeId !== remoteMachine.routeId) return catalog("第二台项目");
        retiredReads.add(signal!);
        return oldCatalog;
      },
      loadSessions: async (machine, signal) => {
        if (machine.routeId !== remoteMachine.routeId) return [session("next-session", "正确会话", "claude", "project")];
        retiredReads.add(signal!);
        return oldSessions;
      },
      deliver,
      jumpTo: vi.fn(),
    };
    const props = { source: SOURCE, messages: MESSAGES, rounds: [], onClose: vi.fn() };
    const { rerender } = render(<ForwardDialog {...props} controller={controller} />);
    await waitForBuilt();
    await userEvent.click(screen.getByRole("radio", { name: "既有会话" }));
    await userEvent.click(await screen.findByRole("button", { name: "选择目标机器" }));
    await userEvent.click(screen.getByRole("radio", { name: "工作机" }));
    expect(screen.getByRole("button", { name: "直接发送" })).toBeDisabled();
    if (switching) {
      await userEvent.click(screen.getByRole("button", { name: "选择目标机器" }));
      await userEvent.click(screen.getByRole("radio", { name: "第二台机器" }));
    } else {
      rerender(<ForwardDialog {...props} controller={{ ...controller, listMachines: async () => [sourceMachine, nextMachine] }} />);
    }
    await screen.findByRole("option", { name: /正确会话/ });
    expect([...retiredReads]).toEqual([expect.objectContaining({ aborted: true })]);

    await act(async () => {
      finishCatalog(catalog("旧项目"));
      finishSessions([session("old-session", "旧会话", "claude", "project")]);
    });
    const option = screen.getByRole("option", { name: /正确会话/ });
    expect(option).toHaveTextContent("第二台项目");
    expect(screen.queryByRole("option", { name: /旧会话/ })).not.toBeInTheDocument();
    await userEvent.click(option);
    await userEvent.click(screen.getByRole("button", { name: "直接发送" }));
    expect(deliver).toHaveBeenCalledWith(nextMachine, { kind: "session", sessionId: "next-session" }, expect.any(String));
  });

  it("clears the remote selection if the target disappears and the local machine has the same session id", async () => {
    const deliver = vi.fn();
    const controller: ForwardController = {
      sourceMachine,
      listMachines: async () => [sourceMachine, remoteMachine],
      loadCatalog: async () => ({ agents: [], workspaces: [workspace("rw", "远程项目")], agentPreferences: null }),
      loadSessions: async () => [session("s2", "远端同 ID", "claude", "rw")],
      deliver,
      jumpTo: vi.fn(),
    };
    const props = { source: SOURCE, messages: MESSAGES, rounds: [], onClose: vi.fn() };
    const { rerender } = render(<ForwardDialog {...props} controller={controller} />);
    await waitForBuilt();
    await userEvent.click(screen.getByRole("radio", { name: "既有会话" }));
    await userEvent.click(await screen.findByRole("button", { name: "选择目标机器" }));
    await userEvent.click(screen.getByRole("radio", { name: "工作机" }));
    await userEvent.click(await screen.findByRole("option", { name: /远端同 ID/ }));
    expect(screen.getByRole("button", { name: "直接发送" })).toBeEnabled();

    rerender(<ForwardDialog {...props} controller={{ ...controller, listMachines: async () => [sourceMachine] }} />);
    const local = await screen.findByRole("option", { name: /既有会话/ });
    expect(local).toHaveAttribute("aria-selected", "false");
    expect(screen.getByRole("button", { name: "放入输入框" })).toBeDisabled();
    expect(deliver).not.toHaveBeenCalled();
  });

  it("does not restart the build when re-rendered with equal input under fresh identities", async () => {
    // fb_PjEbBuX4fPjf: store polls re-render the parent every second; if the
    // dialog took prop identity as a build signal, each poll restarted the
    // assembly from scratch and a large session never finished filling.
    const round: RoundSummary = {
      roundId: "r1",
      startedAtMs: 0,
      endedAtMs: 1,
      outcome: "completed",
      trunkCount: 1,
    };
    const messages: CapsuleMessage[] = [
      { id: "u1", role: "user", text: "你好", attachments: [], roundId: "r1", atMs: 0 },
    ];
    let trunkLists = 0;
    const countingClient = {
      watchScope: () => ({ snapshot: () => undefined, subscribe: () => () => {} }),
      readScope: async (scope: string) => {
        if (scope === "round.trunk.list") {
          trunkLists += 1;
          return { round, trunks: [] } satisfies RoundLayer;
        }
        return undefined;
      },
      stream: fixtureTimeline(async () => ({
        snapshot: { seq: 0, items: [], pendingPermission: undefined, summary: session("s2", "既有会话") },
        replayed: [],
        reset: false,
      }), async () => {}),

    } as unknown as Client;
    setAgentFixtureState({ client: countingClient, agents: [agent("codex", "Codex")], workspaces: [workspace("w1", "GeneHub")] });

    const props = {
      source: SOURCE,
      messages,
      rounds: [round],
      onClose: vi.fn(),
      onConfirmed: vi.fn(),
    };
    const { rerender } = render(<ForwardDialog {...props} />);
    await waitForBuilt();
    const afterFirstBuild = trunkLists;
    expect(afterFirstBuild).toBeGreaterThan(0);

    // Same content, brand-new object identities — plus a store poll tick.
    rerender(
      <ForwardDialog
        {...props}
        source={{ ...SOURCE }}
        messages={messages.map((message) => ({ ...message }))}
        rounds={[{ ...round }]}
      />,
    );
    act(() => {
      setWorkbenchFixture({ sessions: [session("s1", "源会话"), session("s2", "既有会话")] });
    });
    await new Promise((resolve) => setTimeout(resolve, 50));

    expect(trunkLists).toBe(afterFirstBuild);
    // Build the changed capsule from already confirmed history.
    rerender(
      <ForwardDialog
        {...props}
        messages={[...messages, { id: "u2", role: "user", text: "补充", attachments: [], roundId: "r1", atMs: 1 }]}
        rounds={[{ ...round }]}
      />,
    );
    await waitForBuilt();
    await userEvent.click(screen.getByRole("button", { name: "放入输入框" }));
    expect(useWorkbench.getState().forwardDraft?.capsule).toContain("补充");
    expect(trunkLists).toBe(afterFirstBuild);
  });

  it.each([
    ["discards details requested by a retired Forward selection", true],
    ["shows a current Forward detail failure in the dialog", false],
  ])("%s", async (_name, retiredSelection) => {
    const round: RoundSummary = {
      roundId: "r1", startedAtMs: 0, endedAtMs: 1, outcome: "completed", trunkCount: 1,
    };
    const summary = { index: 0, firstItemId: "u1", blobCount: 0, title: "确认轮次", batches: [] };
    let finish!: (value: RoundTrunk[]) => void;
    let fail!: (error: Error) => void;
    const detail = new Promise<RoundTrunk[]>((resolve, reject) => { finish = resolve; fail = reject; });
    const details = vi.fn(() => detail);
    const client = stubClient();
    client.readScope = vi.fn(async (scope: string) => {
      if (scope === "round.trunk.list") return { round, trunks: [summary] };
      if (scope === "round.trunk.read") return details();
    }) as unknown as Client["readScope"];
    setAgentFixtureState({ client, connection: "ready",
      agents: [agent("codex", "Codex")], workspaces: [workspace("w1", "GeneHub")] });
    const messages = MESSAGES.map(message => ({ ...message, roundId: "r1" }));
    const props = { source: SOURCE, messages, rounds: [round], onClose: vi.fn() };
    const { unmount } = render(<ForwardDialog {...props} />);
    await waitFor(() => expect(details).toHaveBeenCalledOnce());
    if (retiredSelection) {
      unmount();
      await act(async () => {
        finish([{ summary: { ...summary, title: "已退详情" }, batches: [] }]);
        await detail;
      });
    } else {
      await act(async () => { fail(new Error("轮次正文读取失败")); });
      expect(await screen.findByText("轮次正文读取失败")).toBeVisible();
    }
    expect(historyFor(client, SOURCE.sessionId).trunk("r1:0")).toBeUndefined();
  });

  it("never confirms a requested trunk page after the source daemon is replaced", async () => {
    const round: RoundSummary = {
      roundId: "from-old-daemon", startedAtMs: 0, endedAtMs: 1, outcome: "completed", trunkCount: 0,
    };
    let finish!: (layer: RoundLayer) => void;
    const page = new Promise<RoundLayer>(resolve => { finish = resolve; });
    const readScope = vi.fn(async () => page);
    const connection = { ...stubClient(), readScope, identity: { daemonInstanceId: "old" } };
    const client = connection as unknown as Client;
    setAgentFixtureState({
      client, connection: "ready",
      agents: [agent("codex", "Codex")], workspaces: [workspace("w1", "GeneHub")],
    });
    render(<ForwardDialog source={SOURCE} messages={MESSAGES} rounds={[round]} onClose={vi.fn()} />);
    await waitFor(() => expect(readScope).toHaveBeenCalledWith(
      "round.trunk.list", expect.objectContaining({ roundId: round.roundId }),
    ));

    await act(async () => {
      connection.identity.daemonInstanceId = "replacement";
      finish({ round, trunks: [] });
      await page;
    });
    expect(historyFor(client, SOURCE.sessionId).layers[round.roundId]).toBeUndefined();
    expect(screen.getByRole("button", { name: "放入输入框" })).toBeDisabled();
  });

  it.each(["daemon replacement", "history eviction"])("refuses to deliver a prepared capsule after %s", async invalidation => {
    const connection = { ...stubClient(), identity: { daemonInstanceId: "old" } };
    setAgentFixtureState({
      client: connection as unknown as Client, connection: "ready",
      agents: [agent("codex", "Codex")], workspaces: [workspace("w1", "GeneHub")],
    });
    const onConfirmed = vi.fn();
    render(<ForwardDialog source={SOURCE} messages={MESSAGES} rounds={[]} onClose={vi.fn()} onConfirmed={onConfirmed} />);
    await waitForBuilt();
    if (invalidation === "daemon replacement") connection.identity.daemonInstanceId = "replacement";
    else act(() => clearHistory(connection as unknown as Client, [SOURCE.sessionId]));
    await userEvent.click(screen.getByRole("button", { name: "放入输入框" }));
    expect(onConfirmed).not.toHaveBeenCalled();
    expect(useWorkbench.getState().forwardDraft).toBeNull();
  });

  it("creates a session on the target machine for a cross-machine new forward", async () => {
    const deliver = vi.fn(async () => ({ sessionId: "created-s" }));
    const controller: ForwardController = {
      sourceMachine,
      listMachines: async () => [sourceMachine, remoteMachine],
      loadCatalog: async () => ({
        agents: [agent("claude", "Claude Code")],
        workspaces: [workspace("rw", "远程项目")],
        agentPreferences: preferences("claude", ["Flash"]),
      }),
      loadSessions: async () => [],
      deliver,
      jumpTo: vi.fn(),
    };
    render(
      <ForwardDialog
        source={SOURCE}
        messages={MESSAGES}
        rounds={[]}
        controller={controller}
        onClose={vi.fn()}
        onConfirmed={vi.fn()}
      />,
    );

    await waitForBuilt();
    await userEvent.click(await screen.findByRole("button", { name: "选择目标机器" }));
    await userEvent.click(await screen.findByRole("radio", { name: "工作机" }));
    await userEvent.click(await screen.findByRole("option", { name: /远程项目/ }));
    await userEvent.click(screen.getByRole("button", { name: "创建并发送" }));

    await waitFor(() =>
      expect(deliver).toHaveBeenCalledWith(
        remoteMachine,
        {
          kind: "new",
          workspaceId: "rw",
          target: { agentId: "claude", runtimeValues: {} },
        },
        expect.stringContaining("你好"),
      ),
    );
    expect(useWorkbench.getState().completionNotice?.text).toContain("工作机");
    expect(useWorkbench.getState().forwardDraft).toBeNull();
  });
});
