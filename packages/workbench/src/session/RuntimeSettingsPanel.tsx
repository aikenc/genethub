import type {
  AgentInfo,
  AgentSelectionPreferences,
  SessionAgentTarget,
} from "@genehub/proto";
import type { RefObject } from "react";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { AgentConfigEntry } from "../agents/AgentConfigEntry";
import { definedRuntimeValues, normalizeGroupedTags, routeTarget } from "./capability-preferences";
import { ModelPicker } from "./ModelPicker";
import { CompactRuntimeControls } from "./RuntimeSettings";
import { resolveRuntimeSelection, type RuntimeSelection } from "./runtime-selection";
import { useWorkbench } from "./store";

export function RuntimeSettingsPanel({
  id,
  selection,
  agents,
  preferences,
  tags,
  mediaTags = [],
  disabled,
  busy,
  canScheduleAgentTarget,
  pendingAgentTarget,
  returnFocusRef,
  onClose,
  onPickTarget,
}: {
  id: string;
  selection: RuntimeSelection;
  agents: AgentInfo[];
  preferences: AgentSelectionPreferences;
  tags: string[];
  mediaTags?: string[];
  disabled?: boolean;
  busy?: boolean;
  canScheduleAgentTarget?: boolean;
  pendingAgentTarget?: SessionAgentTarget;
  returnFocusRef: RefObject<HTMLButtonElement>;
  onClose(): void;
  onPickTarget(target: SessionAgentTarget, filterTags: string[]): Promise<boolean | void> | boolean | void;
}) {
  const panel = useRef<HTMLElement>(null);
  const close = useRef<HTMLButtonElement>(null);
  const [filters, setFilters] = useState(() => normalizeGroupedTags(tags, preferences));
  const [target, setTarget] = useState<SessionAgentTarget | null>(() => pendingAgentTarget ?? targetFrom(selection));
  const [saving, setSaving] = useState(false);
  const [saveFailed, setSaveFailed] = useState(false);
  // The composer's Agents are this window's own machine, so its client runs them.
  const runAgentAction = useWorkbench((state) => state.runAgentAction);
  const currentAgentId = selection.current?.id ?? null;
  const crossAgent = target ? target.agentId !== currentAgentId : false;
  const runtimeLocked = Boolean(busy && !canScheduleAgentTarget && crossAgent);
  const targetSelection = target
    ? resolveRuntimeSelection({
        agents,
        agentId: target.agentId,
        modelId: target.modelId ?? null,
        modeId: target.modeId ?? null,
        effortId: target.effortId ?? null,
        fast: target.fast ?? null,
        runtimeValues: definedRuntimeValues(target.runtimeValues),
      })
    : selection;

  useEffect(() => {
    const dismiss = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      // The 模型与 Agent dialog opens above this panel and takes Escape first.
      if (useWorkbench.getState().agentConfig?.open) return;
      event.preventDefault();
      onClose();
    };
    document.addEventListener("keydown", dismiss);
    const frame = window.requestAnimationFrame(() => close.current?.focus());
    return () => {
      document.removeEventListener("keydown", dismiss);
      window.cancelAnimationFrame(frame);
      returnFocusRef.current?.focus();
    };
  }, [onClose, returnFocusRef]);

  if (typeof document === "undefined") return null;

  return createPortal(
    <div
      className="fixed inset-0 z-[80] flex items-end justify-center bg-black/60 md:items-center md:p-4"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section
        ref={panel}
        id={id}
        role="dialog"
        aria-modal="true"
        aria-labelledby={`${id}-title`}
        className="flex h-[min(88dvh,52rem)] w-full max-w-xl flex-col overflow-hidden rounded-t-2xl border border-line-strong bg-surface shadow-2xl md:rounded-2xl"
        onKeyDown={(event) => {
          if (event.key === "Tab") trapTab(event, panel.current);
        }}
      >
        <header className="flex shrink-0 items-center gap-2 border-b border-line px-3 py-2">
          <h2 id={`${id}-title`} className="min-w-0 flex-1 truncate text-sm font-medium text-fg">
            模型选择
          </h2>
          <button
            ref={close}
            type="button"
            aria-label="关闭设置"
            className="flex h-8 w-8 items-center justify-center rounded-full text-lg text-muted hover:bg-raised hover:text-fg"
            onClick={onClose}
          >
            ×
          </button>
        </header>

        <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3 pb-[max(0.75rem,env(safe-area-inset-bottom))]">
          <div className="space-y-3">
              <ModelPicker
                agents={agents}
                preferences={preferences}
                filterTags={filters}
                automaticTags={mediaTags}
                selected={{
                  agentId: target?.agentId ?? null,
                  modelId: target?.modelId ?? null,
                }}
                disabled={disabled || saving}
                pinnedAgentId={busy && !canScheduleAgentTarget ? currentAgentId : null}
                onFilterTags={setFilters}
                onSelect={(route) => setTarget(routeTarget(route))}
                onRunAgentAction={(agentId, actionId) => void runAgentAction(agentId, actionId)}
              />

              {target ? (
                <div className="rounded-xl border border-line bg-raised/35 p-2.5">
                  <CompactRuntimeControls
                    selection={targetSelection}
                    disabled={disabled || saving || runtimeLocked}
                    onPickMode={(modeId) => setTarget((current) => current ? { ...current, modeId } : current)}
                    onPickEffort={(effortId) => setTarget((current) => current ? { ...current, effortId } : current)}
                    onPickFast={(fast) => setTarget((current) => current ? { ...current, fast } : current)}
                    onPickRuntimeAxis={(axisId, valueId) =>
                      setTarget((current) => current ? {
                        ...current,
                        runtimeValues: { ...current.runtimeValues, [axisId]: valueId },
                      } : current)
                    }
                  />
                </div>
              ) : null}

              {busy || pendingAgentTarget ? (
                <p className="text-[11px] leading-4 text-faint" role="note">
                  {runtimeLocked
                    ? "会话进行中：切换 Agent 需要重建对话上下文，本轮结束后可用"
                    : pendingAgentTarget ? "已保存下一轮模型" : "会话进行中：修改将在下一轮生效"}
                </p>
              ) : null}
              {saveFailed ? <p role="alert" className="text-xs text-danger">模型未保存，请重试。</p> : null}
              <div className="flex items-center justify-between border-t border-line pt-2">
                <AgentConfigEntry variant="link" />
                <button
                  type="button"
                  disabled={disabled || saving || !target || runtimeLocked}
                  className="h-9 rounded-lg bg-accent px-4 text-xs font-medium text-on-accent disabled:opacity-50"
                  onClick={() => {
                    if (!target) return;
                    setSaving(true);
                    setSaveFailed(false);
                    Promise.resolve()
                      .then(() => onPickTarget(target, filters))
                      .then((saved) => {
                        if (saved === false) setSaveFailed(true);
                        else onClose();
                      })
                      .catch(() => setSaveFailed(true))
                      .finally(() => setSaving(false));
                  }}
                >
                  {saving ? "切换中…" : busy && canScheduleAgentTarget ? "下一轮使用" : "使用此模型"}
                </button>
              </div>
          </div>
        </div>
      </section>
    </div>,
    document.body,
  );
}

function targetFrom(selection: RuntimeSelection): SessionAgentTarget | null {
  if (!selection.current) return null;
  return {
    agentId: selection.current.id,
    ...(selection.model ? { modelId: selection.model.id } : {}),
    ...(selection.mode ? { modeId: selection.mode.id } : {}),
    ...(selection.effortId ? { effortId: selection.effortId } : {}),
    ...(typeof selection.fast === "boolean" ? { fast: selection.fast } : {}),
    runtimeValues: selection.runtimeValues,
  };
}

function trapTab(event: React.KeyboardEvent, container: HTMLElement | null) {
  if (!container) return;
  const focusable = Array.from(
    container.querySelectorAll<HTMLElement>(
      'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])',
    ),
  ).filter((element) => !element.hasAttribute("hidden"));
  if (focusable.length === 0) return;
  const first = focusable[0]!;
  const last = focusable.at(-1)!;
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}
