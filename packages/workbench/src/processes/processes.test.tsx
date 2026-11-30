import { setWorkbenchFixture } from "../fixtures/agent-inventory";
import type { BackgroundProcess, SessionSummary } from "@genehub/proto";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it } from "vitest";

import type { Client } from "../protocol/client";
import { useWorkbench } from "../session/store";
import { BackgroundBadge } from "./BackgroundBadge";
import { ProcessesPanel } from "./ProcessesPanel";

function stubDaemon(inventory: () => BackgroundProcess[]) {
  const calls: Array<{ type: string; payload?: unknown }> = [];
  const listeners = new Set<() => void>();
  let rows = inventory();
  const client = {
    async act(type: string, payload: unknown) {
      calls.push({ type, payload });
    },
    watchScope(scope: string) {
      if (scope !== "processes") throw new Error(`unexpected scope ${scope}`);
      return {
        snapshot: () => rows,
        subscribe: (listener: () => void) => {
          listeners.add(listener);
          return () => listeners.delete(listener);
        },
        refresh: async () => {
          calls.push({ type: "processes" });
          rows = inventory();
          for (const listener of listeners) listener();
        },
      };
    },
  } as unknown as Client;
  return { client, calls };
}

const server: BackgroundProcess = {
  sessionId: "s_one",
  pid: 4242,
  parentPid: 4200,
  command: "node server.js --port 3000",
  runningForSeconds: 3720,
};

beforeEach(() => {
  setWorkbenchFixture({
    client: null,
    connection: "ready",
    activeWorkspaceId: null,
    sessions: [],
    activeSessionId: null,
    tabs: [],
    activeTabId: null,
  });
});

describe("the background process panel", () => {
  it("says which conversation left a process running, not just that one is", async () => {
    // A command line on its own is not enough to judge by. "Is this still
    // needed" is a question about what somebody was doing.
    const { client } = stubDaemon(() => [server]);
    setWorkbenchFixture({
      client,
      sessions: [
        {
          id: "s_one",
          workspaceId: "w1",
          title: "把首页跑起来",
          agentId: "codex",
          status: "idle",
          createdAtMs: 0,
          updatedAtMs: 0,
        },
      ] as never,
    });

    render(<ProcessesPanel />);
    await screen.findByText("node server.js --port 3000");
    expect(screen.getByText(/把首页跑起来/)).toBeInTheDocument();
  });

  it("keeps the process badge and title within the current project for shared session IDs", async () => {
    const first: SessionSummary = {
      id: server.sessionId, workspaceId: "w1", agentId: "codex", title: "项目甲的会话",
      status: "idle", createdAtMs: 0, updatedAtMs: 0, archived: false,
    };
    const second = { ...first, workspaceId: "w2", title: "项目乙的会话" };
    const { client } = stubDaemon(() => [
      { ...server, workspaceId: "w1", command: "other project", pid: 4243 },
      { ...server, workspaceId: "w2" },
    ]);
    setWorkbenchFixture({ client, sessions: [first, second], activeSessionId: server.sessionId, activeWorkspaceId: "w2" });
    render(<BackgroundBadge />);
    await userEvent.click(screen.getByRole("button", { name: "当前会话有 1 个后台进程" }));
    expect(screen.getByText("项目乙的会话 · 只显示这个会话留下的进程")).toBeInTheDocument();
    expect(screen.queryByText("other project")).not.toBeInTheDocument();
    await userEvent.click(screen.getByText(server.command));
    expect(screen.getByText(/来源：项目乙的会话/)).toBeInTheDocument();
  });

  it("shows the whole of what is known once a process is picked, and ends that one", async () => {
    const { client, calls } = stubDaemon(() => [server]);
    useWorkbench.setState({ client });

    render(<ProcessesPanel />);
    await userEvent.click(await screen.findByText("node server.js --port 3000"));
    expect(screen.getByText(/来源：.*PID 4242 · 父进程 4200/)).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "结束进程树" }));
    await waitFor(() => {
      const kill = calls.find((call) => call.type === "process.stop");
      expect(kill).toBeDefined();
      // The session travels with the pid: the daemon refuses a pid that is not
      // that session's, and it can only check that if it is told both.
      expect(kill?.payload).toEqual({ sessionId: "s_one", pid: 4242 });
      expect(calls.map(call => call.type)).toEqual(["process.stop"]);
    });
  });

  it("offers to end everything one conversation left, which is the usual wish", async () => {
    const { client, calls } = stubDaemon(() => [server]);
    useWorkbench.setState({ client });

    render(<ProcessesPanel />);
    await userEvent.click(await screen.findByText("node server.js --port 3000"));
    await userEvent.click(screen.getByRole("button", { name: "结束该会话的全部" }));
    await waitFor(() => {
      expect(calls.find((call) => call.type === "process.stop")).toBeDefined();
    });
  });

  it("refreshes the shared inventory when the user clicks refresh", async () => {
    let rows: BackgroundProcess[] = [];
    const { client, calls } = stubDaemon(() => rows);
    useWorkbench.setState({ client });

    render(<ProcessesPanel />);
    expect(await screen.findByText("暂无可显示的运行；程序启动后可刷新。")).toBeInTheDocument();
    expect(calls).toEqual([]);
    rows = [server];
    await userEvent.click(screen.getByRole("button", { name: "刷新" }));
    expect(await screen.findByText(server.command)).toBeInTheDocument();
    expect(calls.map(call => call.type)).toEqual(["processes"]);
  });
});

describe("the badge on the chat panel", () => {
  it("is absent when there is nothing to report", () => {
    render(<BackgroundBadge />);
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("only counts the current conversation and opens its process dialog", async () => {
    setWorkbenchFixture({
      activeSessionId: "s_one",
      sessions: [{ id: "s_one", title: "把首页跑起来" }] as never,
      client: stubDaemon(() => [server, { ...server, sessionId: "s_other", pid: 4243 }]).client,
    });

    render(<BackgroundBadge />);
    const badge = screen.getByRole("button", { name: "当前会话有 1 个后台进程" });
    expect(badge).toHaveTextContent("1");

    await userEvent.click(badge);
    expect(screen.getByRole("dialog", { name: "会话的后台进程" })).toBeInTheDocument();
    expect(screen.getByText("node server.js --port 3000")).toBeInTheDocument();
  });
});
