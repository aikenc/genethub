import type { SessionSummary } from "@genehub/proto";
import { useMemo } from "react";
import { catalogLoaded, catalogUnavailable, useCatalog, useWorkbench } from "../session/store";
import { sessionObject, type MachineSummary } from "./directory";
import { sessionAttention } from "../session/attention";

type Activity = { count: number; recent: number; pending: number; running: boolean; ownRunning: boolean; teamRunning: boolean; tasks: boolean; blocked: boolean; label: string };
const noSessions: Activity = { count: 0, recent: 0, pending: 0, running: false, ownRunning: false, teamRunning: false, tasks: false, blocked: false, label: "" };
const aggregates = new WeakMap<SessionSummary[], [MachineSummary["sessions"], MachineSummary["activeSessionKeys"], Map<string, Activity>]>();

function summarize(sessions: SessionSummary[], { sessions: published, activeSessionKeys }: MachineSummary) {
  const cached = aggregates.get(sessions);
  if (cached?.[0] === published && cached[1] === activeSessionKeys) return cached[2];
  const canonical = new Set(published);
  const agents = new Map<string, Activity>();
  for (const session of sessions) {
    const published = canonical.has(session);
    if (published && !activeSessionKeys?.has(sessionObject(session.workspaceId, session.id))) continue;
    const facts = sessionAttention(session);
    if (!published && !facts.kind) continue;
    if (session.archived && !(facts.inProgress || facts.pending || facts.blocked)) continue;
    const activity = agents.get(session.workspaceId) ?? { ...noSessions };
    activity.count++;
    activity.recent = Math.max(activity.recent, session.messagePreview?.atMs ?? session.updatedAtMs);
    activity.running ||= facts.running;
    activity.ownRunning ||= facts.running && !session.labels?.includes("系统发起");
    activity.teamRunning ||= facts.running && !!session.labels?.includes("系统发起");
    activity.tasks ||= facts.inProgress;
    activity.blocked ||= facts.blocked;
    activity.pending += facts.pending;
    agents.set(session.workspaceId, activity);
  }
  for (const activity of agents.values()) {
    activity.label = [activity.pending ? `待你处理 ${activity.pending}` : "", activity.ownRunning && activity.teamRunning ? "会话与小队执行中" : activity.teamRunning ? "小队执行中" : activity.ownRunning ? "Agent 处理中" : activity.blocked ? "有任务受阻" : activity.tasks ? "有任务进行中" : ""].filter(Boolean).join(" · ");
  }
  aggregates.set(sessions, [published, activeSessionKeys, agents]);
  return agents;
}

export function useAgentActivities() {
  const ready = useWorkbench(s => s.connection === "ready");
  const sessions = useWorkbench(s => s.sessions);
  const catalog = useCatalog();
  const loaded = catalogLoaded(catalog), error = catalogUnavailable(catalog), complete = Boolean(catalog?.activityComplete);
  return useMemo(() => ({ sessions: loaded ? sessions : undefined, agents: catalog?.activityComplete ? summarize(sessions, catalog) : null, complete, error: error || !ready }), [sessions, catalog, complete, loaded, error, ready]);
}

export function useAgentActivity(workspaceId: string) {
  const snapshot = useAgentActivities();
  const activity = snapshot.agents?.get(workspaceId) ?? (snapshot.complete ? noSessions : undefined);
  return { ...activity, partial: !snapshot.complete, error: snapshot.error };
}
