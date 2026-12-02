import type { AgentInfo } from "@genehub/proto";
import { Plus, RefreshCw } from "lucide-react";
import { useEffect, useRef, type ReactNode } from "react";
import { createPortal } from "react-dom";

import { canStartAgent } from "../presentation/catalog/resolve";
import { cycleDialogTab, formTabStops, visibleTabStop } from "../presentation/dialog-focus";
import { AgentMark } from "../presentation/AgentMark";
import { normalizeAgentPreferences } from "../session/capability-preferences";
import { RuntimeSettings } from "../session/RuntimeSettings";
import { PROVIDERS_TARGET, useAgentPreferences, useAgents, useWorkbench } from "../session/store";
import { AgentCard, AgentStatusBadge } from "./AgentCard";
import { sortAgentsForConfig } from "./agentConfig";
import { ProviderManager } from "./ProviderManager";

const FOCUSABLE = `a[href], summary, ${formTabStops}`;
const configurationTabStop = (element: HTMLElement) => visibleTabStop(element)
  && (element.tagName === "SUMMARY" || element.closest("details:not([open])") === null);

const LIST_TITLE = "模型与 Agent";
const ROUND_CONTROL = "flex h-9 w-9 items-center justify-center rounded-full text-muted hover:bg-raised hover:text-fg";

export function AgentConfigDialog() {
  const config = useWorkbench(state => state.agentConfig);
  if (!config?.open || typeof document === "undefined") return null;
  // Sibling windows keep the active focus trap independent of the covered list.
  return createPortal(<>
    <ModelList covered={config.target !== null} />
    {config.target && <ConfigWindow target={config.target} />}
  </>, document.body);
}

function ConfigurationWindow({ title, children, onClose, subtitle, headerAction, list = false, covered = false }: {
  title: string;
  children: ReactNode;
  onClose(): void;
  subtitle?: string;
  headerAction?: ReactNode;
  list?: boolean;
  covered?: boolean;
}) {
  const panel = useRef<HTMLElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);

  // Initial focus is chosen at mount. A covered model list leaves focus to its child.
  useEffect(() => {
    const previous = document.activeElement;
    const frame = window.requestAnimationFrame(() => {
      if (!covered && !panel.current?.contains(document.activeElement)) closeButton.current?.focus();
    });
    return () => {
      window.cancelAnimationFrame(frame);
      if (previous instanceof HTMLElement && previous.isConnected) previous.focus();
    };
  }, []);
  useEffect(() => {
    if (covered) return;
    const escape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      onClose();
    };
    document.addEventListener("keydown", escape);
    return () => document.removeEventListener("keydown", escape);
  }, [covered, onClose]);

  const overlay = "fixed inset-0 flex items-end justify-center md:items-center md:p-4 ";
  const frame = "flex w-full flex-col overflow-hidden rounded-t-2xl border border-line-strong bg-surface shadow-2xl md:rounded-2xl ";
  const body = "min-h-0 flex-1 overflow-y-auto px-4 py-4 pb-[max(1rem,env(safe-area-inset-bottom))]";
  return (
    <div className={overlay + (list ? "z-[85] bg-black/60" : "z-[88] bg-black/50")}
      onMouseDown={event => { if (event.target === event.currentTarget) onClose(); }}>
      <section ref={panel} role="dialog" aria-modal="true" aria-label={title} aria-hidden={covered || undefined}
        className={frame + (list ? "h-[min(90dvh,54rem)] max-w-2xl" : "max-h-[min(85dvh,46rem)] max-w-xl")}
        onKeyDown={event => cycleDialogTab(event, FOCUSABLE, configurationTabStop)}>
        <header className="flex shrink-0 items-center gap-2 border-b border-line px-4 py-3">
          <div className="min-w-0 flex-1">
            <h2 className="truncate text-sm font-medium text-fg">{title}</h2>
            {subtitle && <p className="truncate text-xs text-faint">{subtitle}</p>}
          </div>
          {headerAction}
          <button ref={closeButton} type="button" aria-label={"关闭" + title} className={ROUND_CONTROL + " text-lg"}
            onClick={onClose}>×</button>
        </header>
        <div className={body + (list ? " flex flex-col gap-4" : "")}>{children}</div>
      </section>
    </div>
  );
}

