import { setAgentFixtureState } from "../fixtures/agent-inventory";
import type { FileNode, GitStatus, NativeAction, UpdateComponent, UpdateStatus } from "@genehub/proto";
import type { ProviderInfo } from "@genehub/proto";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { AgentConfigDialog } from "../agents/AgentConfigDialog";
import { ChangesPanel } from "../changes/ChangesPanel";
import { FilesPanel } from "../files/FilesPanel";
import { LogsPanel } from "../logs/LogsPanel";
import { fileViewObjects } from "../protocol/testing/fake-socket";
import type { Client, RtcState } from "../protocol/client";
import { clearSourceScopeCache } from "../protocol/scope-cache";
import { SettingsPanel } from "../settings/SettingsPanel";
import { FileAccessSettings } from "../settings/FileAccessSettings";
import { CHANNEL, type BuildIdentity } from "../channel";
import { PROVIDERS_TARGET, useWorkbench } from "../session/store";
import { UI_SCALE_KEY, useUiScale } from "../theme/scale";
import { browserHost } from "../host";

type ScopeFixture =
  | { type: "file.tree"; payload: { workspaceId: string; path?: string | null; depth?: number } }
  | { type: "git.status"; payload: { workspaceId: string } };
type PanelFixture = NativeAction | { type: "update.check"; payload: UpdateComponent } | { type: "update.download"; payload: null } | { type: "settings" | "hub-status" | "speech.runtime.probe" } | ScopeFixture | { type: "git.diff"; payload: { workspaceId: string; path: string | null } } | { type: "log.tail"; payload: { name: string | null } };
type PanelReply = { type: "ack" } | { type: "hubStatus"; data: import("@genehub/proto").HubStatus } | { type: "update"; data: UpdateStatus } | { type: "speechRuntimeStatus"; data: import("@genehub/proto").SpeechRuntimeStatus } | { type: "settings"; data: import("@genehub/proto").Settings } | { type: "log"; data: import("@genehub/proto").LogTail } | { type: "fileTree"; data: FileNode } | { type: "gitStatus"; data: GitStatus } | { type: "gitDiff"; data: { diff: string } } | { type: "gitCommit"; data: { commit: string } };
type ScopeObjects = ReadonlyMap<string, unknown>;

function scopeRows(reply: PanelReply | undefined): ScopeObjects {
  if (reply?.type === "fileTree") return fileViewObjects(reply.data);
  if (reply?.type === "gitStatus") return new Map([["status", reply.data]]);
  return new Map();
}

/**
 * A daemon that answers from a fixture.
 *
 * The panels are thin; what is worth testing is that they ask for the right
 * thing and put the answer somewhere a person can see it. A stub at the
 * protocol boundary tests exactly that and nothing about React.
 */
function stubDaemon(
  answers: Partial<Record<PanelFixture["type"], (payload: never) => PanelReply | undefined>>,
  beforeDiff?: () => Promise<void>,
  beforeRefresh?: () => Promise<void>,
) {
  const calls: PanelFixture[] = [];
  const observed = new Set<() => void>();
  const settingsListeners = new Set<(data: unknown) => void>();
  const answer = (request: PanelFixture): PanelReply | undefined => {
    const handler = answers[request.type];
    if (handler) return handler((request as { payload?: never }).payload as never);
    return undefined;
  };
  const initialSettings = answer({ type: "settings" });
  let currentSettings = initialSettings?.type === "settings" ? initialSettings.data : undefined;
  const observe = (request: PanelFixture, listener: (reply: PanelReply | undefined) => void) => {
    calls.push(request);
    const publish = () => listener(answer(request));
    observed.add(publish);
    publish();
    return () => { observed.delete(publish); };
  };
  const scopeRequest = (scope: string, query: ScopeFixture["payload"]): ScopeFixture =>
    scope === "file-tree"
      ? { type: "file.tree", payload: query }
      : { type: "git.status", payload: query };
  const client = {
    act: async (name: NativeAction["type"], payload: unknown) => {
      const request = { type: name, payload } as PanelFixture;
      calls.push(request);
      const reply = answer(request);
      if (reply?.type === "settings") {
        currentSettings = reply.data;
        for (const listener of settingsListeners) listener(currentSettings);
      }
      if (request.type === "git.commit" && reply?.type === "gitCommit") {
        for (const publish of observed) publish();
        return reply.data.commit;
      }
      return reply?.type === "update" ? reply.data : null;
    },
    call: async (request: NativeAction) => {
      calls.push(request);
      const result = answer(request);
      if (result?.type === "settings") {
        currentSettings = result.data;
        for (const listener of settingsListeners) listener(currentSettings);
        return { type: "ack" };
      }
      return result;
    },
    stream: ({ method, metadata }: { method: string; metadata: { workspaceId: string; path: string | null } }) => {
      if (method !== "git.diff") throw new Error(`unexpected exchange ${method}`);
      const request = { type: method, payload: metadata } as const;
      calls.push(request);
      const reply = answer(request);
      if (reply?.type !== "gitDiff") throw new Error("git diff fixture missing");
      return {
        finish: async () => {},
        responseHead: Promise.resolve({ status: 200 }),
        async *body() {
          await beforeDiff?.();
          yield new TextEncoder().encode(reply.data.diff);
        },
        reset: () => {},
      };
    },
    readScope: async (scope: string, payload?: ScopeFixture["payload"] | { name: string | null }) => {
      if (scope === "file-tree" || scope === "git-status") {
        if (!payload || !("workspaceId" in payload)) throw new Error("workspace fixture missing");
        const request = scopeRequest(scope, payload);
        calls.push(request);
        return scopeRows(answer(request));
      }
      if (scope === "access") return { platform: "linux", items: [], checkedAt: "2026-11-20T00:00:00Z" };
      if (scope !== "log.tail" && scope !== "settings" && scope !== "hub-status" && scope !== "speech.runtime.probe") throw new Error(`unexpected scope ${scope}`);
      const request = scope === "log.tail"
        ? { type: scope, payload: { name: payload && "name" in payload ? payload.name : null } } as const
        : { type: scope } as const;
      calls.push(request);
      const reply = answer(request);
      if (reply?.type !== "log" && reply?.type !== "settings" && reply?.type !== "hubStatus" && reply?.type !== "speechRuntimeStatus") throw new Error("state fixture missing");
      return reply.data;
    },
    watchScope: (scope: string, options: { query: ScopeFixture["payload"] }) => {
      if (scope === "hub-status") {
        const reply = answer({ type: scope });
        return { snapshot: () => reply?.type === "hubStatus" ? reply.data : undefined, subscribe: () => () => {} };
      }
      if (scope === "settings") {
        return { snapshot: () => currentSettings, subscribe: (listener: (data: unknown) => void) => {
          settingsListeners.add(listener);
          return () => { settingsListeners.delete(listener); };
        } };
      }
      let snapshot: ScopeObjects | undefined;
      return {
        snapshot: () => snapshot,
        subscribe: (listener: (rows: ScopeObjects) => void) => observe(scopeRequest(scope, options.query), reply => {
          if (!reply) return;
          snapshot = scopeRows(reply);
          listener(snapshot);
        }),
        refresh: async () => {
          await beforeRefresh?.();
          for (const publish of observed) publish();
        },
      };
    },
    observeView: () => () => {},
    onPty: () => () => {},
    onNotice: () => () => {},
    onStateChange: () => () => {},
    identity: {
      daemonVersion: "test",
      webProtocol: 3,
      machineId: "m_device",
      machineName: "test",
      fingerprint: "AA-BB",
      transport: "forwarded",
      rtcSupported: false,
    },
  } as unknown as Client;
  return { client, calls };
}

