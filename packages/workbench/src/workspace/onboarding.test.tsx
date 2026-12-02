import { seedTimelineExecution, splitTimelineFixture } from "../fixtures/timeline";
import { setWorkbenchFixture } from "../fixtures/agent-inventory";
import { fixtureTimeline } from "../fixtures/timeline";
import { fixtureAgentInventory } from "../fixtures/agent-inventory";
import { fixtureSessionPage } from "../protocol/testing/fake-socket";
import type { AgentInfo, NativeAction, WorkspaceInfo } from "@genehub/proto";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { App } from "../App";
import { OpenProject } from "./OpenProject";
import { WorkspaceDetailsDialog } from "./WorkspaceDetailsDialog";
import { FolderNameEditor } from "../files/FolderNameEditor";
import type { Host } from "../host";
import { Client } from "../protocol/client";
import { readAgents, timelineOf, useWorkbench } from "../session/store";


vi.mock("./directory", async (original) => {
  const actual = await original<typeof import("./directory")>();
  const { fixtureCatalogSource, fixtureCatalogSnapshots } = await import("../protocol/testing/fake-socket");
  return {
    ...actual,
    catalogSourceSnapshot: (client: Client | null) => client && (fixtureCatalogSnapshots.get(client) ?? actual.catalogSourceSnapshot(client)),
    readCatalogSource: (client: Client) => client instanceof Client ? actual.readCatalogSource(client) : fixtureCatalogSource(client),
  };
});

/**
 * The first minute after installing.
 *
 * Everything here was reachable through the protocol before and unreachable
 * through the interface: a fresh machine showed a workbench with every control
 * greyed out and no explanation. These cases exist so that cannot come back.
 */

type PickerReply = { type: "action"; data: import("@genehub/proto").SessionSummary } | { type: "ack" } | { type: "workspace"; data: WorkspaceInfo } | { type: "hubStatus"; data: import("@genehub/proto").HubStatus } | { type: "workspace-list"; data: WorkspaceInfo[] } | { type: "directory"; data: import("@genehub/proto").DirectoryListing } | { type: "settings"; data: import("@genehub/proto").Settings } | { type: "agents"; data: AgentInfo[] } | { type: "session.page"; data: import("@genehub/proto").SessionPageResult[] };

type PickerRequest = NativeAction | { type: "hub-status" | "settings" | "agents" | "session.page" | "workspace-list" } | { type: "directory.list"; payload: { path: string | null } };

function stubClient(answers: Partial<Record<PickerRequest["type"], (payload: never) => PickerReply>>) {
  const calls: PickerRequest[] = [];
  let onState: ((state: string) => void) | undefined;
  let connectionState = "connecting";
  const call = async (request: PickerRequest) => {
    calls.push(request);
    const answer = answers[request.type];
    if (answer) return answer((request as { payload?: never }).payload as never);
  };
  const client = {
    get connectionState() { return connectionState; },
    setDataChannelEnabled() {},
    setRtcEnabled() {},
    call,
    act: async (type: string, payload: unknown) => {
      const result = await call({ type, payload } as PickerRequest);
      return result && "data" in result ? result.data : null;
    },
    readScope: async (scope: "directory.list" | "settings" | "hub-status" | "agents" | "session.page" | "workspace-list", payload: { path: string | null }) => {
      const result = await call(scope === "directory.list" ? { type: scope, payload } : {type: scope});
      if (result && "data" in result) return result.data;
      return null;
    },
    connect: () => {
      // Real sockets fire "ready" after the handshake; do the same so attach
      // has time to register its listener before the state change arrives.
      queueMicrotask(() => { connectionState = "ready"; onState?.("ready"); });
    },
    close: () => {},
    stream: fixtureTimeline(async () => ({
      snapshot: {
        seq: 0,
        items: [],
        pendingPermission: undefined,
        summary: {
          id: "s1",
          workspaceId: "w1",
          agentId: "genet",
          title: "新会话",
          createdAtMs: 0,
          updatedAtMs: 0,
          archived: false,
          status: "idle",
        },
      },
      replayed: [],
      reset: false,
    }), async () => {}),

    onPty: () => () => {},
    onNotice: () => () => {},
    observeView: () => () => {},
    watchScope: (scope: string) => ({
      snapshot: () => undefined,
      confirmed: () => false,
      subscribe: (onChange: (agents: AgentInfo[]) => void) => {
        if (scope === "agents") {
          const inventory = answers.agents?.(undefined as never);
          if (inventory?.type === "agents") onChange(inventory.data);
        }
        return () => {};
      },
    }),
    onStateChange: (listener: (state: string) => void) => {
      onState = listener;
      return () => {};
    },
  } as unknown as Client;
  fixtureAgentInventory(client);
  return { client, calls };
}