function ModelList({ covered }: { covered: boolean }) {
  const agents = useAgents();
  const agentPreferences = useAgentPreferences();
  const refreshAgents = useWorkbench((state) => state.refreshAgents);
  const openAgentConfig = useWorkbench((state) => state.openAgentConfig);
  const closeAgentConfig = useWorkbench((state) => state.closeAgentConfig);
  const setAgentPreferences = useWorkbench((state) => state.setAgentPreferences);

  useEffect(() => { void refreshAgents(); }, [refreshAgents]);

  const waiting = sortAgentsForConfig(agents.filter((agent) => !canStartAgent(agent)));
  const preferences = normalizeAgentPreferences(agentPreferences, agents);

  return (
    <ConfigurationWindow title={LIST_TITLE} onClose={closeAgentConfig} list covered={covered}
      subtitle="选哪些模型、给它们打标签；账号和密钥只交给这台机器。"
      headerAction={<button type="button" aria-label="重新检查所有 Agent" title="重新检查" className={ROUND_CONTROL}
        onClick={() => void refreshAgents()}><RefreshCw size={15} aria-hidden /></button>}>
      <div className="flex items-center justify-between gap-2">
        <h3 className="text-xs font-medium text-fg">模型</h3>
        <button type="button"
          className="flex min-h-9 items-center gap-1.5 rounded-lg border border-line px-3 text-xs text-accent hover:border-accent"
          onClick={() => openAgentConfig(PROVIDERS_TARGET)}><Plus size={13} aria-hidden /> 添加 provider</button>
      </div>
      {agents.some(canStartAgent) ? (
        <RuntimeSettings agents={agents} preferences={preferences} onConfigureAgent={openAgentConfig}
          onSave={async next => { if (await setAgentPreferences(next)) closeAgentConfig(); }} />
      ) : (
        <p className="rounded-xl border border-dashed border-line px-3 py-6 text-center text-xs text-muted">
          还没有可用的模型。登录或安装下面的 Agent，或者添加一个模型 provider。
        </p>
      )}
      {waiting.length > 0 && (
        <section aria-label="还不能用的 Agent" className="flex flex-col gap-2">
          <h3 className="text-xs font-medium text-fg">还不能用的 Agent</h3>
          <ul className="flex flex-col gap-2">
            {waiting.map(agent => <WaitingAgent key={agent.id} agent={agent} onConfigure={() => openAgentConfig(agent.id)} />)}
          </ul>
        </section>
      )}
    </ConfigurationWindow>
  );
}

function WaitingAgent({ agent, onConfigure }: { agent: AgentInfo; onConfigure(): void }) {
  return (
    <li data-agent-id={agent.id} className="flex items-center gap-3 rounded-xl border border-line bg-surface px-3 py-2">
      <AgentMark agent={agent} className="h-7 w-7 shrink-0" fallbackToText={false} />
      <div className="min-w-0 flex-1">
        <p className="truncate text-sm text-fg">{agent.label}</p>
        <AgentStatusBadge agent={agent} />
      </div>
      <button type="button" aria-label={"配置 " + agent.label}
        className="min-h-11 shrink-0 rounded-lg border border-line px-3 text-xs text-fg hover:border-accent"
        onClick={onConfigure}>配置</button>
    </li>
  );
}

function ConfigWindow({ target }: { target: string }) {
  const agents = useAgents();
  const closeTarget = useWorkbench(state => state.closeAgentConfigTarget);
  const agent = target === PROVIDERS_TARGET ? undefined : agents.find(entry => entry.id === target);
  const providers = target === PROVIDERS_TARGET || agent?.builtin === true;
  useEffect(() => {
    if (target !== PROVIDERS_TARGET && agents.length > 0 && !agent) closeTarget();
  }, [target, agent, agents.length, closeTarget]);

  return (
    <ConfigurationWindow title={providers ? "模型 provider" : agent?.label ?? target} onClose={closeTarget}>
      {providers ? <ProviderManager /> : agent && <ul aria-label="Agent 配置"><AgentCard agent={agent} /></ul>}
    </ConfigurationWindow>
  );
}
