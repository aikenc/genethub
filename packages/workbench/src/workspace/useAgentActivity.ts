import type { SessionSummary } from "@genehub/proto";
import { useMemo } from "react";
import { catalogLoaded, catalogUnavailable, useCatalog, useWorkbench } from "../session/store";
import { sessionObject, type MachineSummary } from "./directory";
import { sessionAttention } from "../session/attention";
import { isSystemStarted } from "../session/conversationFilters";
import { sessionLatest } from "../session/session-order";

type Activity = { count: number; recent: number; pending: number; running: boolean; ownRunning: boolean; teamRunning: boolean; tasks: boolean; blocked: boolean; label: string };
const noSessions: Activity = { count: 0, recent: 0, pending: 0, running: false, ownRunning: false, teamRunning: false, tasks: false, blocked: false, label: "" };
const aggregates = new WeakMap<SessionSummary[], [MachineSummary["activeSessionKeys"], Map<string, Activity>]>();

function summarize(sessions: SessionSummary[], { activeSessionKeys }: MachineSummary) {
  const cached = aggregates.get(sessions);
  if (cached && cached[0] === activeSessionKeys) return cached[1];
  const agents = new Map<string, Activity>();
  for (const session of sessions) {
    if (!activeSessionKeys?.has(sessionObject(session.workspaceId, session.id))) continue;
    const facts = sessionAttention(session);
    if (session.archived && !(facts.inProgress || facts.pending || facts.blocked)) continue;
    const activity = agents.get(session.workspaceId) ?? { ...noSessions };
    activity.count++;
    activity.recent = Math.max(activity.recent, sessionLatest(session));
    activity.running ||= facts.running;
    activity.ownRunning ||= facts.running && !isSystemStarted(session);
    activity.teamRunning ||= facts.running && isSystemStarted(session);
    activity.tasks ||= facts.inProgress;
    activity.blocked ||= facts.blocked;
    activity.pending += facts.pending;
    agents.set(session.workspaceId, activity);
  }
  for (const activity of agents.values()) {
    activity.label = [activity.pending ? `待你处理 ${activity.pending}` : "", activity.ownRunning && activity.teamRunning ? "会话与小队执行中" : activity.teamRunning ? "小队执行中" : activity.ownRunning ? "Agent 处理中" : activity.blocked ? "有任务受阻" : activity.tasks ? "有任务进行中" : ""].filter(Boolean).join(" · ");
  }
  aggregates.set(sessions, [activeSessionKeys, agents]);
  return agents;
}

export function useAgentActivities() {
  const ready = useWorkbench(s => s.connection === "ready");
  const catalog = useCatalog();
  const sessions = catalog?.sessions;
  const loaded = catalogLoaded(catalog), error = catalogUnavailable(catalog), complete = Boolean(catalog?.activityComplete);
  return useMemo(() => ({ sessions: loaded ? sessions : undefined, agents: catalog?.activityComplete ? summarize(catalog.sessions, catalog) : null, complete, error: error || !ready }), [sessions, catalog, complete, loaded, error, ready]);
}

export function agentActivity(snapshot: ReturnType<typeof useAgentActivities>, workspaceId: string) {
  const activity = snapshot.agents?.get(workspaceId) ?? (snapshot.complete ? noSessions : undefined);
  return { ...activity, partial: !snapshot.complete, error: snapshot.error };
}