const READY_AGENT: AgentInfo = {
  id: "genet",
  label: "GeneHub Agent",
  builtin: true,
  probe: { state: "ready" },
  capabilities: {
    interrupt: true,
    setModel: true,
    setMode: true,
    setEffort: false,
    setFast: false,
    permissions: true,
    resume: true,
    fork: false,
    attachments: false,
  },
  catalog: {
    models: [
      { id: "deepseek/deepseek-v4-flash", label: "flash", reasoning: false, efforts: [], supportsFast: false },
    ],
    modes: [],
    commands: [],
    defaultModel: "deepseek/deepseek-v4-flash",
    defaultMode: undefined,
  },
};

const UNCONFIGURED_AGENT: AgentInfo = {
  ...READY_AGENT,
  catalog: {
    models: [],
    modes: [],
    commands: [],
    defaultModel: undefined,
    defaultMode: undefined,
  },
};

function hostWith(overrides: Partial<Host> = {}): Host {
  return {
    kind: "browser",
    endpoint: async () => ({ url: "ws://127.0.0.1:1/ws", via: "loopback", label: "本机" }),
    notify: () => {},
    openExternal: () => {},
    ...overrides,
  };
}

function workspace(
  id: string,
  name: string,
  root: string,
  isGitRepo: boolean,
): WorkspaceInfo {
  return {
    id,
    name,
    root,
    isGitRepo,
    folders: [{ name, root, rootHandle: `r_${name}` }],
  };
}

/** Renders the app against a stubbed daemon, with no socket anywhere. */
async function start(client: Client, host: Host) {
  render(<App host={host} connect={() => client} />);
  await waitFor(() => expect(readAgents(useWorkbench.getState().client).length).toBeGreaterThan(0));
}

beforeEach(() => {
  window.history.replaceState(null, "", "/");
  localStorage.clear();
  setWorkbenchFixture({
    client: null,
    activeWorkspaceId: null,
    sessions: [],
    activeSessionId: null,
    draft: null,
    addressScope: "machine",
    tabs: [],
    activeTabId: null,
    rightPanel: null,

    preferenceEdit: null,
    notice: null,
  });
});