function install(client: Client) {
  setAgentFixtureState({
    client,
    workspaces: [{
      id: "w1",
      name: "demo",
      root: "/tmp/demo",
      isGitRepo: true,
      folders: [{ name: "demo", root: "/tmp/demo", rootHandle: "r_demo" }],
    }],
    sessions: [],
    activeWorkspaceId: "w1",
    activeSessionId: null,
    preferenceEdit: null,
    agents: [],
  });
}

beforeEach(() => {
  useWorkbench.setState({
    preferenceEdit: null,
    previewFloat: null,
  });
});

const PRESETS = [
  { id: "kimi", label: "Kimi", baseUrl: "https://api.moonshot.cn/v1", dialect: "openai" },
  { id: "minimax", label: "MiniMax", baseUrl: "https://api.minimax.io/v1", dialect: "openai" },
  { id: "qwen", label: "千问", baseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1", dialect: "openai" },
  { id: "deepseek", label: "DeepSeek", baseUrl: "https://api.deepseek.com/v1", dialect: "openai" },
  { id: "openai", label: "OpenAI", baseUrl: "https://api.openai.com/v1", dialect: "openai" },
  { id: "anthropic", label: "Anthropic", baseUrl: "https://api.anthropic.com", dialect: "anthropic" },
];

describe("the log panel", () => {
  /// The point of reading logs over the connection: the machine's path is no use
  /// to the phone that is holding the error.
  it("shows what the machine has been saying, from wherever it is being read", async () => {
    const { client, calls } = stubDaemon({
      "log.tail": () => ({
        type: "log",
        data: {
          name: "daemon.log",
          path: "C:\\Users\\me\\AppData\\Roaming\\GeneHub\\logs\\daemon.log",
          text: "WARN claude: Invalid API key · Please run /login",
          files: [
            { name: "daemon.log", bytes: 2048 },
            { name: "startup.log", bytes: 120 },
          ],
        },
      }),
    });
    install(client);

    render(<LogsPanel />);

    await waitFor(() =>
      expect(screen.getByTestId("log-text").textContent).toContain("Invalid API key"),
    );
    expect(calls.some((call) => call.type === "log.tail")).toBe(true);
    // Both files are offered: the daemon's own log, and what it said before it
    // could log anything.
    expect(screen.getByText(/startup\.log/)).toBeTruthy();
  });

  it("asks again for the file it is already showing when refreshed", async () => {
    const { client, calls } = stubDaemon({
      "log.tail": () => ({
        type: "log",
        data: { name: "startup.log", path: "/tmp/logs/startup.log", text: "one", files: [] },
      }),
    });
    install(client);
    render(<LogsPanel />);
    await waitFor(() => expect(screen.getByTestId("log-text").textContent).toContain("one"));

    await userEvent.click(screen.getByTestId("refresh-log"));

    const asked = calls.filter((call) => call.type === "log.tail");
    expect(asked.length).toBe(2);
    expect((asked[1] as { payload: { name: string | null } }).payload.name).toBe("startup.log");
  });

  it("keeps a newer file selection when the previous log arrives late", async () => {
    const { client } = stubDaemon({
      "log.tail": payload => {
        const name = (payload as { name: string | null }).name ?? "daemon.log";
        return { type: "log", data: {
          name, path: name, text: name === "startup.log" ? "Startup output" : "Daemon output",
          files: ["daemon.log", "startup.log"].map(name => ({ name, bytes: 100 })),
        } };
      },
    });
    install(client);
    useWorkbench.setState({ notice: null });
    render(<LogsPanel />);
    await waitFor(() => expect(screen.getByTestId("log-text")).toHaveTextContent("Daemon output"));

    let rejectOld: (cause: Error) => void = () => {};
    const previous = new Promise<never>((_, reject) => { rejectOld = reject; });
    const read = vi.spyOn(client, "readScope").mockImplementationOnce(() => previous);
    await userEvent.click(screen.getByTestId("refresh-log"));
    await userEvent.click(screen.getByRole("button", { name: /startup\.log/ }));
    await waitFor(() => expect(screen.getByTestId("log-text")).toHaveTextContent("Startup output"));
    expect(read).toHaveBeenNthCalledWith(2, "log.tail", { name: "startup.log" });

    await act(async () => rejectOld(new Error("old file read failed")));
    expect(screen.getByTestId("log-text")).toHaveTextContent("Startup output");
    expect(useWorkbench.getState().notice).toBeNull();
  });

  /// Desktop only. In a browser the button would do nothing, and a control that
  /// does nothing is worse than no control.
  it("offers to open the directory only where there is one to open", async () => {
    const { client } = stubDaemon({
      "log.tail": () => ({
        type: "log",
        data: { name: "daemon.log", path: "/tmp/logs/daemon.log", text: "", files: [] },
      }),
    });
    install(client);

    const { unmount } = render(<LogsPanel />);
    expect(screen.queryByText("打开日志目录")).toBeNull();
    unmount();

    render(<LogsPanel onOpenDirectory={() => {}} />);
    expect(screen.getByText("打开日志目录")).toBeTruthy();
  });
});

describe("the files panel", () => {
  it("opens a file in the workbench Preview float", async () => {
    const { client, calls } = stubDaemon({
      "file.tree": () => ({
        type: "fileTree",
        data: {
          name: "demo",
          path: "r_demo",
          isDir: true,
          children: [{ name: "notes.md", path: "r_demo/notes.md", isDir: false }],
        },
      }),
    });
    install(client);

    render(<FilesPanel />);
    const entry = await screen.findByText("notes.md");
    await userEvent.click(entry);
    expect(useWorkbench.getState().previewFloat).toEqual({
      deviceHandle: "m_device",
      workspaceHandle: "w1",
      path: "r_demo/notes.md",
      sessionId: null,
    });
    expect(calls.some((call) => call.type === "file.tree")).toBe(true);
    expect(calls.some((call) => call.type === "file.edit")).toBe(false);
  });

  it("creates copies and deletes paths through the light file manager", async () => {
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    const { client, calls } = stubDaemon({
      "file.tree": ({ path }: ScopeFixture["payload"] & { path?: string }) => path === "r_demo/docs"
        ? { type: "fileTree", data: { name: "docs", path, isDir: true, children: [] } }
        : ({
        type: "fileTree",
        data: {
          name: "demo",
          path: "r_demo",
          isDir: true,
          children: [
            { name: "docs", path: "r_demo/docs", isDir: true, children: [] },
            { name: "notes.md", path: "r_demo/notes.md", isDir: false },
          ],
        },
      }),
      "file.edit": () => ({ type: "ack" }),
    });
    install(client);

    render(<FilesPanel />);
    await screen.findByText("notes.md");

    await userEvent.click(screen.getByRole("button", { name: "新建文件夹" }));
    const input = await screen.findByLabelText("新文件夹名称");
    await userEvent.clear(input);
    await userEvent.type(input, "assets");
    await userEvent.click(screen.getByRole("button", { name: "创建" }));
    await waitFor(() => {
      expect(calls.filter((call) => call.type === "file.edit").find((call) => call.payload.kind === "folder")?.payload).toEqual({
        kind: "folder",
        workspaceId: "w1",
        path: "r_demo/assets",
      });
    });

    await userEvent.click(screen.getByRole("button", { name: "复制" }));
    expect(screen.getByRole("button", { name: "确认复制" })).toBeDisabled();
    await userEvent.click(screen.getByText("notes.md"));
    // Selecting for copy must not open Preview.
    expect(useWorkbench.getState().previewFloat).toBeNull();
    await userEvent.click(screen.getByRole("button", { name: "确认复制" }));
    await userEvent.click(screen.getByText("docs"));
    await userEvent.click(screen.getByRole("button", { name: "粘贴" }));
    await waitFor(() => {
      expect(calls.filter((call) => call.type === "file.edit").find((call) => call.payload.kind === "transfer")?.payload).toEqual({
        kind: "transfer",
        workspaceId: "w1",
        from: "r_demo/notes.md",
        to: "r_demo/docs/notes.md",
        moveSource: false,
      });
    });

    await userEvent.click(screen.getByRole("button", { name: "删除" }));
    await userEvent.click(screen.getByText("notes.md"));
    await userEvent.click(screen.getByRole("button", { name: "确认删除" }));
    await waitFor(() => {
      expect(calls.filter((call) => call.type === "file.edit").find((call) => call.payload.kind === "remove")?.payload).toEqual({
        kind: "remove",
        workspaceId: "w1",
        paths: ["r_demo/notes.md"],
      });
    });
    expect(confirm).toHaveBeenCalled();
    confirm.mockRestore();
  });

  it("does not load file bytes into the workbench store", async () => {
    const { client } = stubDaemon({
      "file.tree": () => ({
        type: "fileTree",
        data: {
          name: "demo",
          path: "r_demo",
          isDir: true,
          children: [{ name: "notes.md", path: "r_demo/notes.md", isDir: false }],
        },
      }),
    });
    install(client);

    render(<FilesPanel />);
    await userEvent.click(await screen.findByText("notes.md"));
    expect(useWorkbench.getState().previewFloat?.path).toBe("r_demo/notes.md");
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("expands a directory in place instead of navigating the whole UI", async () => {
    const opened = vi.spyOn(window, "open").mockImplementation(() => null);
    const { client, calls } = stubDaemon({
      "file.tree": (payload: { path?: string | null }) =>
        payload.path === "r_demo/docs"
          ? {
              type: "fileTree",
              data: {
                name: "docs",
                path: "r_demo/docs",
                isDir: true,
                children: [{ name: "guide.md", path: "r_demo/docs/guide.md", isDir: false }],
              },
            }
          : {
              type: "fileTree",
              data: {
                name: "demo",
                path: "r_demo",
                isDir: true,
                children: [{
                  name: "docs",
                  path: "r_demo/docs",
                  isDir: true,
                }],
              },
            },
    });
    install(client);

    render(<FilesPanel />);
    await userEvent.click(await screen.findByRole("treeitem", { name: /docs/ }));

    expect(await screen.findByText("guide.md")).toBeInTheDocument();
    expect(opened).not.toHaveBeenCalled();
    expect(calls).toContainEqual({
      type: "file.tree",
      payload: { workspaceId: "w1", path: "r_demo/docs", depth: 1 },
    });
    expect(screen.getByText(/单个预览上限 64 MiB/)).toBeInTheDocument();
  });

  it("keeps cut paths bound to their original workspace", async () => {
    const { client, calls } = stubDaemon({
      "file.tree": () => ({
        type: "fileTree",
        data: {
          name: "demo", path: "r_demo", isDir: true,
          children: [{ name: "notes.md", path: "r_demo/notes.md", isDir: false }],
        },
      }),
    });
    install(client);
    const { rerender } = render(<FilesPanel workspaceId="w1" />);
    await screen.findByText("notes.md");
    await userEvent.click(screen.getByRole("button", { name: "剪切" }));
    await userEvent.click(screen.getByText("notes.md"));
    await userEvent.click(screen.getByRole("button", { name: "确认剪切" }));
    expect(screen.getByRole("button", { name: "粘贴" })).toBeEnabled();

    rerender(<FilesPanel workspaceId="w2" />);
    await screen.findByText("notes.md");
    expect(screen.getByRole("button", { name: "粘贴" })).toBeDisabled();
    expect(calls.some(call => call.type === "file.edit")).toBe(false);
  });

  it("keeps a retired file tree refresh error out of the current project", async () => {
    const { client } = stubDaemon({
      "file.tree": ({ workspaceId }: Extract<ScopeFixture, { type: "file.tree" }>["payload"]) => ({
        type: "fileTree", data: {
          name: workspaceId, path: "r_demo", isDir: true,
          children: [{ name: workspaceId + ".md", path: "r_demo/" + workspaceId + ".md", isDir: false }],
        },
      }),
    });
    let failRefresh!: (error: Error) => void;
    const refresh = vi.fn(() => new Promise<void>((_, reject) => { failRefresh = reject; }));
    const watch = client.watchScope.bind(client);
    client.watchScope = (scope, options) => {
      const handle = watch(scope, options);
      return scope === "file-tree" && (options?.query as { workspaceId?: string })?.workspaceId === "w1"
        ? { ...handle, refresh } : handle;
    };
    install(client);

    const { rerender } = render(<FilesPanel workspaceId="w1" />);
    await screen.findByText("w1.md");
    await userEvent.click(screen.getByRole("button", { name: "刷新" }));
    expect(refresh).toHaveBeenCalledOnce();
    rerender(<FilesPanel workspaceId="w2" />);
    await screen.findByText("w2.md");

    await act(async () => failRefresh(new Error("old project refresh failed")));
    expect(screen.queryByText(/old project refresh failed/)).toBeNull();
    expect(screen.getByRole("button", { name: "刷新" })).toBeEnabled();
  });

  it("keeps a retired file write error out of the current project", async () => {
    const { client } = stubDaemon({
      "file.tree": ({ workspaceId }: Extract<ScopeFixture, { type: "file.tree" }>["payload"]) => ({
        type: "fileTree", data: {
          name: workspaceId, path: "r_demo", isDir: true,
          children: [{ name: workspaceId + ".md", path: "r_demo/" + workspaceId + ".md", isDir: false }],
        },
      }),
    });
    let failWrite!: (error: Error) => void;
    const write = vi.spyOn(client, "act").mockImplementationOnce(() =>
      new Promise<never>((_, reject) => { failWrite = reject; }));
    install(client);

    const { rerender } = render(<FilesPanel workspaceId="w1" />);
    await screen.findByText("w1.md");
    await userEvent.click(screen.getByRole("button", { name: "新建文件夹" }));
    await userEvent.click(screen.getByRole("button", { name: "创建" }));
    expect(write).toHaveBeenCalledWith("file.edit", expect.objectContaining({ workspaceId: "w1" }));
    rerender(<FilesPanel workspaceId="w2" />);
    await screen.findByText("w2.md");

    await act(async () => failWrite(new Error("old project write failed")));
    expect(screen.queryByText(/old project write failed/)).toBeNull();
    expect(screen.getByText("w2.md")).toBeInTheDocument();
  });

  it("refreshes the root without requiring a page reload", async () => {
    let roots = 0;
    const { client, calls } = stubDaemon({
      "file.tree": () => {
        roots += 1;
        return {
          type: "fileTree",
          data: {
            name: "demo",
            path: "r_demo",
            isDir: true,
            children: [
              { name: roots === 1 ? "before.md" : "after.md", path: roots === 1 ? "r_demo/before.md" : "r_demo/after.md", isDir: false },
            ],
          },
        };
      },
    });
    install(client);

    render(<FilesPanel />);
    expect(await screen.findByText("before.md")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "刷新" }));

    expect(await screen.findByText("after.md")).toBeInTheDocument();
    expect(screen.queryByText("before.md")).toBeNull();
    expect(roots).toBe(2);
    expect(calls.filter(call => call.type === "file.tree")).toHaveLength(1);
  });
});

describe("the changes panel", () => {
  it("reports an invalid status view and recovers on refresh", async () => {
    let valid = false;
    const { client, calls } = stubDaemon({
      "git.status": () => valid
        ? { type: "gitStatus", data: { branch: "main", clean: true, changes: [] } }
        : { type: "ack" },
    }, undefined, async () => { valid = true; });
    install(client);

    render(<ChangesPanel />);
    expect(await screen.findByRole("alert")).toHaveTextContent("git status scope result missing");
    await userEvent.click(screen.getByRole("button", { name: "刷新" }));
    expect(await screen.findByText("工作区干净")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(calls.filter(call => call.type === "git.status")).toHaveLength(1);
  });

  it("shows a file's diff when it is picked", async () => {
    const { client } = stubDaemon({
      "git.status": () => ({
        type: "gitStatus",
        data: {
          branch: "main",
          clean: false,
          changes: [{ path: "src/main.rs", kind: "modified", staged: false }],
        },
      }),
      "git.diff": () => ({ type: "gitDiff", data: { diff: "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old\n+new" } }),
    });
    install(client);

    render(<ChangesPanel />);
    await userEvent.click(await screen.findByText("src/main.rs"));

    const diff = await screen.findByTestId("diff");
    expect(diff.tagName).toBe("PRE");
    expect(within(diff).getByText("--- a/src/main.rs")).toHaveClass("text-muted");
    expect(within(diff).getByText("+++ b/src/main.rs")).toHaveClass("text-muted");
    expect(within(diff).getByText("@@ -1 +1 @@")).toHaveClass("text-accent");
    expect(within(diff).getByText("-old")).toHaveClass("text-danger");
    expect(within(diff).getByText("+new")).toHaveClass("text-ok");
  });

  it("discards a delayed diff after leaving and returning to a workspace", async () => {
    let release!: () => void;
    const response = new Promise<void>(resolve => { release = resolve; });
    const delayed = vi.fn(() => response);
    const { client } = stubDaemon({
      "git.status": () => ({
        type: "gitStatus",
        data: {
          branch: "main",
          clean: false,
          changes: [{ path: "src/main.rs", kind: "modified", staged: false }],
        },
      }),
      "git.diff": () => ({ type: "gitDiff", data: { diff: "@@ -1 +1 @@\n-old\n+new" } }),
    }, delayed);
    install(client);

    const { rerender } = render(<ChangesPanel workspaceId="w1" />);
    await userEvent.click(await screen.findByText("src/main.rs"));
    await waitFor(() => expect(delayed).toHaveBeenCalledOnce());
    rerender(<ChangesPanel workspaceId="w2" />);
    rerender(<ChangesPanel workspaceId="w1" />);
    await act(async () => { release(); await response; });

    expect(screen.queryByTestId("diff")).toBeNull();
  });

  it("reports refresh failures only for the visit that requested them", async () => {
    let rejectRetired!: (error: Error) => void;
    const refresh = vi.fn()
      .mockImplementationOnce(() => new Promise<void>((_, reject) => { rejectRetired = reject; }))
      .mockRejectedValueOnce(new Error("current Git refresh failed"));
    const { client } = stubDaemon({}, undefined, refresh);
    install(client);

    const { rerender } = render(<ChangesPanel workspaceId="w1" />);
    await userEvent.click(screen.getByRole("button", { name: "刷新" }));
    expect(refresh).toHaveBeenCalledOnce();
    rerender(<ChangesPanel workspaceId="w2" />);
    rerender(<ChangesPanel workspaceId="w1" />);
    await act(async () => { rejectRetired(new Error("retired Git refresh failed")); });
    expect(screen.queryByText(/retired Git refresh failed/)).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "刷新" }));
    expect(await screen.findByText(/current Git refresh failed/)).toBeInTheDocument();
  });

  it("refuses to commit without a message", async () => {
    const { client } = stubDaemon({
      "git.status": () => ({
        type: "gitStatus",
        data: {
          branch: "main",
          clean: false,
          changes: [{ path: "src/main.rs", kind: "modified", staged: false }],
        },
      }),
    });
    install(client);

    render(<ChangesPanel />);
    await screen.findByText("src/main.rs");
    expect(screen.getByRole("button", { name: "提交全部改动" })).toBeDisabled();

    await userEvent.type(screen.getByLabelText("提交说明"), "修好了那个 bug");
    expect(screen.getByRole("button", { name: "提交全部改动" })).toBeEnabled();
  });

  it("shows committed status from the existing subscription", async () => {
    let clean = false;
    const { client, calls } = stubDaemon({
      "git.status": () => ({
        type: "gitStatus",
        data: {
          branch: "main",
          clean,
          changes: clean ? [] : [{ path: "src/main.rs", kind: "modified", staged: false }],
        },
      }),
      "git.commit": () => {
        clean = true;
        return { type: "gitCommit", data: { commit: "abc1234" } };
      },
    });
    install(client);

    render(<ChangesPanel />);
    await screen.findByText("src/main.rs");
    await userEvent.type(screen.getByLabelText("提交说明"), "修好了那个 bug");
    await userEvent.click(screen.getByRole("button", { name: "提交全部改动" }));

    await screen.findByText("工作区干净");
    expect(calls.filter((call) => call.type === "git.status")).toHaveLength(1);
  });
});

