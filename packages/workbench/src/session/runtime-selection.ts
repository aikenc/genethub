import type { AgentInfo, ModeInfo, ModelInfo, RuntimeAxisInfo } from "@genehub/proto";

export interface RuntimeSelection {
  current: AgentInfo | undefined;
  agents: AgentInfo[];
  model: ModelInfo | undefined;
  modelAvailable: boolean;
  mode: ModeInfo | undefined;
  modeAvailable: boolean;
  effortId: string | null;
  fast: boolean;
  runtimeValues: Record<string, string>;
}

export function resolveRuntimeValues(
  axes: readonly RuntimeAxisInfo[] = [],
  values?: Readonly<Partial<Record<string, string>>> | null,
): Record<string, string> {
  return Object.fromEntries(axes.flatMap(axis => {
    const current = [values?.[axis.id], axis.defaultValue].find(id => id && axis.values.some(value => value.id === id));
    const id = current ?? axis.values[0]?.id;
    return id ? [[axis.id, id]] : [];
  }));
}

/** Resolve exactly what the footer and the settings panel describe.
 *
 * A historical model or mode can disappear from a dynamic catalog. Keep its
 * real id visible instead of silently presenting the new default as if the
 * session had switched itself.
 */
export function resolveRuntimeSelection({
  agents,
  agentId,
  modelId,
  modeId,
  effortId,
  fast,
  runtimeValues,
}: {
  agents: AgentInfo[];
  agentId: string | null;
  modelId: string | null;
  modeId: string | null;
  effortId: string | null;
  fast?: boolean | null;
  runtimeValues?: Record<string, string> | null;
}): RuntimeSelection {
  const selected = agents.find((agent) => agent.id === agentId);
  const removed = agentId && !selected ? removedAgent(agentId) : undefined;
  // Capability routing has already resolved the exact Agent before this
  // presentation helper runs. When no route exists, keep the selection empty
  // so the editor can explain the missing capability instead of silently
  // showing an unrelated default Agent.
  const current = selected ?? removed;
  const catalogModel = current?.catalog.models.find((candidate) => candidate.id === modelId);
  const fallbackModel =
    current?.catalog.models.find((candidate) => candidate.id === current.catalog.defaultModel) ??
    current?.catalog.models[0];
  const missingModel =
    modelId && !catalogModel
      ? { id: modelId, label: modelId, contextWindow: undefined, reasoning: false, efforts: [], supportsFast: false }
      : undefined;
  const model = catalogModel ?? missingModel ?? fallbackModel;
  const catalogMode = current?.catalog.modes.find((candidate) => candidate.id === modeId);
  const fallbackMode =
    current?.catalog.modes.find((candidate) => candidate.id === current.catalog.defaultMode) ??
    current?.catalog.modes[0];
  const missingMode =
    modeId && !catalogMode ? { id: modeId, label: modeId, description: undefined } : undefined;
  return {
    current,
    agents: removed ? [removed, ...agents] : agents,
    model,
    modelAvailable: Boolean(catalogModel ?? (!modelId && fallbackModel)),
    mode: catalogMode ?? missingMode ?? fallbackMode,
    modeAvailable: Boolean(catalogMode ?? (!modeId && fallbackMode)),
    effortId: effortId ?? current?.catalog.defaultEffort ?? null,
    fast: model?.supportsFast ? Boolean(fast) : false,
    runtimeValues: resolveRuntimeValues(current?.catalog.runtimeAxes, runtimeValues),
  };
}

/** Keep a historical/custom Agent honest after it has been removed from the
 * daemon configuration. Falling through to the default used to relabel old
 * sessions as Codex or Genet. */
function removedAgent(id: string): AgentInfo {
  return {
    id,
    label: id,
    builtin: false,
    probe: { state: "unavailable", reason: "已从当前 Agent 配置中移除" },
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
    catalog: {
      models: [],
      modes: [],
      commands: [],
      runtimeAxes: undefined,
      defaultModel: undefined,
      defaultMode: undefined,
      defaultEffort: undefined,
    },
  };
}