describe("the first run", () => {
  it("does not ask for a project while the socket is still coming up", async () => {
    const { client } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    (client as { connect: () => void }).connect = () => {};
    render(<App host={hostWith()} connect={() => client} />);

    expect(await screen.findByText("正在连这台机器…")).toBeInTheDocument();
    expect(screen.queryByText("先打开一个项目。")).not.toBeInTheDocument();
  });

  it("asks for a project before anything else, and opens the one that is picked", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "workspace.open": () => ({
        type: "workspace",
        data: workspace("w1", "app", "/home/me/app", true),
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
    });
    const pickDirectory = vi.fn(async () => "/home/me/app");
    await start(client, hostWith({ pickDirectory }));

    expect(await screen.findByText("先打开一个项目。")).toBeInTheDocument();

    await userEvent.click(screen.getAllByRole("button", { name: "添加项目" })[0]!);

    await waitFor(() => {
      const opened = calls.find((call) => call.type === "workspace.open");
      expect(opened?.payload).toEqual({ root: "/home/me/app" });
    });
    expect(pickDirectory).toHaveBeenCalled();
  });

  it("uses the native .code-workspace picker when the desktop offers it", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "workspace.open": () => ({
        type: "workspace",
        data: {
          ...workspace("w1", "suite", "/home/me/product", true),
          workspaceFile: "/home/me/suite.code-workspace",
          folders: [
            { name: "Product", root: "/home/me/product", rootHandle: "r_product" },
            { name: "Docs", root: "/home/me/docs", rootHandle: "r_docs" },
          ],
        },
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
    });
    const pickWorkspaceFile = vi.fn(async () => "/home/me/suite.code-workspace");
    await start(
      client,
      hostWith({
        pickDirectory: async () => null,
        pickWorkspaceFile,
      }),
    );

    await userEvent.click(screen.getAllByRole("button", { name: "添加项目" })[0]!);
    await userEvent.click(screen.getByRole("button", { name: "打开 .code-workspace" }));

    await waitFor(() => {
      expect(calls.find((call) => call.type === "workspace.open")?.payload).toEqual({
        root: "/home/me/suite.code-workspace",
      });
    });
    expect(pickWorkspaceFile).toHaveBeenCalled();
  });

  it("does not browse this device when the desktop shell is connected to a remote machine", async () => {
    const { client } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    const pickDirectory = vi.fn(async () => "/local/path");
    await start(
      client,
      hostWith({
        kind: "desktop",
        endpoint: async () => ({ url: "wss://relay.test", via: "relay", label: "工作电脑" }),
        pickDirectory,
      }),
    );

    expect(
      await screen.findAllByRole("button", { name: "添加项目" }),
    ).not.toHaveLength(0);
    expect(screen.queryByRole("button", { name: "打开文件夹" })).not.toBeInTheDocument();
    expect(pickDirectory).not.toHaveBeenCalled();
  });

  /**
   * The paths belong to the remote machine, so its daemon supplies the folders
   * instead of asking the person to remember and type one.
   */
  it("browses and selects a folder on a remote machine", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "workspace.open": () => ({
        type: "workspace",
        data: workspace("w1", "app", "/srv/app", false),
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "directory.list": (payload: { path: string | null }) => ({
        type: "directory",
        data: payload.path
          ? { path: "/srv/app", parent: "/srv", directories: [], workspaceFiles: [], roots: false }
          : {
              path: "/srv",
              parent: "/",
              directories: [{ name: "app", path: "/srv/app" }],
              workspaceFiles: [],
              roots: false,
            },
      }),
    });
    await start(client, hostWith());

    await userEvent.click(
      (await screen.findAllByRole("button", { name: "添加项目" }))[0]!,
    );
    await userEvent.click(await screen.findByRole("button", { name: /app/ }));
    await userEvent.click(screen.getByRole("button", { name: "添加此项目" }));

    await waitFor(() => {
      expect(calls.find((call) => call.type === "workspace.open")?.payload).toEqual({
        root: "/srv/app",
      });
    });
  });

  it("discards a native file-menu selection after changing machines", async () => {
    const project = workspace("w1", "current", "/srv/current", false);
    const answers = {
      agents: () => ({ type: "agents" as const, data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list" as const, data: [project] }),
      "workspace.open": () => ({ type: "workspace" as const, data: project }),
      "hub-status": () => ({ type: "hubStatus" as const, data: { state: "unpaired" as const } }),
    };
    const local = stubClient(answers), next = stubClient(answers);
    let finish!: (path: string) => void;
    const pickDirectory = vi.fn(() => new Promise<string>(resolve => { finish = resolve; }));
    await start(local.client, hostWith({ pickDirectory, window: {
      minimize: () => {}, toggleMaximize: async () => false, isMaximized: async () => false,
      close: () => {}, setBackground: () => {},
    } }));

    await userEvent.click(await screen.findByRole("menuitem", { name: "文件" }));
    await userEvent.click(screen.getByRole("menuitem", { name: "打开项目…" }));
    expect(pickDirectory).toHaveBeenCalledOnce();
    act(() => setWorkbenchFixture({ client: next.client }));
    await act(async () => finish("/only-on-previous-machine"));

    expect([...local.calls, ...next.calls].some(call => call.type === "workspace.open")).toBe(false);

    act(() => setWorkbenchFixture({ client: local.client }));
    await userEvent.click(screen.getByRole("menuitem", { name: "文件" }));
    await userEvent.click(screen.getByRole("menuitem", { name: "打开项目…" }));
    await act(async () => finish("/srv/current "));
    expect(local.calls.find(call => call.type === "workspace.open")?.payload).toEqual({ root: "/srv/current " });
  });

  it("shows an empty folder list when adding a directory among workspace files", async () => {
    const client = { readScope: vi.fn(async () => ({
      path: "/projects", parent: "/", directories: [], roots: false,
      workspaceFiles: [{ name: "project.code-workspace", path: "/projects/project.code-workspace" }],
    })) } as unknown as Client;
    setWorkbenchFixture({ client });
    const endpoint = { url: "wss://relay.test", via: "relay" as const, label: "工作电脑" };
    render(<OpenProject host={hostWith()} endpoint={endpoint} directoryAction={{ onPick: async () => {} }} />);

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    expect(await screen.findByText("这里没有子文件夹")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /project.code-workspace/ })).not.toBeInTheDocument();
  });

  it("drops a late directory reply after choosing another machine", async () => {
    const listing = (path: string) => ({ path, parent: null, directories: [], workspaceFiles: [], roots: false });
    let reply!: (value: ReturnType<typeof listing>) => void;
    const old = { readScope: vi.fn(() => new Promise(resolve => { reply = resolve; })) } as unknown as Client;
    const next = { readScope: vi.fn(async () => listing("/only-on-next-machine")) } as unknown as Client;
    setWorkbenchFixture({ client: old });
    const endpoint = { url: "wss://relay.test", via: "relay" as const, label: "工作电脑" };
    render(<OpenProject host={hostWith()} endpoint={endpoint} directoryAction={{ onPick: async () => {} }} />);

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    await waitFor(() => expect(old.readScope).toHaveBeenCalled());
    act(() => setWorkbenchFixture({ client: next }));
    await act(async () => reply(listing("/only-on-previous-machine")));
    expect(screen.queryByText("/only-on-previous-machine")).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    expect(await screen.findByText("/only-on-next-machine")).toBeInTheDocument();
  });

  it("drops directory results from a previous visit to the same machine", async () => {
    const listing = (path: string) => ({ path, parent: null, directories: [], workspaceFiles: [], roots: false });
    let finish!: (value: ReturnType<typeof listing>) => void;
    const read = vi.fn()
      .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValue(listing("/current-visit"));
    const source = { readScope: read } as unknown as Client;
    const other = { readScope: vi.fn() } as unknown as Client;
    setWorkbenchFixture({ client: source });
    const endpoint = { url: "wss://relay.test", via: "relay" as const, label: "工作电脑" };
    render(<OpenProject host={hostWith()} endpoint={endpoint} directoryAction={{ onPick: async () => {} }} />);

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    await waitFor(() => expect(read).toHaveBeenCalledTimes(1));
    act(() => setWorkbenchFixture({ client: other }));
    act(() => setWorkbenchFixture({ client: source }));
    await act(async () => finish(listing("/retired-visit")));
    expect(screen.queryByText("/retired-visit")).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    expect(await screen.findByText("/current-visit")).toBeInTheDocument();
  });

  it("discards a native picker result after switching machines", async () => {
    let finish!: (path: string) => void;
    const pickDirectory = vi.fn(() => new Promise<string>(resolve => { finish = resolve; }));
    const onPick = vi.fn(async () => {});
    const host = hostWith({ pickDirectory });
    const previous = { url: "ws://127.0.0.1/ws", via: "loopback" as const, label: "本机" };
    const next = { url: "wss://relay.test", via: "relay" as const, label: "工作电脑" };
    setWorkbenchFixture({ client: stubClient({}).client });
    const { rerender } = render(<OpenProject host={host} endpoint={previous} directoryAction={{ onPick }} />);

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    expect(pickDirectory).toHaveBeenCalledOnce();
    act(() => setWorkbenchFixture({ client: stubClient({}).client }));
    rerender(<OpenProject host={host} endpoint={next} directoryAction={{ onPick }} />);
    await act(async () => finish("/only-on-previous-machine"));

    expect(onPick).not.toHaveBeenCalled();
  });

  it("ignores a saved directory receipt after the user closes its picker", async () => {
    const client = { readScope: vi.fn(async () => ({
      path: "/project", parent: "/", directories: [], workspaceFiles: [], roots: false,
    })) } as unknown as Client;
    let confirm!: () => void;
    const onPick = vi.fn(() => new Promise<void>(resolve => { confirm = resolve; }));
    const onOpened = vi.fn();
    setWorkbenchFixture({ client });
    const endpoint = { url: "wss://relay.test", via: "relay" as const, label: "工作电脑" };
    render(<OpenProject host={hostWith()} endpoint={endpoint} directoryAction={{ onPick }} onOpened={onOpened} />);

    await userEvent.click(screen.getByRole("button", { name: "添加目录" }));
    await userEvent.click(await screen.findByRole("button", { name: "添加此目录" }));
    expect(onPick).toHaveBeenCalledWith("/project");
    await userEvent.click(screen.getByRole("button", { name: "取消" }));
    await act(async () => confirm());

    expect(onOpened).not.toHaveBeenCalled();
  });

  it("starts the project browser at the selected workspace before an older remembered path", async () => {
    localStorage.setItem("genehub:project-picker:loopback:本机", "/srv/older");
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "current", "/srv/current", false)],
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "directory.list": (payload: { path: string | null }) => ({
        type: "directory",
        data: {
          path: payload.path ?? "/home/me",
          parent: "/srv",
          directories: [],
          workspaceFiles: [],
          roots: false,
        },
      }),
    });
    await start(client, hostWith());

    await userEvent.click(await screen.findByRole("button", { name: "切换项目" }));
    await userEvent.click(screen.getByRole("button", { name: "新建项目" }));

    await waitFor(() => {
      expect(calls.find((call) => call.type === "directory.list")?.payload).toEqual({
        path: "/srv/current",
      });
    });
  });

  it("falls back to the last browsed directory when no workspace is selected", async () => {
    localStorage.setItem("genehub:project-picker:loopback:本机", "/srv/remembered");
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "directory.list": (payload: { path: string | null }) => ({
        type: "directory",
        data: {
          path: payload.path ?? "/home/me",
          parent: "/srv",
          directories: [],
          workspaceFiles: [],
          roots: false,
        },
      }),
    });
    await start(client, hostWith());

    await userEvent.click(
      (await screen.findAllByRole("button", { name: "添加项目" }))[0]!,
    );

    await waitFor(() => {
      expect(calls.find((call) => call.type === "directory.list")?.payload).toEqual({
        path: "/srv/remembered",
      });
    });
  });

  it("opens a .code-workspace file exposed by the remote directory picker", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "workspace.open": () => ({
        type: "workspace",
        data: {
          id: "w_suite",
          name: "suite",
          root: "/srv/product",
          isGitRepo: true,
          workspaceFile: "/srv/suite.code-workspace",
          folders: [
            { name: "Product", root: "/srv/product", rootHandle: "r_product" },
            { name: "Docs", root: "/srv/docs", rootHandle: "r_docs" },
          ],
        },
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "directory.list": () => ({
        type: "directory",
        data: {
          path: "/srv",
          parent: "/",
          directories: [],
          workspaceFiles: [
            { name: "suite.code-workspace", path: "/srv/suite.code-workspace" },
          ],
          roots: false,
        },
      }),
    });
    await start(client, hostWith());

    await userEvent.click(
      (await screen.findAllByRole("button", { name: "添加项目" }))[0]!,
    );
    await userEvent.click(
      await screen.findByRole("button", { name: /suite\.code-workspace/ }),
    );

    await waitFor(() => {
      expect(calls.find((call) => call.type === "workspace.open")?.payload).toEqual({
        root: "/srv/suite.code-workspace",
      });
    });
  });

  it("climbs from a Windows drive root into the machine roots listing", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "directory.list": (payload: { path: string | null }) => {
        if (payload.path === "") {
          return {
            type: "directory",
            data: {
              path: "",
              parent: null,
              directories: [
                { name: "C:", path: "C:\\" },
                { name: "D:", path: "D:\\" },
              ],
              workspaceFiles: [],
              roots: true,
            },
          };
        }
        return {
          type: "directory",
          data: {
            path: "C:\\",
            parent: "",
            directories: [{ name: "Users", path: "C:\\Users" }],
            workspaceFiles: [],
            roots: false,
          },
        };
      },
    });
    await start(client, hostWith());

    await userEvent.click(
      (await screen.findAllByRole("button", { name: "添加项目" }))[0]!,
    );
    expect(await screen.findByText("C:\\")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: /所有磁盘/ }));
    expect(await screen.findByRole("heading", { name: "选择磁盘" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /D:/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "添加此项目" })).toBeDisabled();
    expect(calls.some((call) => call.type === "directory.list" && call.payload.path === "")).toBe(
      true,
    );
  });

  it("creates a folder from the remote project picker", async () => {
    let directories = [{ name: "app", path: "/srv/app" }];
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "directory.list": () => ({
        type: "directory",
        data: {
          path: "/srv",
          parent: "/",
          directories,
          workspaceFiles: [],
          roots: false,
        },
      }),
      "directory.mkdir": (payload: { parent: string; name: string }) => {
        directories = [
          ...directories,
          { name: payload.name, path: `${payload.parent}/${payload.name}` },
        ];
        return { type: "ack" };
      },
    });
    await start(client, hostWith());

    await userEvent.click(
      (await screen.findAllByRole("button", { name: "添加项目" }))[0]!,
    );
    await userEvent.click(await screen.findByRole("button", { name: "新建文件夹" }));
    await screen.findByLabelText("新文件夹名称");
    await userEvent.keyboard("{Escape}");
    expect(screen.queryByLabelText("新文件夹名称")).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "新建文件夹" }));
    const input = await screen.findByLabelText("新文件夹名称");
    await userEvent.clear(input);
    await userEvent.type(input, "  fresh  {Enter}");

    await waitFor(() => {
      expect(calls.find((call) => call.type === "directory.mkdir")?.payload).toEqual({
        parent: "/srv",
        name: "fresh",
      });
    });
    expect(await screen.findByRole("button", { name: /fresh/ })).toBeInTheDocument();
    const create = calls.findIndex(call => call.type === "directory.mkdir");
    expect(calls.slice(create + 1)).toContainEqual({ type: "directory.list", payload: { path: "/srv" } });
  });

  it("wraps project dialog focus through visible controls and returns it on dismissal", () => {
    const close = vi.fn();
    const dialogView = (open: boolean) => <><button>项目入口</button>{open && (
      <WorkspaceDetailsDialog onClose={close}>
        <a href="#docs">说明</a><button hidden>隐藏</button>
      </WorkspaceDetailsDialog>
    )}</>;
    const { rerender } = render(dialogView(false));
    screen.getByRole("button", { name: "项目入口" }).focus();
    const rects = vi.spyOn(HTMLElement.prototype, "getClientRects").mockImplementation(function (this: HTMLElement) {
      return { length: this.hidden ? 0 : 1 } as DOMRectList;
    });
    try {
      rerender(dialogView(true));
      const dialog = screen.getByRole("dialog", { name: "项目详情" });
      const first = within(dialog).getByRole("button", { name: "关闭项目详情" });
      const last = within(dialog).getByRole("link", { name: "说明" });
      expect(first).toHaveFocus();
      fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
      expect(last).toHaveFocus();
      fireEvent.keyDown(last, { key: "Tab" });
      expect(first).toHaveFocus();
      fireEvent.keyDown(first, { key: "Escape" });
      expect(close).toHaveBeenCalledOnce();
      rerender(dialogView(false));
      expect(screen.getByRole("button", { name: "项目入口" })).toHaveFocus();
    } finally {
      rects.mockRestore();
    }
  });

  it("blocks a second folder submission while the current one is pending", async () => {
    const onCreate = vi.fn(async () => {});
    render(<FolderNameEditor name="  fresh  " onChange={() => {}} onCancel={() => {}}
      onCreate={onCreate} busy layout="panel" />);
    await userEvent.click(screen.getByLabelText("新文件夹名称"));
    await userEvent.keyboard("{Enter}");
    expect(screen.getByRole("button", { name: "创建" })).toBeDisabled();
    expect(onCreate).not.toHaveBeenCalled();
  });

  it("says a directory that is not there is not there, instead of doing nothing", async () => {
    const { client } = stubClient({
      "workspace.open": () => { throw new Error("no such directory: /nope"); },
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [] }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "directory.list": () => ({
        type: "directory",
        data: { path: "/nope", parent: "/", directories: [], workspaceFiles: [], roots: false },
      }),
    });

    await start(client, hostWith());

    await userEvent.click(
      (await screen.findAllByRole("button", { name: "添加项目" }))[0]!,
    );
    await userEvent.click(await screen.findByRole("button", { name: "添加此项目" }));

    expect(await screen.findByText(/no such directory/)).toBeInTheDocument();
  });

  /**
   * The agent's catalog is built from the providers that are configured, so an
   * empty one means there is no key — a more truthful signal than reading the
   * settings, because it is the same thing that decides whether a turn can run.
   */
  it("points at the key when a project is open but no model is reachable", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [UNCONFIGURED_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "app", "/home/me/app", true)],
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: [], providers: [] } }),
    });
    await start(client, hostWith());

    expect(await screen.findByText("还没有可用的模型。")).toBeInTheDocument();
    expect(calls.some((call) => call.type === "session.create")).toBe(false);

    await userEvent.click(screen.getByRole("button", { name: "去配置" }));
    // The built-in Agent's own window is where a provider is added.
    expect(await screen.findByRole("dialog", { name: "模型与 Agent" })).toBeInTheDocument();
    await userEvent.click(await screen.findByRole("button", { name: /^配置 / }));
    expect(await screen.findByLabelText("provider API Key")).toHaveAttribute("type", "password");
  });

  it("does not misdiagnose an empty OpenCode catalog as a missing GeneHub key", async () => {
    const opencode: AgentInfo = {
      ...UNCONFIGURED_AGENT,
      id: "opencode",
      label: "OpenCode",
      builtin: false,
      source: "user",
      capabilities: {
        ...UNCONFIGURED_AGENT.capabilities,
        setEffort: false,
        setMode: false,
        permissions: false,
        attachments: true,
      },
    };
    const { client } = stubClient({
      "agents": () => ({ type: "agents", data: [opencode] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "app", "/home/me/app", true)],
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    await start(client, hostWith());

    expect(await screen.findByPlaceholderText(/描述任务/)).toBeInTheDocument();
    expect(screen.queryByText("还没有可用的模型。")).not.toBeInTheDocument();
    expect(useWorkbench.getState().draft?.agentId).toBe("opencode");
  });

  /**
   * The daemon gives a machine that has never been used a folder to work in,
   * so by the time the interface loads the only thing between the user and a
   * first message is a session — and there is no decision in it worth asking
   * about.
   *
   * Landing there costs nothing on the machine: the conversation is a draft
   * until it is used. Every first visit to a project used to leave a stored
   * session behind whether or not anyone ever said anything in it.
   */
  it("goes straight into a conversation once the project and the key are there", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "GeneHub", "/home/me/GeneHub", false)],
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.create": () => ({ type: "action", data: session("s1", 0) }),
    });
    await start(client, hostWith());

    expect(await screen.findByPlaceholderText(/描述任务/)).toBeInTheDocument();
    expect(screen.queryByText(/已就绪/)).not.toBeInTheDocument();
    await waitFor(() =>
      expect(useWorkbench.getState().draft).toMatchObject({
        workspaceId: "w1",
        agentId: "genet",
      }),
    );
    expect(calls.some((call) => call.type === "session.create")).toBe(false);
  });

  it("writes the session once that first message is actually sent", async () => {
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "GeneHub", "/home/me/GeneHub", false)],
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.create": () => ({ type: "action", data: session("s1", 0) }),
    });
    Object.assign(client, { identity: { machineId: "m_onboarding" } });
    await start(client, hostWith());

    await userEvent.type(await screen.findByPlaceholderText(/描述任务/), "在这里改一行{Enter}");

    await waitFor(() => {
      expect(calls.find((call) => call.type === "session.create")?.payload).toMatchObject({
        workspaceId: "w1",
        agentId: "genet",
        modelId: "deepseek/deepseek-v4-flash",
      });
      expect(calls.find((call) => call.type === "session.send")?.payload).toMatchObject({
        sessionId: "s1",
        text: "在这里改一行",
      });
    });
  });

  /**
   * The daemon leaves a session unnamed until there is something to name it
   * after, so the word on screen is this side's to choose — and it has to be
   * in the same language as everything around it.
   */
  it("names a session nobody has named yet in the interface's own words", async () => {
    const { client } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "GeneHub", "/home/me/GeneHub", false)],
      }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.create": () => ({
        type: "action",
        data: { ...session("s1", 0), title: undefined },
      }),
    });
    await start(client, hostWith());

    await waitFor(() =>
      expect(useWorkbench.getState().tabs.some((tab) => tab.title === "新会话")).toBe(true),
    );
  });

  /** Reconnecting means continuing, not starting over. */
  it("comes back to the conversation that was last touched", async () => {
    const subscribed: string[] = [];
    const { client, calls } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "app", "/home/me/app", true)],
      }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([session("older", 10), session("newest", 99), session("middle", 50)]) }),
    });
    (client as unknown as { stream: unknown }).stream = fixtureTimeline(async id => {
      subscribed.push(id);
      return { snapshot: { seq: 0, items: [], summary: session(id, 0) } };
    });
    await start(client, hostWith());

    await waitFor(() => expect(subscribed).toEqual(["newest"]));
    expect(calls.some((call) => call.type === "session.create")).toBe(false);
  });

  it("keeps a bookmarked machine home on a new conversation and titles the tab after the machine", async () => {
    window.history.replaceState(null, "", "/m-17ef85c5");
    const subscribed: string[] = [];
    const { client } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({
        type: "workspace-list",
        data: [workspace("w1", "app", "/home/me/app", true)],
      }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([session("older", 10), session("newest", 99)]) }),
    });
    Object.assign(client, { identity: { machineId: "m_17ef85c530554af9bb7de6c19116aff0" } });
    (client as unknown as { stream: unknown }).stream = fixtureTimeline(async id => {
      subscribed.push(id);
      return { snapshot: { seq: 0, items: [], summary: session(id, 0) } };
    });
    await start(client, hostWith());

    await waitFor(() => expect(useWorkbench.getState().draft?.workspaceId).toBe("w1"));
    expect(useWorkbench.getState().activeSessionId).toBeNull();
    expect(useWorkbench.getState().addressScope).toBe("machine");
    expect(subscribed).toEqual([]);
    await waitFor(() => expect(window.location.pathname).toBe("/m-17ef85c5"));
    await waitFor(() => expect(document.title).toBe("本机"));
    expect(screen.getByRole("heading", { name: "app" })).toBeInTheDocument();
  });
});

