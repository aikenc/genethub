import type {
  AgentInfo,
  AgentSelectionPreferences,
  SessionSummary,
  WorkspaceInfo,
} from "@genehub/proto";
import { useEffect, useRef, useState } from "react";

import { usePickerSearch } from "../ui/ListLayout";
import { AgentList } from "../workspace/AgentList";
import {
  matchingTagRoutes,
  normalizeAgentPreferences,
  normalizeGroupedTags,
  type ResolvedCapabilityRoute,
} from "./capability-preferences";

export interface MachineOption {
  /** Daemon identity. Unlike routeId, this is stable across connection paths. */
  id: string;
  /** Host-owned locator used to open the machine. */
  routeId: string;
  label: string;
  kind: "local" | "remote";
  online?: boolean;
}

export interface MachineCatalog {
  agents: AgentInfo[];
  workspaces: WorkspaceInfo[];
  /** Machine-global routing belongs to the target machine, never the workspace. */
  agentPreferences?: AgentSelectionPreferences | null;
}

type RemoteSelection = {
  machine: MachineOption;
  catalog?: MachineCatalog;
  sessions?: SessionSummary[];
};

const emptySessions: SessionSummary[] = [];
const emptyCatalog: MachineCatalog = { agents: [], workspaces: [] };

/** Stand-in for the machine on screen when the host cannot name others. */
export const CURRENT_MACHINE: MachineOption = {
  id: "current",
  routeId: "current",
  label: "当前机器",
  kind: "local",
  online: true,
};

/**
 * The machine + workspace + exact-model picking state shared by Fork and Forward:
 * the machine grid drives a catalog load, and switching machines re-seeds the
 * workspace/filter choices from what the target actually has. Presentational
 * pieces below stay dumb so each dialog composes only the fieldsets it needs.
 */
