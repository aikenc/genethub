import type { AgentActionInfo, AgentInfo, AgentJobInfo } from "@genehub/proto";

import { AgentMark } from "../presentation/AgentMark";

const sourceLabels = { builtin: "随附", user: "本地", override: "本地修改版本" };
export function agentSourceLabel(agent: Pick<AgentInfo, "builtin" | "source">): string | null {
  if (agent.builtin) return "内置";
  return agent.source ? sourceLabels[agent.source] ?? null : null;
}

/** Primary actions first: the one marked `primary` is what the row offers. */
export function orderedAgentActions(actions: AgentActionInfo[] | undefined): AgentActionInfo[] {
  return [...(actions ?? [])].sort((left, right) => Number(right.primary) - Number(left.primary));
}

export const primaryAgentAction = (agent: Pick<AgentInfo, "actions">) => agent.actions?.find(action => action.primary);

export function agentNeedsRepair(agent: Pick<AgentInfo, "source" | "probe" | "actions" | "job" | "message">): boolean {
  return agent.source != null && agent.probe.state !== "ready" && (!agent.job || agent.job.done)
    && agent.message !== "正在启动" && !primaryAgentAction(agent);
}

export function visibleAgentJob({ job }: Pick<AgentInfo, "job">): AgentJobInfo | null {
  return job && (!job.done || job.error) ? job : null;
}

export function AgentActionButton({ action, agentLabel, disabled, onRun }: {
  action: AgentActionInfo;
  agentLabel: string;
  disabled?: boolean;
  onRun(actionId: string): void;
}) {
  const tone = action.primary ? "bg-accent text-white" : "border border-line text-fg hover:border-accent";
  return <button type="button" aria-label={agentLabel + " " + action.label} disabled={disabled}
    className={"min-h-11 shrink-0 rounded px-3 text-xs disabled:opacity-40 " + tone}
    onClick={event => { event.stopPropagation(); onRun(action.id); }}>{action.label}</button>;
}

export function AgentJobProgress({ job }: { job: AgentJobInfo }) {
  const percent =
    typeof job.percent === "number" ? Math.max(0, Math.min(100, Math.round(job.percent))) : null;
  const tail = job.logTail.slice(-3);
  const headline = [job.phase, job.message].filter(Boolean).join(" · ");
  return (
    <div className="mt-2 flex flex-col gap-1 text-xs" aria-label="Agent 任务进度">
      {headline || percent !== null ? (
        <div className="flex items-center gap-2 text-muted">
          <span className="min-w-0 flex-1 truncate">{headline || (job.done ? "已结束" : "进行中")}</span>
          {percent !== null ? <span className="shrink-0 tabular-nums">{percent}%</span> : null}
        </div>
      ) : null}
      {!job.done && job.phase !== "waiting" &&
        <div role="progressbar" aria-valuemin={0} aria-valuemax={100} aria-valuenow={percent ?? undefined}
          className="h-1 overflow-hidden rounded bg-raised">
          <div className={"h-full bg-accent" + (percent === null ? " w-1/3 animate-pulse" : "")}
            style={percent === null ? undefined : { width: percent + "%" }} />
        </div>}

      {tail.length > 0 ? (
        <pre className="max-h-16 overflow-hidden whitespace-pre-wrap break-all rounded bg-raised px-2 py-1 font-mono text-[11px] text-faint">
          {tail.join("\n")}
        </pre>
      ) : null}
      {job.error ? <p className="whitespace-pre-wrap text-danger">{job.error}</p> : null}
    </div>
  );
}

export function AgentUnavailableRow({ agent, reason, onRun }: {
  agent: AgentInfo;
  reason: string;
  onRun(agentId: string, actionId: string): void;
}) {
  const action = primaryAgentAction(agent);
  const job = visibleAgentJob(agent);
  const running = Boolean(agent.job && !agent.job.done);
  return (
    <div role="listitem" className="rounded-lg px-2.5 py-2">
      <div className="flex min-w-0 items-center gap-2">
        <AgentMark agent={agent} className="h-6 w-6" fallbackToText={false} />
        <span className="min-w-0 flex-1">
          <span className="block truncate text-xs font-medium text-fg">{agent.label}</span>
          <span className="mt-0.5 block truncate text-[10px] text-faint">{agent.message || reason}</span>
        </span>
        {action && <AgentActionButton action={action} agentLabel={agent.label}
          disabled={running} onRun={actionId => onRun(agent.id, actionId)} />}
      </div>
      {job ? <AgentJobProgress job={job} /> : null}
    </div>
  );
}