describe("a stopped interaction", () => {
  it("gives the approval card the action area instead of covering it with the composer", async () => {
    const project = workspace("w1", "game", "/home/me/game", true);
    const { client } = stubClient({
      "agents": () => ({ type: "agents", data: [READY_AGENT] }),
      "workspace-list": () => ({ type: "workspace-list", data: [project] }),
      "session.page": () => ({ type: "session.page", data: fixtureSessionPage([
          {
            id: "s1",
            workspaceId: project.id,
            agentId: READY_AGENT.id,
            title: "初始化团队",
            createdAtMs: 1,
            updatedAtMs: 1,
            archived: false,
            status: "waiting",
          },
        ]) }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    await start(client, hostWith());
    await waitFor(() => expect(useWorkbench.getState().activeSessionId).toBe("s1"));
    expect(screen.getByLabelText("任务描述")).toBeInTheDocument();

    act(() => {
      const state = useWorkbench.getState();
      const { execution } = splitTimelineFixture({
        ...timelineOf(state),
        status: "waiting",
        pendingPermission: {
          id: "plan-1",
          kind: "planApproval",
          title: "初始化 PM 项目",
          detail: "创建 Executor、Coder、Reviewer 和 WorkflowManager。",
          options: [
            { id: "accept", label: "批准并继续", kind: "allowOnce" },
            { id: "reject", label: "拒绝计划", kind: "reject" },
          ],
        },
      });
      seedTimelineExecution(state.client!, "s1", execution);
    });

    expect(await screen.findByLabelText("Agent 计划确认")).toBeInTheDocument();
    expect(screen.queryByLabelText("任务描述")).not.toBeInTheDocument();
  });
});

function session(id: string, updatedAtMs: number) {
  return {
    id,
    workspaceId: "w1",
    agentId: "genet",
    title: id,
    createdAtMs: 0,
    updatedAtMs,
    archived: false,
    status: "idle" as const,
  };
}
