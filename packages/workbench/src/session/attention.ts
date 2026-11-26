import type { SessionSummary } from "@genehub/proto";

export type AttentionFilter = "all" | "pending" | "running" | "blocked" | "unread";
export const attentionFilters: readonly [AttentionFilter, string][] = [
  ["all", "全部"], ["running", "进行中"], ["unread", "未读"],
];

export function canHandleInteraction(session: SessionSummary): boolean {
  return !session.unsupported && session.imported?.continuation !== "readOnly" && !session.historyOnly;
}

/** An actionable request belongs to the conversation that holds it. */
function pendingCount(session: SessionSummary): number {
  const count = session.interactionSummary?.count ?? 0;
  return count > 0 && canHandleInteraction(session) ? count : 0;
}

export function pendingSessions(sources: readonly SessionSummary[]): SessionSummary[] {
  return [...new Map(sources.filter(source => pendingCount(source) > 0).map(source => [source.id, source])).values()];
}

function sessionWork(session: SessionSummary) {
  const running = session.status === "running";
  const blocked = session.status === "failed";
  const coordination = session.coordination;
  const coordinating = Boolean(coordination?.active || coordination?.pending || coordination?.ready || coordination?.unknown);
  return { pending: pendingCount(session), running, blocked, inProgress: running || session.status === "waiting" || coordinating };
}

export function sessionAttention(session: SessionSummary) {
  const facts = sessionWork(session);
  const { pending, blocked, running, inProgress } = facts;
  const { coordination } = session;
  const paused = session.inputSummary?.paused === true;
  const collaboration = !coordination ? "" : coordination.stale || coordination.unknown > 0
    ? "协作状态待核对" : coordination.pending > 0 ? `等待协作 ${coordination.pending} 项`
    : coordination.ready > 0 ? "结果待处理" : coordination.active ? "任务待继续" : "";
  const activity = running ? "Agent 处理中" : "";
  const waiting = !pending && session.status === "waiting"
    ? session.interactionSummary ? "等待继续执行" : "等待交互 · 待核对"
    : "";
  const attention = pending ? `待你处理${pending > 1 ? ` ${pending}` : ""}` : "";
  const label = [attention, blocked ? "运行异常" : "", paused ? "已暂停" : "", activity, waiting, collaboration]
    .filter(Boolean).join(" · ");
  return {
    ...facts,
    label,
    kind: pending ? "pending" : blocked ? "blocked" : running ? "running" : inProgress ? "task" : null,
  } as const;
}

export function matchesAttention(session: SessionSummary, filter: AttentionFilter, unread: boolean) {
  if (filter === "all") return true;
  if (filter === "unread") return unread;
  if (filter === "pending") return pendingCount(session) > 0;
  return filter === "blocked" ? session.status === "failed" : hasCurrentWork(session);
}

export function hasCurrentWork(session: SessionSummary) {
  const { inProgress, pending, blocked } = sessionWork(session);
  return inProgress || pending > 0 || blocked;
}
