import type { SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { useMemo } from "react";

import { RecentSessions } from "../shell/ConversationRows";
import { usePickerSearch } from "../ui/ListLayout";

/**
 * A pick-one-session list that mirrors the sidebar's rows (status icon, title,
 * Agent, time, workspace) without its navigation duties: choosing a row is a
 * selection, not a jump. Used wherever a session is an input — forwarding, and
 * anything else that asks "which conversation".
 */
export function SessionPicker({
  sessions,
  workspaces,
  selectedId,
  onSelect,
  loading = false,
  emptyHint,
  excludeId,
}: {
  sessions: SessionSummary[];
  /** Workspace roster of the machine the sessions came from, same source. */
  workspaces: WorkspaceInfo[];
  selectedId: string | null;
  onSelect(sessionId: string): void;
  loading?: boolean;
  emptyHint: string;
  /** The session being forwarded from is not a destination for itself. */
  excludeId?: string;
}) {
  const { query, search } = usePickerSearch("搜索会话", sessions.length);

  const listed = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return sessions
      .filter((session) => session.id !== excludeId && !session.archived)
      .filter((session) => {
        if (!needle) return true;
        const project = workspaces.find((workspace) => workspace.id === session.workspaceId);
        return `${session.title ?? ""} ${project?.name ?? ""}`.toLowerCase().includes(needle);
      })
      .slice(0, 50)
      .map((session) => ({ ...session, unread: false }));
  }, [sessions, workspaces, excludeId, query]);

  return (
    <div>
      {search}
      {loading ? (
        <p className="mt-2 text-xs text-faint">正在读取目标机器的会话…</p>
      ) : listed.length > 0 ? (
        <div>
          <RecentSessions
            pick
            listLabel="目标会话"
            density="compact"
            sessions={listed}
            workspaces={workspaces}
            activeSessionId={selectedId}
            onPickSession={onSelect}
          />
        </div>
      ) : (
        <p className="mt-2 rounded-xl border border-line bg-raised/50 px-3 py-2 text-xs text-muted">
          {query ? "没有标题匹配的会话。" : emptyHint}
        </p>
      )}
    </div>
  );
}
