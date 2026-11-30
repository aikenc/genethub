import { cleanup, renderHook } from "@testing-library/react";
import type { SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { fixtureAgentInventory, publishCatalogFixture, setWorkbenchFixture } from "../fixtures/agent-inventory";
import { fixtureTimeline } from "../fixtures/timeline";
import { useWorkbenchDocumentTitle } from "../location/title";
import type { Client } from "../protocol/client";
import { useWorkbench } from "../session/store";

const workspace = (id: string, name: string): WorkspaceInfo => ({
  id,
  name,
  root: `/${name}`,
  isGitRepo: true,
  folders: [{ name, root: `/${name}`, rootHandle: id }],
});

const session = (id: string, workspaceId: string): SessionSummary => ({
  id,
  workspaceId,
  agentId: "genet",
  title: id,
  createdAtMs: 0,
  updatedAtMs: 0,
  archived: false,
  status: "idle",
});

describe("workspace and machine navigation", () => {
  const workspaces = [workspace("w1", "dev-ui"), workspace("w2", "paseo")];
  const sessions = [session("s1", "w1"), session("s2", "w2")];

  beforeEach(() => {
    const client = {
      stream: fixtureTimeline(async id => ({
        snapshot: { seq: 0, items: [], summary: sessions.find(row => row.id === id) },
      })),
    } as unknown as Client;
    fixtureAgentInventory(client);
    publishCatalogFixture(client, { sessions, workspaces });
    setWorkbenchFixture({
      client, activeWorkspaceId: "w1", activeSessionId: null, addressScope: "machine",
      draft: null, tabs: [], activeTabId: null, connection: "ready",
    });
  });
  afterEach(cleanup);

  it("uses the current tool titles and retains a conversation title", () => {
    const { openTab } = useWorkbench.getState();
    openTab("files");
    openTab("terminal");
    openTab("processes");
    openTab("chat", "改进UI体验");
    openTab("settings");
    expect(useWorkbench.getState().tabs.map(tab => tab.title)).toEqual([
      "文件", "终端", "此电脑的后台进程", "改进UI体验", "系统设置",
    ]);
  });

  it("follows the selected chat to its project before opening files", async () => {
    await useWorkbench.getState().selectSession("s2");
    useWorkbench.getState().openTab("files");
    expect(useWorkbench.getState().activeWorkspaceId).toBe("w2");
    expect(useWorkbench.getState().activeTabId).toBe("files");
  });

  it("uses the new conversation's project even though there is no session", () => {
    useWorkbench.getState().newSession("w2", null, { addressScope: "workspace" });
    renderHook(() => useWorkbenchDocumentTitle("本机"));
    expect(useWorkbench.getState().activeSessionId).toBeNull();
    expect(document.title).toBe("paseo · 本机");
  });

  it("keeps the selected project when opening files, terminal and processes", () => {
    useWorkbench.setState({ activeWorkspaceId: "w2" });
    for (const kind of ["files", "terminal", "processes"] as const) {
      useWorkbench.getState().openTab(kind);
      expect(useWorkbench.getState().activeTabId).toBe(kind);
      expect(useWorkbench.getState().activeWorkspaceId).toBe("w2");
    }
  });

  it("leaves machine-level settings and devices without a project title", () => {
    for (const kind of ["settings", "devices"] as const) {
      useWorkbench.getState().openTab(kind);
      const page = renderHook(() => useWorkbenchDocumentTitle("本机"));
      expect(useWorkbench.getState().activeTabId).toBe(kind);
      expect(document.title).toBe("本机");
      page.unmount();
    }
  });
});
