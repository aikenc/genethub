import type {
  AgentInfo,
  AgentSelectionPreferences,
  WorkspaceInfo,
} from "@genehub/proto";
import { act, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import { useLayoutEffect } from "react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";

import { ForkDialog, type ForkMachineOption } from "./ForkDialog";
import { useMachineCatalog } from "./MachineCatalogPicker";

function agent(id: string, label: string, fork: boolean, ready = true): AgentInfo {
  return {
    id,
    label,
    builtin: false,
    probe: ready ? { state: "ready" } : { state: "notInstalled" },
    capabilities: {
      interrupt: false,
      setModel: false,
      setEffort: false,
      setFast: false,
      setMode: false,
      permissions: false,
      resume: false,
      fork,
      attachments: false,
    },
    catalog: {
      models: [{ id: "model", label: "Model", contextWindow: 100_000, reasoning: true, efforts: [], supportsFast: false }],
      modes: [],
      commands: [],
    },
  };
}

function workspace(id: string, name: string, workspaceFile?: string): WorkspaceInfo {
  return {
    id,
    name,
    root: `/work/${id}`,
    isGitRepo: true,
    folders: [],
    ...(workspaceFile ? { workspaceFile } : {}),
  };
}

function preferences(
  selectedTags: string[],
  profiles: Array<{ agentId: string; tags: string[]; cost?: "low" | "medium" | "high" }> ,
): AgentSelectionPreferences {
  return {
    selectedTags,
    modelProfiles: profiles.map((profile) => ({
      agentId: profile.agentId,
      modelId: "model",
      tags: profile.tags,
      cost: profile.cost ?? "medium",
    })),
    runtimes: {},
  };
}

const sourceMachine: ForkMachineOption = {
  id: "machine-source",
  routeId: "local",
  label: "开发机",
  kind: "local",
  online: true,
};

describe("ForkDialog", () => {
  it("does not present an old catalog in the first render of a refreshed route", async () => {
    const original = { ...sourceMachine, id: "remote", routeId: "original", label: "远端", kind: "remote" as const };
    const replaced = { ...original, routeId: "replacement" };
    const list = async () => [sourceMachine, original];
    const refresh = async () => [sourceMachine, replaced];
    const load = async (machine: ForkMachineOption) => ({
      workspaces: [workspace(machine.routeId, machine.routeId)],
      agents: [],
    });
    const visible: string[][] = [];
    const { result, rerender } = renderHook(({ listMachines }) => {
      const selection = useMachineCatalog({
        sourceMachine, sourceCatalog: { agents: [], workspaces: [] }, sourceWorkspaceId: "local",
        listMachines, loadCatalog: load,
      });
      useLayoutEffect(() => {
        if (selection.selectedMachine.routeId === replaced.routeId) {
          visible.push(selection.catalog.workspaces.map(row => row.id));
        }
      }, [selection.selectedMachine.routeId, selection.catalog]);
      return selection;
    }, { initialProps: { listMachines: list } });
    await waitFor(() => expect(result.current.machines).toContain(original));
    act(() => result.current.pickMachine(original));
    await waitFor(() => expect(result.current.catalog.workspaces[0]?.id).toBe("original"));

    rerender({ listMachines: refresh });

    await waitFor(() => expect(result.current.catalog.workspaces[0]?.id).toBe("replacement"));
    expect(visible[0]).toEqual([]);
    expect(visible).not.toContainEqual(["original"]);
  });

  it("follows the confirmed local catalog while the picker stays open", async () => {
    const onConfirm = vi.fn(async () => true);
    const picker = (name: string) => (
      <ForkDialog
        sourceMachine={sourceMachine}
        sourceWorkspaceId="w1"
        sourceAgentId="codex"
        sourceModelId="model"
        sourceCatalog={{
          agents: [agent("codex", "Codex", true)],
          workspaces: [workspace("w1", name)],
          agentPreferences: preferences(["Flash"], [{ agentId: "codex", tags: ["Flash"] }]),
        }}
        hasNativeCheckpoint
        onClose={vi.fn()}
        onConfirm={onConfirm}
      />
    );
    const view = render(picker("原项目标题"));
    expect(screen.getByRole("option", { name: /原项目标题/ })).toBeInTheDocument();
    view.rerender(picker("已确认项目标题"));
    expect(screen.getByRole("option", { name: /已确认项目标题/ })).toBeInTheDocument();
    expect(screen.queryByRole("option", { name: /原项目标题/ })).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "创建原生分支" }));
    expect(onConfirm).toHaveBeenCalledWith(expect.objectContaining({ workspaceId: "w1" }));
  });

  it("locks historical media tags and selects a model that can reconstruct them", () => {
    render(
      <ForkDialog
        sourceMachine={sourceMachine}
        sourceWorkspaceId="w1"
        sourceAgentId="codex"
        sourceModelId="model"
        sourceTags={["Pro"]}
        sourceMediaTags={["图片理解"]}
        sourceCatalog={{
          agents: [agent("codex", "Codex", true), agent("cursor", "Cursor", false)],
          workspaces: [workspace("w1", "GeneHub")],
          agentPreferences: preferences(["Pro"], [
            { agentId: "codex", tags: ["Pro"], cost: "low" },
            { agentId: "cursor", tags: ["Pro", "图片理解"] },
          ]),
        }}
        hasNativeCheckpoint
        onClose={vi.fn()}
        onConfirm={vi.fn(async () => true)}
      />,
    );

    expect(screen.getByRole("button", { name: "图片理解 · 自动" })).toBeDisabled();
    expect(screen.queryByRole("option", { name: /Codex · Model/ })).not.toBeInTheDocument();
    expect(screen.getByRole("option", { name: /Cursor · Model.*当前/ })).toBeInTheDocument();
    expect(screen.getByText("重建会话")).toBeInTheDocument();
  });

  it("keeps the same-Agent native contract and reconstructs after switching tags", async () => {
    let finish!: (opened: boolean) => void;
    const onConfirm = vi.fn(() => new Promise<boolean>(resolve => { finish = resolve; }));
    const onClose = vi.fn();
    render(
      <ForkDialog
        sourceMachine={sourceMachine}
        sourceWorkspaceId="w1"
        sourceAgentId="codex"
        sourceModelId="model"
        sourceTags={["Pro"]}
        sourceCatalog={{
          agents: [
            agent("codex", "Codex", true),
            agent("cursor", "Cursor", false),
            agent("cursor", "Cursor", false, false),
          ],
          workspaces: [workspace("w1", "GeneHub")],
          agentPreferences: preferences(["Pro"], [
            { agentId: "codex", tags: ["Pro"], cost: "low" },
            { agentId: "cursor", tags: ["Flash"] },
            { agentId: "cursor", tags: ["Max"] },
          ]),
        }}
        hasNativeCheckpoint
        onClose={onClose}
        onConfirm={onConfirm}
      />,
    );

    expect(screen.getByRole("button", { name: "Pro" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("option", { name: /Codex · Model.*当前/ })).toBeInTheDocument();
    expect(screen.getByText("原生分支")).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "Flash" }));
    expect(screen.getByRole("option", { name: /Cursor · Model/ })).toBeInTheDocument();
    expect(screen.getByText("重建会话")).toBeInTheDocument();
    expect(screen.getByText(/上下文窗口的 35%/)).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "重建到所选目标" }));

    await waitFor(() => expect(onConfirm).toHaveBeenCalledWith({
      machine: sourceMachine,
      workspaceId: "w1",
      target: {
        agentId: "cursor",
        workspaceId: "w1",
        modelId: "model",
        runtimeValues: {},
      },
    }));
    const dialog = screen.getByRole("dialog", { name: "Fork 会话" });
    expect(within(dialog).getByRole("button", { name: "关闭 Fork 设置" })).toBeDisabled();
    fireEvent.mouseDown(dialog.parentElement!);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => finish(true));
    expect(onClose).toHaveBeenCalled();
  });

  it("reconstructs onto the original Agent when native Fork is unavailable", async () => {
    const onConfirm = vi.fn(async () => true);
    render(
      <ForkDialog
        sourceMachine={sourceMachine}
        sourceWorkspaceId="w1"
        sourceAgentId="cursor"
        sourceModelId="model"
        sourceTags={["Flash"]}
        sourceCatalog={{
          agents: [agent("cursor", "Cursor", false), agent("codex", "Codex", true)],
          workspaces: [workspace("w1", "GeneHub"), workspace("w2", "Suite", "/work/suite.code-workspace")],
          agentPreferences: preferences(["Flash"], [
            { agentId: "cursor", tags: ["Flash"], cost: "low" },
            { agentId: "codex", tags: ["Pro"] },
          ]),
        }}
        hasNativeCheckpoint={false}
        onClose={vi.fn()}
        onConfirm={onConfirm}
      />,
    );

    expect(screen.getByRole("button", { name: "Flash" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("option", { name: /Cursor · Model.*当前/ })).toBeInTheDocument();
    expect(screen.getByText("重建会话")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "重建到所选目标" })).toBeEnabled();
    expect(screen.getByRole("option", { name: /GeneHub/ })).toHaveAttribute("aria-selected", "true");
    expect(within(screen.getByRole("option", { name: "GeneHub" })).getByRole("img", { name: "GeneHub的头像" })).toBeInTheDocument();
    expect(within(screen.getByRole("option", { name: "Suite" })).getByRole("img", { name: "Suite的头像" })).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "重建到所选目标" }));
    await waitFor(() => expect(onConfirm).toHaveBeenCalledWith({
      machine: sourceMachine,
      workspaceId: "w1",
      target: {
        agentId: "cursor",
        workspaceId: "w1",
        modelId: "model",
        runtimeValues: {},
      },
    }));
  });

  it("keeps the workspace list open while the machine roster finishes loading", async () => {
    let release: (machines: ForkMachineOption[]) => void = () => {};
    const pending = new Promise<ForkMachineOption[]>((resolve) => {
      release = resolve;
    });
    render(
      <ForkDialog
        sourceMachine={sourceMachine}
        sourceWorkspaceId="w1"
        sourceAgentId="cursor"
        sourceModelId="model"
        sourceTags={["Flash"]}
        sourceCatalog={{
          agents: [agent("cursor", "Cursor", false)],
          workspaces: [workspace("w1", "GeneHub"), workspace("w2", "Destination")],
          agentPreferences: preferences(["Flash"], [
            { agentId: "cursor", tags: ["Flash"] },
          ]),
        }}
        hasNativeCheckpoint={false}
        listMachines={() => pending}
        onClose={vi.fn()}
        onConfirm={vi.fn(async () => true)}
      />,
    );

    expect(screen.getByRole("option", { name: /Destination/ })).toBeInTheDocument();
    release([sourceMachine]);
    await waitFor(() => expect(screen.queryByText("正在读取机器列表…")).not.toBeInTheDocument());
    expect(screen.getByRole("option", { name: /Destination/ })).toBeInTheDocument();
    expect(screen.getByRole("listbox", { name: "目标项目" })).toBeInTheDocument();
  });

  it.each([true, false])("loads the selected machine's workspaces and tag routes when the roster contains the current machine: %s", async listsCurrent => {
    const remote: ForkMachineOption = {
      id: "machine-remote",
      routeId: "hub-row-7",
      label: "GPU 工作站",
      kind: "remote",
      online: true,
    };
    const offline: ForkMachineOption = {
      id: "machine-offline",
      routeId: "hub-row-8",
      label: "离线机器",
      kind: "remote",
      online: false,
    };
    const onConfirm = vi.fn(async () => true);
    const loadCatalog = vi.fn(async () => ({
      agents: [agent("cursor", "Cursor", false)],
      workspaces: [workspace("remote-w", "模型仓库")],
      agentPreferences: preferences(["Flash"], [
        { agentId: "cursor", tags: ["Flash"] },
      ]),
    }));
    render(
      <ForkDialog
        sourceMachine={sourceMachine}
        sourceWorkspaceId="w1"
        sourceAgentId="codex"
        sourceModelId="model"
        sourceTags={["Pro"]}
        sourceCatalog={{
          agents: [agent("codex", "Codex", true)],
          workspaces: [workspace("w1", "GeneHub")],
          agentPreferences: preferences(["Pro"], [
            { agentId: "codex", tags: ["Pro"] },
          ]),
        }}
        hasNativeCheckpoint
        listMachines={async () => [
          ...(listsCurrent ? [{ ...sourceMachine, label: "旧机器名" }] : []), remote, offline,
        ]}
        loadCatalog={loadCatalog}
        onClose={vi.fn()}
        onConfirm={onConfirm}
      />,
    );

    await userEvent.click(await screen.findByRole("button", { name: "选择目标机器" }));
    expect(await screen.findByRole("radio", { name: "GPU 工作站" })).toBeEnabled();
    expect(screen.getByRole("radio", { name: sourceMachine.label })).toBeChecked();
    expect(screen.queryByRole("radio", { name: "旧机器名" })).not.toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "离线机器 离线" })).toBeDisabled();
    await userEvent.click(screen.getByRole("radio", { name: "GPU 工作站" }));

    expect(await screen.findByRole("option", { name: /模型仓库/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Flash" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("option", { name: /Cursor · Model/ })).toBeInTheDocument();
    expect(loadCatalog).toHaveBeenCalledWith(remote, expect.objectContaining({ aborted: false }));
    await userEvent.click(screen.getByRole("button", { name: "重建到所选目标" }));
    await waitFor(() => expect(onConfirm).toHaveBeenCalledWith({
      machine: remote,
      workspaceId: "remote-w",
      target: {
        agentId: "cursor",
        workspaceId: "remote-w",
        modelId: "model",
        runtimeValues: {},
      },
    }));
  });
});