export function useMachineCatalog({
  sourceMachine,
  sourceCatalog,
  sourceWorkspaceId,
  sourceTags,
  automaticTags = [],
  sourceAgentId,
  sourceModelId,
  listMachines,
  loadCatalog,
  loadSessions,
}: {
  sourceMachine: MachineOption;
  sourceCatalog: MachineCatalog;
  sourceWorkspaceId: string;
  sourceTags?: string[];
  automaticTags?: string[];
  sourceAgentId?: string;
  sourceModelId?: string | null;
  listMachines?(signal?: AbortSignal): Promise<MachineOption[]>;
  loadCatalog?(machine: MachineOption, signal?: AbortSignal): Promise<MachineCatalog>;
  loadSessions?(machine: MachineOption, signal?: AbortSignal): Promise<SessionSummary[]>;
}) {
  const [machines, setMachines] = useState([sourceMachine]);
  const [selectedMachineId, setSelectedMachineId] = useState(sourceMachine.id);
  const [remote, setRemote] = useState<RemoteSelection>();
  const remoteRead = useRef<AbortController>();
  const [workspaceId, setWorkspaceId] = useState(sourceWorkspaceId);
  const sourceRouteKey = sourceAgentId ? routeKey(sourceAgentId, sourceModelId ?? null) : null;
  const [selectedRouteKey, setSelectedRouteKey] = useState(sourceRouteKey);
  const initialTags = () => {
    const sourcePreferences = normalizeAgentPreferences(sourceCatalog.agentPreferences, sourceCatalog.agents);
    return normalizeGroupedTags(
      sourceTags?.length ? sourceTags : sourcePreferences.selectedTags ?? ["Flash"],
      sourcePreferences,
    );
  };
  const [tags, setTags] = useState(initialTags);
  const [loadingMachines, setLoadingMachines] = useState(Boolean(listMachines));
  const [problem, setProblem] = useState<string | null>(null);
  const selectedMachine =
    machines.find((machine) => machine.id === selectedMachineId) ?? sourceMachine;
  const local = selectedMachine.id === sourceMachine.id;
  const selectedRemote = remote?.machine === selectedMachine ? remote : undefined;
  const catalog = local ? sourceCatalog : selectedRemote?.catalog ?? emptyCatalog;
  const loadingCatalog = !local && Boolean(loadCatalog) && !selectedRemote?.catalog;
  const remoteSessions = local || !loadSessions ? emptySessions : selectedRemote?.sessions ?? null;

  useEffect(() => {
    if (!listMachines) return;
    const read = new AbortController();
    const { signal } = read;
    void listMachines(signal)
      .then((found) => {
        if (signal.aborted) return;
        const byId = new Map(found.map((machine) => [machine.id, machine]));
        const current = byId.get(sourceMachine.id);
        if (current) byId.set(sourceMachine.id, { ...current, ...sourceMachine });
        setMachines(current ? [...byId.values()] : [sourceMachine, ...byId.values()]);
      })
      .catch((error: unknown) => {
        if (!signal.aborted) setProblem(message(error));
      })
      .finally(() => {
        if (!signal.aborted) setLoadingMachines(false);
      });
    return () => read.abort();
  }, [listMachines, sourceMachine]);

  useEffect(() => {
    if (local) return;
    const read = remoteRead.current = new AbortController();
    const { signal } = read;
    const publish = (data: Omit<RemoteSelection, "machine">) => {
      if (signal.aborted) return;
      setRemote(previous => previous?.machine === selectedMachine ? { ...previous, ...data } : previous);
    };
    const failed = (error: unknown) => { if (!signal.aborted) setProblem(message(error)); };
    setRemote({ machine: selectedMachine });
    void loadSessions?.(selectedMachine, signal).then(sessions => publish({ sessions }), error => {
      publish({ sessions: emptySessions });
      failed(error);
    });
    void loadCatalog?.(selectedMachine, signal)
      .then(loaded => {
        if (signal.aborted) return;
        publish({ catalog: loaded });
        setWorkspaceId(current => loaded.workspaces.some(workspace => workspace.id === current)
          ? current : loaded.workspaces[0]?.id ?? "");
        setTags(
          normalizeAgentPreferences(loaded.agentPreferences, loaded.agents).selectedTags ?? ["Flash"],
        );
        setSelectedRouteKey(null);
      })
      .catch(error => {
        publish({ catalog: emptyCatalog });
        failed(error);
      });
    return () => read.abort();
  }, [selectedMachine, local, loadCatalog, loadSessions]);

  const pickMachine = (machine: MachineOption) => {
    if (machine.id === selectedMachineId || machine.online === false) return;
    remoteRead.current?.abort();
    setSelectedMachineId(machine.id);
    setProblem(null);
    setWorkspaceId(sourceWorkspaceId);
    if (machine.id !== sourceMachine.id) return;
    setTags(initialTags());
    setSelectedRouteKey(sourceRouteKey);
  };
  const preferences = normalizeAgentPreferences(catalog.agentPreferences, catalog.agents);
  const routes = matchingTagRoutes(preferences, [...tags, ...automaticTags], catalog.agents);
  const route = routes.find((candidate) =>
    routeKey(candidate.agent.id, candidate.modelId) === selectedRouteKey) ?? routes[0] ?? null;

  return {
    machines,
    selectedMachine,
    catalog,
    workspaceId,
    setWorkspaceId,
    tags,
    setTags,
    preferences,
    route,
    pickRoute: (next: ResolvedCapabilityRoute) =>
      setSelectedRouteKey(routeKey(next.agent.id, next.modelId)),
    loadingMachines,
    loadingCatalog,
    remoteSessions,
    problem,
    setProblem,
    pickMachine,
  };
}

