import { publishCatalogFixture, setWorkbenchFixture } from "../fixtures/agent-inventory";
import type { SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { act, cleanup, render, renderHook, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { MachineDirectoryLists } from "./MachineDirectoryLists";
import type { MachineSummaryDirectory } from "../workspace/directory";
import { useAgentActivities } from "../workspace/useAgentActivity";
import type { Client } from "../protocol/client";

/**
 * A cross-machine directory is a navigation surface. Row actions live in the
 * session and project pages, not on every row; expanding a team shows its
 * members only.
 */

const session = (id: string, workspaceId: string, title: string): SessionSummary => ({
  id, workspaceId, title, agentId: "genet", status: "idle", archived: false,
  createdAtMs: 0, updatedAtMs: 2_000, messagePreview: {itemId: `i-${id}`, text: id, atMs: 2_000},
} as unknown as SessionSummary);

const workspace = (id: string, name: string, parent?: string): WorkspaceInfo => ({
  id, name, root: `/data/${name}`, isGitRepo: true, folders: [{name, root: `/data/${name}`}],
  ...(parent ? {agentSpace: {parentWorkspaceId: parent, revision: 1, members: [], skills: [], guidance: []}} : {}),
} as unknown as WorkspaceInfo);

const root = workspace("root", "XWorld-hy");
const plain = workspace("plain", "dev-ui");
const child = workspace("actor", "actor", "root");
const teamSession = session("front", "root", "地图试玩第一轮");
const memberSession = session("inner", "actor", "第三人称玩家控制器模块");

const row = {
  target: {id: "m1", deviceHandle: "m1", label: "本机", online: true},
  state: "ready", stateSource: "directory" as const,
  observedAt: new Date(3_000).toISOString(), updatedAt: new Date(3_000).toISOString(),
  activityComplete: true,
  sessions: [teamSession, memberSession], activeSessionKeys: new Set(),
  workspaces: [root, child, plain],
} as unknown as import("../workspace/directory").MachineSummary;

const prefer = vi.fn(), suspend = vi.fn(), unwatch = vi.fn();
const directory = {
  refresh: vi.fn(async () => {}), nextRetry: () => undefined,
  // Main's directory keeps preferred sources' live subscriptions first.
  prefer, suspend,
} as unknown as MachineSummaryDirectory;

const connections = {
  watchTargets: vi.fn(() => unwatch), use: vi.fn(async () => {}), acquire: vi.fn(), targets: vi.fn(async () => []),
} as unknown as import("../protocol/machine-connections").MachineConnections;

const host = {label: "本机"} as unknown as import("../host").Endpoint;
const onOpen = vi.fn(async () => {});
const onNewSession = vi.fn();
const onAddProject = vi.fn();

beforeEach(() => {
  localStorage.clear();
  vi.clearAllMocks();
  setWorkbenchFixture({
    client: null, connection: "ready", sessions: [],
    activeSessionId: null,
  });
  vi.useFakeTimers({shouldAdvanceTime: true});
});

afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.useRealTimers(); });

function renderList(section: "sessions" | "projects", sources = [row]) {
  return render(<MachineDirectoryLists connections={connections} directory={directory}
    view={{ sources, checked: sources.length, complete: true }}
    endpoint={host} section={section} open hidden={false}
    onOpen={onOpen} onNewSession={onNewSession} onAddProject={onAddProject} />);
}

it("waits before suspending a hidden directory and refreshes it on return", async () => {
  const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
  const show = (state: DocumentVisibilityState) => act(() => {
    visibility.mockReturnValue(state);
    document.dispatchEvent(new Event("visibilitychange"));
  });
  setWorkbenchFixture({ client: null, connection: "closed", sessions: [] });
  renderList("projects");
  await act(async () => {});
  expect(connections.watchTargets).toHaveBeenCalledTimes(1);
  expect(directory.refresh).toHaveBeenCalledTimes(1);
  // A roster change still requires its own refresh.
  await act(async () => { vi.mocked(connections.watchTargets).mock.calls[0]![0](); });
  expect(directory.refresh).toHaveBeenCalledTimes(2);
  show("hidden");
  expect(unwatch).toHaveBeenCalledTimes(1);
  await act(async () => { await vi.advanceTimersByTimeAsync(9_000); });
  expect(suspend).not.toHaveBeenCalled();
  show("visible");
  await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
  expect(suspend).not.toHaveBeenCalled();
  expect(connections.watchTargets).toHaveBeenCalledTimes(2);
  const refreshes = vi.mocked(directory.refresh).mock.calls.length;
  show("hidden");
  await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
  expect(suspend).toHaveBeenCalledTimes(1);
  show("visible");
  await act(async () => {});
  expect(directory.refresh).toHaveBeenCalledTimes(refreshes + 1);
});

it("prefers the current machine before the first directory read", async () => {
  vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
  const client = { identity: { machineId: "m1" } } as unknown as Client;
  setWorkbenchFixture({ client, connection: "ready", sessions: [] });
  renderList("projects");
  await act(async () => {});
  expect(prefer).toHaveBeenCalledWith(["m1"]);
  expect(directory.refresh).toHaveBeenCalledTimes(1);
  expect(prefer.mock.invocationCallOrder[0]).toBeLessThan(
    vi.mocked(directory.refresh).mock.invocationCallOrder[0]!,
  );
});

