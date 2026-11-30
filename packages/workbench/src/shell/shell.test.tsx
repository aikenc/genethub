import { publishCatalogFixture, setWorkbenchFixture } from "../fixtures/agent-inventory";
import { setAgentFixtureState } from "../fixtures/agent-inventory";
import type { SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { act, cleanup, render, renderHook, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Endpoint, Host, WindowControls } from "../host";
import { useSessions, useWorkbench, useWorkspaces } from "../session/store";
import { sourceScopeCache, updateScopeObjects } from "../protocol/scope-cache";
import { useTheme } from "../theme/store";
import { RecentSessions } from "./ConversationRows";
import { SessionHeading } from "../session/SessionHeading";
import { TitleBar } from "./TitleBar";

/**
 * The two pieces of chrome around the workbench.
 *
 * Both exist because of the same complaint: the window did not look or read
 * like one application. The left edge hid every workspace but one behind a
 * dropdown, and the strip along the top was drawn by the OS in the OS's own
 * colours.
 */

const workspace = (id: string, name: string): WorkspaceInfo => ({
  id,
  name,
  root: `/home/me/${name}`,
  isGitRepo: true,
  folders: [{ name, root: "/home/me/" + name, rootHandle: `r_${id}` }],
});

const session = (id: string, workspaceId: string, title: string, running = false): SessionSummary => ({
  id,
  workspaceId,
  agentId: "genet",
  title,
  createdAtMs: 0,
  updatedAtMs: 0,
  archived: false,
  status: running ? "running" : "idle",
});

const host = (overrides: Partial<Host> = {}): Host => ({
  kind: "browser",
  endpoint: async () => ({ url: "ws://127.0.0.1:1/ws", via: "loopback", label: "本机" }),
  notify: () => {},
  openExternal: () => {},
  ...overrides,
});

const localEndpoint: Endpoint = {
  url: "ws://127.0.0.1:1/ws",
  via: "loopback",
  label: "本机",
};

const controls = (): WindowControls => ({
  minimize: vi.fn(),
  toggleMaximize: vi.fn(async () => true),
  isMaximized: vi.fn(async () => false),
  close: vi.fn(),
  setBackground: vi.fn(),
});

beforeEach(() => {
  localStorage.clear();
  document.documentElement.className = "dark";
  useTheme.setState({ preference: "system", resolved: "dark" });
  setAgentFixtureState({
    connection: "ready",
    workspaces: [workspace("w1", "genethub"), workspace("w2", "paseo"), workspace("w3", "demo")],
    activeWorkspaceId: "w1",
    sessions: [
      session("s1", "w1", "修复移动端横向拖动", true),
      session("s2", "w1", "更新流程"),
      session("s3", "w2", "relay 重连"),
    ],
    activeSessionId: "s1",
    agents: [],
    tabs: [],
    activeTabId: null,
    draft: null,
    selectSession: vi.fn(async () => {}),
    selectWorkspace: vi.fn(async () => {}),
    newSession: vi.fn(),
    openTab: vi.fn(),
    editSessionMetadata: vi.fn(async () => true),
    renameWorkspace: vi.fn(async () => {}),
    removeWorkspace: vi.fn(async () => {}),
    configureAgentSpace: vi.fn(async () => {}),
    deleteSession: vi.fn(async () => true),
  });
});

afterEach(() => {
  cleanup();
});

function openConversation(id = "s2", listHistory = false) {
  function OpenConversation() {
    const sessions = useSessions(), workspaces = useWorkspaces();
    const session = sessions.find(row => row.id === id)!;
    return <>
      <SessionHeading session={session} workspace={workspaces.find(row => row.id === session.workspaceId)}
        onOpenExpert={vi.fn()} />
      {listHistory && <RecentSessions sessions={sessions}
        workspaces={workspaces} activeSessionId={id} onPickSession={vi.fn()} />}
    </>;
  }
  render(<OpenConversation />);
}

it("selects the most recent confirmed rows before applying the history limit", () => {
  const project = workspace("w1", "genethub");
  const old = session("old", project.id, "旧会话");
  const newest = { ...session("a", project.id, "先显示"), updatedAtMs: 1, messagePreview: { itemId: "reply", text: "新回复", atMs: 10 } };
  const tied = { ...session("b", project.id, "后显示"), updatedAtMs: 10 };
  render(<RecentSessions sessions={[old, tied, newest]} limit={2} unread={row => row.id === newest.id}
    workspaces={[project]} activeSessionId={null} onPickSession={vi.fn()} />);

  const rows = within(screen.getByRole("list", { name: "最近会话" })).getAllByRole("listitem");
  expect(rows).toHaveLength(2);
  expect(rows[0]).toHaveTextContent("先显示");
  expect(within(rows[0]!).getByRole("img", { name: "有未读新回复" })).toBeInTheDocument();
  expect(rows[1]).toHaveTextContent("后显示");
  expect(within(rows[1]!).queryByRole("img", { name: "有未读新回复" })).toBeNull();
});

describe("what can be done to one conversation", () => {
  const openMenu = () => userEvent.click(screen.getByRole("button", { name: "会话菜单" }));

  it("refreshes selected catalog facts without rendering unrelated cache changes", () => {
    const client = useWorkbench.getState().client!;
    let renders = 0;
    function useSelectedCatalog() {
      renders++;
      return { sessions: useSessions(), projects: useWorkspaces() };
    }
    const { result } = renderHook(useSelectedCatalog);
    const initial = result.current;
    const before = renders;
    act(() => { updateScopeObjects(sourceScopeCache(client), [["unrelated", { open: true }]], []); });
    expect(result.current).toBe(initial);
    expect(renders).toBe(before);
    const sessions = [session("s2", "w1", "发布收尾")], workspaces = [workspace("w1", "当前项目")];
    act(() => { publishCatalogFixture(client, { sessions, workspaces }); });
    expect(result.current).toEqual({ sessions, projects: workspaces });
  });

  it("renames it from the session heading and sends the new name to the machine", async () => {
    openConversation();
    await openMenu();
    await userEvent.click(screen.getByRole("menuitem", { name: "重命名" }));

    const field = screen.getByLabelText("会话标题");
    await userEvent.clear(field);
    await userEvent.type(field, "发布收尾{Enter}");

    expect(useWorkbench.getState().editSessionMetadata).toHaveBeenCalledWith({ sessionId: "s2", title: "发布收尾" });
  });

  it("leaves the name alone when the edit is abandoned", async () => {
    openConversation();
    await openMenu();
    await userEvent.click(screen.getByRole("menuitem", { name: "重命名" }));
    await userEvent.type(screen.getByLabelText("会话标题"), "改一半{Escape}");

    expect(useWorkbench.getState().editSessionMetadata).not.toHaveBeenCalled();
    expect(screen.getByText("更新流程")).toBeInTheDocument();
  });

  it("adds, renames and removes labels, each as one atomic change", async () => {
    const editSessionMetadata = vi.fn(async () => true);
    setWorkbenchFixture({
      editSessionMetadata,
      sessions: [session("s1", "w1", "修复移动端横向拖动", true), session("s2", "w1", "更新流程"), { ...session("s4", "w1", "评审"), labels: ["4090", "pm"] }],
    });
    openConversation("s4", true);
    const history = within(screen.getByRole("list", { name: "最近会话" }));
    // Every row is three lines. Time and project stay on their own line; labels share a smaller line with the status icon.
    const review = history.getByText("评审").closest(".conversation-main");
    expect(review?.querySelectorAll(".entity-title, .conversation-facts, .conversation-marks")).toHaveLength(3);
    expect(review?.querySelector(".entity-title")?.textContent).toBe("评审");
    expect(review?.querySelector(".conversation-facts")?.textContent).toContain("genethub");
    expect(review?.querySelector(".conversation-facts")?.textContent).not.toContain("4090");
    expect(review?.querySelector(".conversation-marks")?.textContent).toContain("4090");
    const running = history.getByText("修复移动端横向拖动").closest(".conversation-main");
    expect(running?.querySelectorAll(".entity-title, .conversation-facts, .conversation-marks")).toHaveLength(3);
    expect(running?.querySelector(".conversation-marks")?.textContent).not.toContain("处理中");
    expect(running?.querySelector("[aria-label='Agent 处理中']")).not.toBeNull();

    await openMenu();
    await userEvent.click(screen.getByRole("menuitem", { name: "标签" }));
    await userEvent.type(screen.getByLabelText("添加标签"), "  mac {Enter}");
    expect(editSessionMetadata).toHaveBeenLastCalledWith({ sessionId: "s4", add: ["mac"], remove: [] });

    await userEvent.click(screen.getByRole("button", { name: "修改标签 pm" }));
    const rename = screen.getByLabelText("把标签 pm 改为");
    await userEvent.clear(rename);
    await userEvent.type(rename, "组长{Enter}");
    expect(editSessionMetadata).toHaveBeenLastCalledWith({ sessionId: "s4", add: ["组长"], remove: ["pm"] });

    await userEvent.click(screen.getByRole("button", { name: "删除标签 4090" }));
    expect(editSessionMetadata).toHaveBeenLastCalledWith({ sessionId: "s4", add: [], remove: ["4090"] });

    await userEvent.type(screen.getByLabelText("添加标签"), "十一个字符的标签名称呀{Enter}");
    expect(screen.getByRole("alert")).toHaveTextContent("最多 10 个字符");
    expect(editSessionMetadata).toHaveBeenCalledTimes(3);
  });

  it("opens one conversation's process dialog from the session heading menu", async () => {
    openConversation();
    await openMenu();
    await userEvent.click(screen.getByRole("menuitem", { name: "后台进程" }));

    expect(screen.getByRole("dialog", { name: "会话的后台进程" })).toBeInTheDocument();
    expect(screen.getByText(/更新流程 · 只显示这个会话/)).toBeInTheDocument();
  });

  it("asks once before deleting, because there is no way back", async () => {
    openConversation();
    await openMenu();
    await userEvent.click(screen.getByRole("menuitem", { name: "删除…" }));

    expect(useWorkbench.getState().deleteSession).not.toHaveBeenCalled();

    await userEvent.click(screen.getByRole("button", { name: "确认删除" }));
    expect(useWorkbench.getState().deleteSession).toHaveBeenCalledWith("s2");
  });

  it("lets the question be dropped", async () => {
    openConversation();
    await openMenu();
    await userEvent.click(screen.getByRole("menuitem", { name: "删除…" }));
    await userEvent.click(screen.getByRole("button", { name: "关闭删除会话" }));

    expect(useWorkbench.getState().deleteSession).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog", { name: "删除会话" })).not.toBeInTheDocument();
  });
});

/**
 * "移动端比例下的 tab 栏体验很差，空间太小了".
 *
 * The phone no longer keeps a strip. The header title is the switcher: one
 * line while closed, a list when opened, and the running/done counts stay
 * visible so the open set is still readable without the strip.
 */
describe("the strip along the top", () => {
  it("is not drawn where the window belongs to a browser", () => {
    render(
      <TitleBar
        host={host()}
        endpoint={localEndpoint}
        sidebarHidden={false}
        onToggleSidebar={() => {}}
      />,
    );

    expect(screen.queryByRole("menubar")).not.toBeInTheDocument();
  });

  it("minimises, maximises and closes through the shell", async () => {
    const window = controls();
    render(
      <TitleBar
        host={host({ window })}
        endpoint={localEndpoint}
        sidebarHidden={false}
        onToggleSidebar={() => {}}
      />,
    );

    await userEvent.click(screen.getByLabelText("最小化"));
    await userEvent.click(screen.getByLabelText("最大化"));
    await userEvent.click(screen.getByLabelText("关闭"));

    expect(window.minimize).toHaveBeenCalled();
    expect(window.toggleMaximize).toHaveBeenCalled();
    // Closing is the shell's decision, not ours: on the desktop it hides the
    // window and leaves the daemon running, which is what the tray is for.
    expect(window.close).toHaveBeenCalled();
  });

  it("switches the palette from the 视图 menu", async () => {
    render(
      <TitleBar
        host={host({ window: controls() })}
        endpoint={localEndpoint}
        sidebarHidden={false}
        onToggleSidebar={() => {}}
      />,
    );

    await userEvent.click(screen.getByRole("menuitem", { name: "视图" }));
    await userEvent.click(screen.getByRole("menuitemradio", { name: "亮色" }));

    expect(document.documentElement.classList.contains("light")).toBe(true);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("does not offer the local folder picker while connected to a remote machine", async () => {
    const pickDirectory = vi.fn(async () => "/local/path");
    render(
      <TitleBar
        host={host({ window: controls(), pickDirectory })}
        endpoint={{ url: "wss://relay.test", via: "relay", label: "工作电脑" }}
        sidebarHidden={false}
        onToggleSidebar={() => {}}
      />,
    );

    await userEvent.click(screen.getByRole("menuitem", { name: "文件" }));
    expect(screen.getByRole("menuitem", { name: "打开项目…" })).toBeDisabled();
    expect(pickDirectory).not.toHaveBeenCalled();
  });

  it("offers to give the left column's room back, and says which way round it is", async () => {
    const onToggleSidebar = vi.fn();
    const { rerender } = render(
      <TitleBar
        host={host({ window: controls() })}
        endpoint={localEndpoint}
        sidebarHidden={false}
        onToggleSidebar={onToggleSidebar}
      />,
    );

    await userEvent.click(screen.getByRole("menuitem", { name: "视图" }));
    await userEvent.click(screen.getByRole("menuitem", { name: "隐藏左栏" }));
    expect(onToggleSidebar).toHaveBeenCalled();

    rerender(
      <TitleBar
        host={host({ window: controls() })}
        endpoint={localEndpoint}
        sidebarHidden
        onToggleSidebar={onToggleSidebar}
      />,
    );
    await userEvent.click(screen.getByRole("menuitem", { name: "视图" }));
    expect(screen.getByRole("menuitem", { name: "显示左栏" })).toBeInTheDocument();
  });
});
