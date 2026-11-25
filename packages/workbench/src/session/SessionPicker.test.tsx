import type { SessionSummary } from "@genehub/proto";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { SessionPicker } from "./SessionPicker";

describe("historical sessions and team tree", () => {
  it("keeps retired execution history readable in the session picker", () => {
    const session: SessionSummary = {
      id: "s_worker",
      workspaceId: "w_project",
      agentId: "genet",
      title: "修复按钮 · worker",
      status: "running",
      createdAtMs: 1,
      updatedAtMs: 2,
      archived: false,
      historyOnly: true,
    };

    const onSelect = vi.fn();
    render(<SessionPicker sessions={[session]} workspaces={[]} selectedId={null}
      onSelect={onSelect} emptyHint="无会话" />);

    const historical = screen.getByRole("option", { name: /修复按钮/ });
    expect(within(historical).getByText(/只读/)).toBeInTheDocument();
    fireEvent.click(historical);
    expect(onSelect).toHaveBeenCalledWith(session.id);
  });

  it("shows the AgentSpace breadcrumb when a session is picked across the tree", () => {
    const session: SessionSummary = {
      id: "s_coder",
      workspaceId: "w_coder",
      agentId: "genet",
      title: "实现玩法",
      status: "idle",
      createdAtMs: 1,
      updatedAtMs: 2,
      archived: false,
    };
    const spaces = [
      { id: "w_project", name: "小游戏", root: "/project", isGitRepo: true, folders: [] },
      { id: "w_executor", name: "Executor", root: "/project/spaces/executor", isGitRepo: true, folders: [],
        agentSpace: { parentWorkspaceId: "w_project", revision: 1, lifecycle: "persistent", components: [], guidance: [] } },
      { id: "w_coder", name: "Coder", root: "/project/spaces/coder", isGitRepo: true, folders: [],
        agentSpace: { parentWorkspaceId: "w_executor", revision: 1, lifecycle: "persistent", components: [], guidance: [] } },
    ];
    render(<SessionPicker sessions={[session]} workspaces={spaces} selectedId={session.id}
      onSelect={vi.fn()} emptyHint="无会话" />);

    const row = screen.getByRole("option", { name: /实现玩法/ });
    expect(row).toHaveAttribute("aria-selected", "true");
    expect(within(row).getByText(/小游戏 \/ Executor \/ Coder/)).toBeInTheDocument();
  });
});