it("takes published activity for directory rows and the observed state for selected details", () => {
  const client = {} as Client;
  const listed = { ...memberSession, status: "running" as const };
  const detail = { ...teamSession, status: "running" as const };
  publishCatalogFixture(client, {
    sessions: [detail, listed],
    activeSessionKeys: new Set([JSON.stringify(["session", detail.workspaceId, detail.id])]),
  });
  setWorkbenchFixture({ client });

  const { result } = renderHook(useAgentActivities);
  expect(result.current.agents?.get("root")).toMatchObject({ running: true, ownRunning: true });
  expect(result.current.agents?.has("actor")).toBe(false);
});

describe("project rows", () => {
  it("ranks a project by its own source when a remote member has the same workspace ID", () => {
    const front = { ...root, agentSpace: { members: [{ machineId: "m2", workspaceId: root.id, name: "remote" }] } } as WorkspaceInfo;
    const timestamp = (id: string, workspaceId: string, atMs: number): SessionSummary => ({
      ...session(id, workspaceId, id), updatedAtMs: atMs, messagePreview: { itemId: id, text: id, atMs },
    });
    const local = { ...row, workspaces: [front, plain], sessions: [teamSession, timestamp("s_newer", plain.id, 4_000)] };
    const remote = { ...row, target: { ...row.target, id: "m2", deviceHandle: "m2", label: "远程" },
      workspaces: [workspace(root.id, "remote")], sessions: [timestamp("s_remote", root.id, 20_000)] };
    renderList("projects", [local, remote]);
    expect(screen.getAllByRole("region", { name: /^项目 (XWorld-hy|dev-ui)$/ }).map(item => item.getAttribute("aria-label")))
      .toEqual(["项目 dev-ui", "项目 XWorld-hy"]);
  });


  it("has no per-row overflow menu or separate right-side arrow; the row itself opens the project", async () => {
    renderList("projects");
    const project = screen.getByRole("region", {name: "项目 XWorld-hy"});
    expect(within(project).queryByRole("button", {name: "项目操作"})).not.toBeInTheDocument();
    expect(project.querySelector("div")?.querySelectorAll("button").length).toBe(2); // chevron + row button only
    expect(within(project).getByRole("button", {name: "打开项目 XWorld-hy"})).toBeTruthy();
    await userEvent.click(within(project).getByRole("button", {name: "打开项目 XWorld-hy"}));
    expect(onOpen).toHaveBeenCalledWith(row.target, undefined, "root", expect.anything());
  });

  it("expands to members only and clicking a member opens its Space page", async () => {
    renderList("projects");
    const project = screen.getByRole("region", {name: "项目 XWorld-hy"});
    expect(within(project).queryByText("地图试玩第一轮")).not.toBeInTheDocument();
    expect(within(project).queryByText("第三人称玩家控制器模块")).not.toBeInTheDocument();
    await userEvent.click(within(project).getByRole("button", {name: "展开成员 XWorld-hy"}));
    expect(within(project).queryByText("地图试玩第一轮")).not.toBeInTheDocument();
    const member = within(project).getByRole("button", {name: "打开成员 actor"});
    await userEvent.click(member);
    expect(onOpen).toHaveBeenCalledWith(row.target, undefined, "actor", expect.anything());
  });

  it("keeps main's preferred-source wiring when a team is expanded", async () => {
    renderList("projects");
    expect(prefer).toHaveBeenCalled();
    const before = prefer.mock.calls.length;
    await userEvent.click(screen.getByRole("button", {name: "展开成员 XWorld-hy"}));
    expect(prefer.mock.calls.length).toBeGreaterThan(before);
    // The local machine and the visible member sources stay preferred.
    expect(prefer.mock.lastCall?.[0]).toContain("m1");
  });

  it("needs no expansion control on a project without members", () => {
    renderList("projects");
    expect(screen.getByRole("region", {name: "项目 dev-ui"})).toBeInTheDocument();
    expect(screen.queryByRole("button", {name: "展开成员 dev-ui"})).not.toBeInTheDocument();
  });
});

describe("session rows", () => {
  it("keeps archived work visible while hiding inactive archives until requested", async () => {
    const archived = { ...session("archived", root.id, "旧会话"), archived: true };
    const pending = { ...session("pending", root.id, "需要关注"), archived: true, status: "waiting" as const };
    const internal = { ...session("internal", root.id, "系统创建"), labels: ["系统发起"] };
    renderList("sessions", [{ ...row, sessions: [...row.sessions, archived, pending, internal] }]);

    expect(screen.getByRole("button", { name: "打开会话 地图试玩第一轮" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "打开会话 需要关注" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "打开会话 旧会话" })).toBeNull();
    expect(screen.queryByRole("button", { name: "打开会话 系统创建" })).toBeNull();
    expect(screen.queryByRole("button", { name: "打开会话 第三人称玩家控制器模块" })).toBeNull();

    await userEvent.click(screen.getByRole("button", { name: "列表选项" }));
    await userEvent.click(screen.getByRole("menuitem", { name: "查看已归档" }));
    expect(screen.getByRole("button", { name: "打开会话 旧会话" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "打开会话 地图试玩第一轮" })).toBeNull();
  });

  it("has no per-row overflow menu and opens the session directly", async () => {
    renderList("sessions");
    expect(screen.queryByRole("button", {name: "会话操作"})).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", {name: "打开会话 地图试玩第一轮"}));
    expect(onOpen).toHaveBeenCalledWith(row.target, "front", undefined, expect.anything());
  });
});