/** A provider row as the daemon reports it, with only the parts a test cares about. */
function provider(over: Partial<ProviderInfo> & { id: string }): ProviderInfo {
  return {
    hasApiKey: false,
    label: over.id === "deepseek" ? "DeepSeek" : over.id === "openai" ? "OpenAI" : over.id,
    dialect: "openai",
    custom: false,
    models: [],
    ...over,
  };
}

/** The model providers live in a window of the one 模型与 Agent dialog. */
function renderKeys() {
  useWorkbench.getState().openAgentConfig(PROVIDERS_TARGET);
  render(<AgentConfigDialog />);
}

it("only reports a file policy write failure in the visit that issued it", async () => {
  let rejectRetired!: (error: Error) => void;
  const save = vi.fn()
    .mockImplementationOnce(() => new Promise<never>((_, reject) => { rejectRetired = reject; }))
    .mockRejectedValueOnce(new Error("current file policy write failed"));
  const source = (revision: string) => {
    const policy = { revision, directories: [], additionalDirectories: ["/workspace"] };
    return {
      act: save,
      watchScope: () => ({
        snapshot: () => policy, subscribe: () => () => {}, refresh: async () => {},
      }),
    } as unknown as Client;
  };
  const first = source("a"), second = source("b");
  const { rerender } = render(<FileAccessSettings client={first} />);
  await userEvent.click(screen.getByRole("button", { name: "保存目录配置" }));
  expect(save).toHaveBeenCalledWith("fileAccess.configure", {
    expectedRevision: "a", additionalDirectories: ["/workspace"],
  });
  rerender(<FileAccessSettings client={second} />);
  rerender(<FileAccessSettings client={first} />);
  await act(async () => rejectRetired(new Error("retired file policy write failed")));
  expect(screen.queryByRole("alert")).toBeNull();

  await userEvent.click(screen.getByRole("button", { name: "保存目录配置" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("current file policy write failed");
});

describe("the settings panel", () => {
  it("sends a key without ever showing one back", async () => {
    const { client, calls } = stubDaemon({
      "settings": () => ({
        type: "settings",
        data: { lanEnabled: false, presets: PRESETS, providers: [provider({ id: "deepseek", hasApiKey: true })] },
      }),
      "settings.provider": () => {
        return {
          type: "settings",
          data: {
            lanEnabled: false,
            presets: PRESETS,
            providers: [
              provider({
                id: "deepseek",
                hasApiKey: true,
                baseUrl: "https://api.deepseek.com/v1",
                models: ["deepseek-chat", "deepseek-v4-flash"],
              }),
            ],
          },
        };
      },
      "agent.refresh": () => ({ type: "ack" }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    install(client);

    renderKeys();
    const field = await screen.findByLabelText("DeepSeek API Key");
    expect(field).toHaveAttribute("type", "password");

    await userEvent.type(field, "sk-secret");
    await userEvent.click(screen.getByTestId("save-deepseek"));

    await waitFor(() => {
      const sent = calls.find((call) => call.type === "settings.provider");
      expect(sent?.payload).toMatchObject({ providerId: "deepseek", apiKey: "sk-secret" });
    });
    // The field empties and the placeholder becomes the only trace of the key.
    await waitFor(() => expect(field).toHaveValue(""));
    expect(field).toHaveAttribute("placeholder", "已配置，输入新值可替换");
  });

  /**
   * The answer to "配好 key 之后模型列表应该自动刷出来". The list comes from the
   * provider, so the page has to show what came back — otherwise saving a key
   * looks like it did nothing until you go hunting in the composer.
   */
  it("shows the models the provider reported, right where the key was typed", async () => {
    const { client } = stubDaemon({
      "settings": () => ({
        type: "settings",
        data: {
          lanEnabled: false,
          presets: PRESETS,
          providers: [
            provider({
              id: "deepseek",
              hasApiKey: true,
              baseUrl: "https://api.deepseek.com/v1",
              models: ["deepseek-chat", "deepseek-v4-flash"],
            }),
          ],
        },
      }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    install(client);

    renderKeys();
    expect(await screen.findByText(/2 个模型可选/)).toHaveTextContent("deepseek-v4-flash");
    // And where the key is going, which is the part that was wrong: a DeepSeek
    // key with an empty address used to be sent to OpenAI.
    expect(screen.getByLabelText("DeepSeek 接口地址")).toHaveAttribute(
      "placeholder",
      "https://api.deepseek.com/v1",
    );
  });

  /**
   * A rejected key is the most ordinary way for this to stop working, and from
   * the outside it looks identical to a broken app: an empty picker and nothing
   * said. The provider's own words go on screen.
   */
  it("repeats the provider's complaint instead of leaving the list mysteriously empty", async () => {
    const { client } = stubDaemon({
      "settings": () => ({
        type: "settings",
        data: {
          lanEnabled: false,
          presets: PRESETS,
          providers: [
            provider({
              id: "deepseek",
              hasApiKey: true,
              baseUrl: "https://api.deepseek.com/v1",
              problem: "deepseek 返回 401 Unauthorized：Authentication Fails",
            }),
          ],
        },
      }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    install(client);

    renderKeys();
    expect(await screen.findByRole("alert")).toHaveTextContent("401");
  });

  /** Somewhere else to send requests, with an address that is not optional. */
  it("takes a provider of the user's own, address and all", async () => {
    const { client, calls } = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "settings.provider": () => ({
        type: "settings",
        data: {
          lanEnabled: false,
          presets: PRESETS,
          providers: [provider({ id: "kimi", label: "Kimi", hasApiKey: true, custom: true })],
        },
      }),
      "agent.refresh": () => ({ type: "ack" }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    install(client);

    renderKeys();
    // Nothing is set up yet, so the form is the page.
    const add = screen.getByTestId("add-provider");
    await userEvent.type(screen.getByLabelText("provider id"), "kimi");
    // Nowhere to send it yet, so there is nothing to save.
    expect(add).toBeDisabled();

    await userEvent.type(screen.getByLabelText("provider 接口地址"), "https://api.moonshot.cn/v1");
    await userEvent.type(screen.getByLabelText("provider API Key"), "sk-kimi");
    await userEvent.click(add);

    await waitFor(() => {
      const sent = calls.find((call) => call.type === "settings.provider");
      expect(sent?.payload).toMatchObject({
        providerId: "kimi",
        baseUrl: "https://api.moonshot.cn/v1",
        apiKey: "sk-kimi",
        dialect: "openai",
      });
    });
  });

  it("shows the fingerprint of the machine that answered", async () => {
    const { client } = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    (client as { identity?: unknown }).identity = {
      machineId: "m_1",
      fingerprint: "AAAA-BBBB-CCCC-DDDD",
      daemonVersion: "0.1.0",
      webProtocol: 1,
      transport: "loopback",
    };
    install(client);

    render(<SettingsPanel host={browserHost()} />);
    expect(await screen.findByTestId("fingerprint")).toHaveTextContent("AAAA-BBBB-CCCC-DDDD");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  /**
   * The whole point of the fingerprint: where the shell knows what it should
   * be, a different answer means the connection is not going where it claims.
   */
  it("warns when the connection's fingerprint is not the one this machine has", async () => {
    const { client } = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    (client as { identity?: unknown }).identity = {
      machineId: "m_1",
      fingerprint: "AAAA-BBBB-CCCC-DDDD",
      daemonVersion: "0.1.0",
      webProtocol: 1,
      transport: "loopback",
    };
    install(client);

    render(
      <SettingsPanel
        host={browserHost()}
        endpoint={{ url: "ws://127.0.0.1:1/ws", via: "loopback", label: "本机", fingerprint: "EEEE-FFFF" }}
      />,
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("EEEE-FFFF");
  });

  it("tracks RTC readiness and fallback on the current connection only", () => {
    const { client } = stubDaemon({});
    const { client: next } = stubDaemon({});
    let notify: () => void = () => {};
    const unsubscribe = vi.fn();
    Object.assign(client, {
      rtcState: "connecting",
      onRtcStateChange(listener: () => void) {
        notify = listener;
        return unsubscribe;
      },
    });
    Object.assign(next, { rtcState: "unavailable" });
    const publish = (rtcState: RtcState) => act(() => {
      Object.assign(client, { rtcState });
      notify();
    });
    install(client);

    render(<SettingsPanel host={browserHost()} />);
    const status = screen.getByTestId("rtc-status");
    expect(status).toHaveTextContent("正在建立 RTC");
    publish("connected");
    expect(status).toHaveTextContent("RTC 已直连");
    publish("standby");
    expect(status).toHaveTextContent("等待可升级的远程连接");
    act(() => install(next));
    expect(unsubscribe).toHaveBeenCalledOnce();
    publish("connected");
    expect(status).toHaveTextContent("当前客户端或 daemon 不支持 RTC");
  });

  it("shows the RTC failure phase instead of a single 直连失败 sentence", async () => {
    const { client } = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    Object.assign(client, {
      rtcState: "failed",
      rtcFailure: {
        phase: "channel",
        message: "RTC DataChannel did not open",
        durationMs: 1840,
      },
      onRtcStateChange: () => () => {},
    });
    install(client);

    render(<SettingsPanel host={browserHost()} />);
    expect(await screen.findByTestId("rtc-status")).toHaveTextContent("打开通道");
    expect(screen.getByTestId("rtc-status")).toHaveTextContent("RTC DataChannel did not open");
    expect(screen.getByTestId("rtc-status")).toHaveTextContent("1840ms");
  });

  it("shows saved providers through the settings subscription", async () => {
    const { client, calls } = stubDaemon({
      "settings": () => ({
        type: "settings",
        data: { lanEnabled: false, presets: PRESETS, providers: [] },
      }),
      "settings.provider": () => ({
        type: "settings",
        data: { lanEnabled: false, presets: PRESETS, providers: [provider({ id: "openai", hasApiKey: true })] },
      }),
      "agent.refresh": () => ({ type: "ack" }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    install(client);

    renderKeys();
    await userEvent.click(await screen.findByRole("radio", { name: "OpenAI" }));
    await userEvent.type(screen.getByLabelText("provider API Key"), "sk-1");
    const before = calls.filter((call) => call.type === "agent.refresh").length;
    await userEvent.click(screen.getByTestId("add-provider"));
    await waitFor(() => {
      expect(client.watchScope("settings").snapshot()?.providers.some(provider => provider.id === "openai" && provider.hasApiKey)).toBe(true);
      expect(calls.filter((call) => call.type === "agent.refresh")).toHaveLength(before);
    });
  });
});

describe("speech settings", () => {
  it("configures project context, labels an explicit mock, and probes the runtime", async () => {
    let correctionWorkspaces: string[] = [];
    const speech = () => ({
      runtime: {
        id: "qwen3-asr",
        model: "Qwen3-ASR-1.7B",
        label: "Qwen3-ASR 1.7B",
        implementation: "mock",
      },
      stubEnabled: false,
      contextEnabled: true,
      pinnedTerms: [] as string[],
      languageHints: ["zh"],
      correctionWorkspaces,
    });
    const { client, calls } = stubDaemon({
      "settings": () => ({
        type: "settings",
        data: { lanEnabled: false, presets: PRESETS, providers: [], speech: speech() },
      }),
      "speech.settings.setQwen3": () => {
        correctionWorkspaces = ["w1"];
        return {
          type: "settings",
          data: { lanEnabled: false, presets: PRESETS, providers: [], speech: speech() },
        };
      },
      "speech.runtime.probe": () => ({ type: "speechRuntimeStatus", data: { state: "ready" } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    (client.identity as { features?: string[] }).features = ["speech.transcribe.v2"];
    install(client);

    render(<SettingsPanel host={browserHost()} />);
    expect(await screen.findByText("Qwen3-ASR-1.7B")).toBeInTheDocument();
    expect(screen.getByText(/开发 Mock 已启用/)).toBeInTheDocument();
    expect(screen.getByRole("switch", { name: "语音协议 Stub" })).not.toBeChecked();
    expect(screen.queryByRole("combobox", { name: /模型/ })).not.toBeInTheDocument();

    await userEvent.type(screen.getByLabelText("固定专业术语"), "GeneHub\nPipeSpace");
    await userEvent.clear(screen.getByLabelText("语音语言提示"));
    await userEvent.type(screen.getByLabelText("语音语言提示"), "zh, en");
    await userEvent.click(screen.getByRole("switch", { name: "语音协议 Stub" }));
    await userEvent.click(screen.getByText("为当前工作区沉淀我主动选择的候选"));
    await userEvent.click(screen.getByTestId("save-speech-qwen3"));

    await waitFor(() => {
      const sent = calls.find((call) => call.type === "speech.settings.setQwen3");
      expect(sent?.payload).toMatchObject({
        stubEnabled: true,
        pinnedTerms: ["GeneHub", "PipeSpace"],
        languageHints: ["zh", "en"],
        collectCorrections: true,
        workspaceId: "w1",
      });
    });

    await userEvent.click(screen.getByTestId("probe-speech-qwen3"));
    expect(await screen.findByText("语音 runtime 就绪")).toBeInTheDocument();
  });
});

describe("the version section", () => {
  // The prefix is the tree's channel, not a pinned one: the tree stamps
  // `local`, a release build stamps its own, and either is correct.
  const PREFIX: Record<BuildIdentity, string> = {
    local: "",
    dev: "开发版 ",
    beta: "Beta版 ",
    stable: "正式版 ",
  };
  const shownVersion = `${PREFIX[CHANNEL]}0.1.17`;

  /** A shell that knows its own build, the way the desktop one does. */
  function desktopish(version: string, opened: string[] = []) {
    return {
      ...browserHost(),
      appVersion: async () => version,
      openExternal: (url: string) => opened.push(url),
    };
  }

  function connected(answers: Parameters<typeof stubDaemon>[0]) {
    const stub = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      ...answers,
    });
    (stub.client as { identity?: unknown }).identity = {
      machineId: "m_1",
      fingerprint: "AAAA-BBBB-CCCC-DDDD",
      daemonVersion: "0.1.17",
      webProtocol: 1,
      transport: "loopback",
    };
    install(stub.client);
    return stub;
  }

  /**
   * The version has to be readable without pressing anything: "which build is
   * this" is the first question of every bug report, and for seventeen releases
   * the answer on screen was 0.1.0 on every machine.
   */
  it("says which build this is before anyone asks it anything", async () => {
    const { client, calls } = connected({});
    void client;

    render(<SettingsPanel host={desktopish("0.1.17")} />);

    expect(await screen.findByTestId("app-version")).toHaveTextContent(shownVersion);
    expect(screen.getByTestId("daemon-version")).toHaveTextContent(
      `daemon ${shownVersion}`,
    );
    // The page is a third artefact, deployed on its own schedule, and the two
    // numbers above say nothing about it. An hour went once on a phone that was
    // three releases behind while the screen said "daemon 0.1.21" and looked
    // right. Only that a build is named — the name itself is a bundle-time
    // stamp, which is not this file's to predict.
    expect(screen.getByTestId("page-build")).toHaveTextContent(/GeneHub Web/);
    // Nothing is asked until the button is pressed. An outbound call on mount is
    // the thing this design is avoiding.
    expect(calls.some((call) => call.type === "update.check")).toBe(false);
  });

  it("ignores executable URLs and only applies a signed guest update after confirm", async () => {
    const opened: string[] = [];
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    const { calls } = connected({
      "update.check": component => component === "daemon" ? ({
        type: "update",
        data: {
          current: "0.1.17",
          latest: "0.1.18",
          newer: true,
          url: "https://example.test/releases/tag/v0.1.18",
          downloadUrl: "https://example.test/GeneHub-setup.exe",
        },
      }) : undefined,
      "update.download": () => ({ type: "ack" }),
    });

    render(<SettingsPanel host={desktopish("0.1.17", opened)} />);
    await userEvent.click(await screen.findByTestId("check-update"));

    expect(await screen.findByText(/有签名更新 0\.1\.18/)).toBeTruthy();
    expect(screen.getByTestId("manual-update-note")).toHaveTextContent("自动下载和安装暂未启用");
    expect(screen.queryByTestId("download-update")).toBeNull();
    expect(calls.some((call) => call.type === "update.download")).toBe(false);
    expect(opened).toEqual([]);

    await userEvent.click(screen.getByTestId("apply-guest-update"));
    expect(confirm).toHaveBeenCalledWith("将断开会话并结束后台进程，确认更新？");
    expect(calls.some((call) => call.type === "update.download")).toBe(true);

    await userEvent.click(screen.getByTestId("manual-update-link"));
    expect(opened).toEqual(["https://github.com/aikenc/genethub/releases"]);
    confirm.mockRestore();
  });

  it("shares an ongoing update check and drops its receipt when the source resets", async () => {
    const { client, calls } = connected({
      "update.check": component => component === "daemon" ? {
        type: "update", data: { current: "0.1.17", latest: "0.1.17", newer: false },
      } : undefined,
    });
    let rejectOld: (cause: Error) => void = () => {};
    const previous = new Promise<never>((_, reject) => { rejectOld = reject; });
    const realAct = client.act.bind(client);
    const actions = vi.spyOn(client, "act").mockImplementation((name, args) =>
      name === "update.check" && args === "app" ? previous : realAct(name, args));
    render(<SettingsPanel host={desktopish("0.1.17")} />);

    await userEvent.click(screen.getByTestId("check-update"));
    expect(await screen.findByText("daemon 已经是最新的了。")).toBeTruthy();
    expect(screen.getByTestId("check-update")).toBeDisabled();
    await useWorkbench.getState().checkUpdates();
    expect(actions.mock.calls.filter(([name]) => name === "update.check")).toHaveLength(2);

    act(() => clearSourceScopeCache(client));
    expect(screen.queryByText("daemon 已经是最新的了。")).toBeNull();
    actions.mockRestore();
    await userEvent.click(screen.getByTestId("check-update"));
    expect(await screen.findByText("daemon 已经是最新的了。")).toBeTruthy();
    expect(calls.filter(call => call.type === "update.check")).toHaveLength(3);
    await act(async () => rejectOld(new Error("obsolete update result")));
    expect(useWorkbench.getState().notice).toBeNull();
    expect(screen.getByTestId("check-update")).toBeEnabled();
  });

  it("allows a new update check after the previous check finishes off screen", async () => {
    const { client } = connected({
      "update.check": () => ({
        type: "update", data: { current: "0.1.17", latest: "0.1.17", newer: false },
      }),
    });
    let rejectApp!: (error: Error) => void;
    const pending = new Promise<never>((_, reject) => { rejectApp = reject; });
    const realAct = client.act.bind(client);
    const actions = vi.spyOn(client, "act").mockImplementation((name, args) =>
      name === "update.check" && args === "app" ? pending : realAct(name, args));
    render(<SettingsPanel host={desktopish("0.1.17")} />);

    await userEvent.click(screen.getByTestId("check-update"));
    expect(await screen.findByText("daemon 已经是最新的了。")).toBeTruthy();
    act(() => useWorkbench.setState({ client: null }));
    await act(async () => rejectApp(new Error("inactive machine update failed")));
    act(() => useWorkbench.setState({ client }));

    expect(useWorkbench.getState().notice).toBeNull();
    expect(screen.getByTestId("check-update")).toBeEnabled();
    actions.mockRestore();
  });

  it("does not apply a signed guest update when the confirm is cancelled", async () => {
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    const { calls } = connected({
      "update.check": component => component === "daemon" ? ({
        type: "update",
        data: { current: "0.1.17", latest: "0.1.18", newer: true },
      }) : undefined,
    });

    render(<SettingsPanel host={desktopish("0.1.17")} />);
    await userEvent.click(await screen.findByTestId("check-update"));
    await userEvent.click(await screen.findByTestId("apply-guest-update"));

    expect(confirm).toHaveBeenCalled();
    expect(calls.some((call) => call.type === "update.download")).toBe(false);
    confirm.mockRestore();
  });

  /// The one answer worth refusing to give: reaching nothing is not the same
  /// sentence as being up to date, and only one of the two is true.
  it("does not report being up to date when it reached nothing", async () => {
    connected({
      "update.check": component => component === "daemon" ? ({
        type: "update",
        data: {
          current: "0.1.17",
          newer: false,
          problem: "asking where the newest version is: dns error",
        },
      }) : undefined,
    });

    render(<SettingsPanel host={desktopish("0.1.17")} />);
    await userEvent.click(await screen.findByTestId("check-update"));

    expect(await screen.findByRole("alert")).toHaveTextContent("dns error");
    expect(screen.queryByText("已经是最新的了。")).toBeNull();
  });

  it("says so when there is nothing to do", async () => {
    connected({
      "update.check": component => component === "daemon" ? ({
        type: "update",
        data: { current: "0.1.17", latest: "0.1.17", newer: false },
      }) : undefined,
    });

    render(<SettingsPanel host={desktopish("0.1.17")} />);
    await userEvent.click(await screen.findByTestId("check-update"));

    expect(await screen.findByText("daemon 已经是最新的了。")).toBeTruthy();
  });

  /**
   * What every build from source looks like: the tree carries 0.0.0 and only the
   * release workflow stamps a real number in (`scripts/stamp-version.mjs`). Printing
   * "0.0.0" would read as a release, and telling that person to go and install an
   * installer would be telling them to replace their own tree with an older one.
   */
  it("calls an unreleased build what it is, and does not tell it to upgrade", async () => {
    const stub = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
      "update.check": component => component === "daemon" ? ({
        type: "update",
        data: { current: "0.0.0", latest: "0.1.18", newer: false },
      }) : undefined,
    });
    (stub.client as { identity?: unknown }).identity = {
      machineId: "m_1",
      fingerprint: "AAAA-BBBB-CCCC-DDDD",
      daemonVersion: "0.0.0",
      webProtocol: 1,
      transport: "loopback",
    };
    install(stub.client);

    render(<SettingsPanel host={desktopish("0.0.0")} />);

    expect(await screen.findByTestId("app-version")).toHaveTextContent("应用 开发版");
    expect(screen.getByTestId("daemon-version")).toHaveTextContent("daemon 开发版");

    await userEvent.click(screen.getByTestId("check-update"));
    expect(await screen.findByText(/开发版，不跟发布版本比较/)).toBeTruthy();
    expect(screen.queryByText(/有新版本/)).toBeNull();
    expect(screen.queryByText("已经是最新的了。")).toBeNull();
  });

  it("does not treat a local source build as a named Dev slot", async () => {
    vi.stubEnv("VITE_GENEHUB_DEV_NAME", "dev-ui");
    const stub = stubDaemon({
      "settings": () => ({ type: "settings", data: { lanEnabled: false, presets: PRESETS, providers: [] } }),
      "hub-status": () => ({ type: "hubStatus", data: { state: "unpaired" } }),
    });
    (stub.client as { identity?: unknown }).identity = {
      machineId: "m_1",
      fingerprint: "AAAA-BBBB-CCCC-DDDD",
      daemonVersion: "0.0.0",
      webProtocol: 1,
      transport: "loopback",
    };
    install(stub.client);

    render(<SettingsPanel host={desktopish("0.0.0")} />);

    // The tree stamps `local`. The isolated-branch suffix is only for a
    // stamped `dev` build (`CHANNEL === "dev"`); leaking it here would make
    // every source checkout look like a named Dev slot.
    expect(await screen.findByTestId("app-version")).toHaveTextContent("应用 开发版");
    expect(screen.getByTestId("daemon-version")).toHaveTextContent("daemon 开发版");
    expect(screen.queryByText(/dev-ui/)).toBeNull();
    vi.unstubAllEnvs();
  });

  /**
   * The failure `installer.nsh` was written for, seen from the other end: an
   * installer that could not replace the daemon leaves the two halves on
   * different versions, and the app looks fine while being wrong.
   */
  it("points out that the two halves are on different versions", async () => {
    connected({});

    render(
      <SettingsPanel
        host={desktopish("0.1.18")}
        endpoint={{ url: "ws://127.0.0.1:1/ws", via: "loopback", label: "本机" }}
      />,
    );

    expect(await screen.findByText(/Live 更新后可以保持旧 App/)).toBeInTheDocument();
    expect(screen.queryByText(/只装了一半/)).toBeNull();
  });

  it("asks the daemon about both updates when controlling a remote machine", async () => {
    const opened: string[] = [];
    const { calls } = connected({
      "update.check": (component) => ({
        type: "update",
        data: component === "app"
          ? { current: "0.1.16", latest: "0.1.18", newer: true, url: "https://example.test/releases/tag/v0.1.18" }
          : { current: "0.1.18", latest: "0.1.18", newer: false },
      }),
    });

    render(
      <SettingsPanel
        host={desktopish("0.1.16", opened)}
        endpoint={{ url: "wss://example.test/fabric/v2?ticket=test", via: "relay", label: "服务器" }}
      />,
    );
    await userEvent.click(await screen.findByTestId("check-update"));

    // The App answer comes from the daemon too: the shell stays thin and never
    // checks itself, so what is reported is the remote machine's own build.
    expect(calls.some((call) => call.type === "update.check" && call.payload === "app")).toBe(true);
    expect(await screen.findByText(/远程应用有新版本 0\.1\.18/)).toBeTruthy();
    expect(screen.getByText("daemon 已经是最新的了。")).toBeTruthy();
    expect(screen.getByTestId("remote-version-note")).toHaveTextContent("分别更新");
    expect(screen.getByTestId("manual-update-note")).toHaveTextContent("SHA256SUMS");
    expect(screen.queryByTestId("apply-guest-update")).toBeNull();
    expect(screen.queryByTestId("install-update")).toBeNull();
    expect(calls.some(call => call.type === "update.download")).toBe(false);
    expect(screen.queryByText(/只装了一半/)).toBeNull();

    await userEvent.click(screen.getByTestId("manual-update-link"));
    expect(opened).toEqual(["https://github.com/aikenc/genethub/releases"]);
  });

  /// A browser is not a build of anything, so there is no second number to print.
  it("prints one version in a browser, not an empty label", async () => {
    connected({});

    render(<SettingsPanel host={browserHost()} />);

    expect(await screen.findByTestId("daemon-version")).toHaveTextContent(
      `daemon ${shownVersion}`,
    );
    expect(screen.getByTestId("browser-no-app")).toHaveTextContent("浏览器（无安装包版本）");
    expect(screen.queryByTestId("app-version")).toBeNull();
  });
});

describe("appearance on this client", () => {
  beforeEach(() => {
    localStorage.clear();
    delete document.documentElement.dataset.uiScale;
    useUiScale.setState({ scale: "medium" });
  });

  it("offers three UI sizes and keeps medium as the current size", async () => {
    render(<SettingsPanel host={browserHost()} />);

    expect(screen.getByRole("radiogroup", { name: "界面大小" })).toBeInTheDocument();
    expect(screen.getByTestId("ui-scale-medium")).toHaveAttribute("aria-checked", "true");

    await userEvent.click(screen.getByTestId("ui-scale-large"));

    expect(localStorage.getItem(UI_SCALE_KEY)).toBe("large");
    expect(document.documentElement.dataset.uiScale).toBe("large");
    expect(useUiScale.getState().scale).toBe("large");
  });
});

describe("the Agent windows of the 模型与 Agent dialog", () => {
  const agent = (id: string, extra: Record<string, unknown>) => ({
    id,
    label: id,
    builtin: false,
    probe: { state: "ready" },
    catalog: { models: [], modes: [], commands: [] },
    ...extra,
  });

  it("lists what cannot be used yet below the models, and keeps repair inside the Agent's own window", async () => {
    const { client } = stubDaemon({});
    install(client);
    setAgentFixtureState({
      agents: [
        agent("cursor", {
          source: "builtin",
          probe: { state: "unavailable", reason: "未安装 cursor-agent" },
          message: "未安装 cursor-agent",
          description: "Cursor 的命令行 Agent",
          actions: [{ id: "install", label: "安装", primary: true }],
        }),
        agent("broken", {
          source: "user",
          probe: { state: "unavailable", reason: "agent.py 第 3 行语法错误" },
          message: "agent.py 第 3 行语法错误",
          actions: [],
        }),
        agent("starting", {
          source: "builtin",
          probe: { state: "unavailable", reason: "正在启动" },
          message: "正在启动",
          actions: [],
        }),
      ] as never,
    });
    useWorkbench.getState().openAgentConfig();
    render(<AgentConfigDialog />);

    const rows = within(screen.getByRole("region", { name: "还不能用的 Agent" })).getAllByRole("listitem");
    expect(rows.map((row) => row.getAttribute("data-agent-id"))).toEqual(["cursor", "broken", "starting"]);
    // The list is a list: the card with its buttons is one click down.
    expect(screen.queryByRole("button", { name: "让内置 Agent 修复" })).toBeNull();

    await userEvent.click(screen.getByRole("button", { name: "配置 cursor" }));
    const window = screen.getByRole("dialog", { name: "cursor" });
    expect(window).toHaveTextContent("随附");
    expect(window).toHaveTextContent("Cursor 的命令行 Agent");
    // The reason is said once, under the name, not again as the status.
    expect(window.textContent?.split("未安装 cursor-agent")).toHaveLength(2);
    await userEvent.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "cursor" })).toBeNull();
    // Escape closed the window only; the list is still there.
    expect(screen.getByRole("dialog", { name: "模型与 Agent" })).toBeInTheDocument();

    // Repair and reload are tucked under 更多 on the card that can use them.
    await userEvent.click(screen.getByRole("button", { name: "配置 broken" }));
    await userEvent.click(screen.getByRole("button", { name: "broken 更多" }));
    expect(screen.getAllByRole("button", { name: "让内置 Agent 修复" })).toHaveLength(1);
    // A user-layer Agent takes edits on reload.
    expect(screen.getAllByRole("button", { name: "重新加载" })).toHaveLength(1);
  });
});