export function MachineGrid({
  machines,
  selectedMachineId,
  sourceMachineId,
  disabled,
  onPick,
  loading,
}: {
  machines: MachineOption[];
  selectedMachineId: string;
  sourceMachineId: string;
  disabled?: boolean;
  onPick(machine: MachineOption): void;
  loading?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const selected = machines.find((machine) => machine.id === selectedMachineId) ?? machines[0];
  const note = (machine: MachineOption) =>
    machine.id === sourceMachineId ? "当前机器" : machine.online === false ? "离线" : "";

  if (machines.length <= 1) {
    return (
      <div className="flex min-h-10 items-center gap-2 text-sm">
        <span className="text-[10px] uppercase tracking-wide text-faint">机器</span>
        <span
          className={`h-1.5 w-1.5 shrink-0 rounded-full ${selected?.online === false ? "bg-faint" : "bg-ok"}`}
          aria-hidden
        />
        <span className="min-w-0 flex-1 truncate text-fg">{selected?.label ?? "当前机器"}</span>
        <span className="shrink-0 text-[10px] text-faint">{selected ? note(selected) : ""}</span>
        {loading ? <span className="shrink-0 text-[10px] text-faint">正在读取机器列表…</span> : null}
      </div>
    );
  }

  return (
    <div>
      <button
        type="button"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-label="选择目标机器"
        disabled={disabled}
        className="flex min-h-10 w-full items-center gap-2 text-left text-sm disabled:opacity-50"
        onClick={() => setOpen((shown) => !shown)}
      >
        <span className="text-[10px] uppercase tracking-wide text-faint">机器</span>
        <span
          className={`h-1.5 w-1.5 shrink-0 rounded-full ${selected?.online === false ? "bg-faint" : "bg-ok"}`}
          aria-hidden
        />
        <span className="min-w-0 flex-1 truncate text-fg">{selected?.label ?? "选择机器"}</span>
        <span className="shrink-0 text-[10px] text-faint">{selected ? note(selected) : ""}</span>
        <span className="shrink-0 text-faint" aria-hidden>
          {open ? "▴" : "▾"}
        </span>
      </button>
      {open ? (
        <div role="listbox" aria-label="目标机器" className="border-t border-line py-1">
          {machines.map((machine) => (
            <label
              key={machine.id}
              className="flex min-h-10 cursor-pointer items-center gap-2 px-1 text-sm has-[:checked]:text-fg has-[:disabled]:cursor-not-allowed has-[:disabled]:opacity-50"
            >
              <input
                type="radio"
                name="machine-catalog-machine"
                value={machine.id}
                aria-label={`${machine.label}${machine.online === false ? " 离线" : ""}`}
                checked={machine.id === selectedMachineId}
                disabled={machine.online === false}
                onChange={() => {
                  onPick(machine);
                  setOpen(false);
                }}
                className="sr-only"
              />
              <span
                className={`h-1.5 w-1.5 shrink-0 rounded-full ${machine.online === false ? "bg-faint" : "bg-ok"}`}
                aria-hidden
              />
              <span className="min-w-0 flex-1 truncate">{machine.label}</span>
              <span className="shrink-0 text-[10px] text-faint">{note(machine)}</span>
            </label>
          ))}
        </div>
      ) : null}
      {loading ? <p className="mt-1 text-xs text-faint">正在读取机器列表…</p> : null}
    </div>
  );
}

export function WorkspaceList({
  workspaces,
  selectedWorkspaceId,
  disabled,
  loading,
  onSelect,
}: {
  workspaces: WorkspaceInfo[];
  selectedWorkspaceId: string;
  disabled?: boolean;
  loading?: boolean;
  onSelect(workspaceId: string): void;
}) {
  const { query, search } = usePickerSearch("搜索项目", workspaces.length);
  return (
    <fieldset disabled={disabled}>
      <legend className="text-xs font-medium uppercase tracking-wide text-faint">目标项目</legend>
      {loading ? (
        <p className="mt-2 text-xs text-faint">正在读取目标机器…</p>
      ) : workspaces.length > 0 ? (
        <div className="mt-2">
          {search}
          <AgentList
            pick
            listLabel="目标项目"
            workspaces={workspaces}
            selectedId={selectedWorkspaceId}
            density="compact"
            query={query}
            onPick={onSelect}
          />
        </div>
      ) : (
        <p className="mt-2 rounded-xl border border-danger/30 bg-danger/10 px-3 py-2 text-xs text-danger">
          目标机器没有可用项目。
        </p>
      )}
    </fieldset>
  );
}

const routeKey = (agentId: string, modelId: string | null) => `${agentId}\u0000${modelId ?? ""}`;

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));
