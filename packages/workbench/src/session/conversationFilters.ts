import type { SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { hasCurrentWork } from "./attention";

/** Mirrors the daemon's SESSION_STARTED_LABEL. */
export const SYSTEM_STARTED_LABEL = "系统发起";

/** A system-started session is internal even when its Space is a project root. */
export function isSystemStarted(session: SessionSummary): boolean {
  return Boolean(session.labels?.includes(SYSTEM_STARTED_LABEL));
}

/** The default session view shows human front conversations only: a project
 * root Space, and not a session another session started. */
export function isDefaultConversationSession(session: SessionSummary, workspace?: WorkspaceInfo): boolean {
  return workspace !== undefined && !workspace.agentSpace?.parentWorkspaceId && !isSystemStarted(session);
}
export function matchesConversationArchive(session: SessionSummary, archived: boolean, keepCurrentWork: boolean) {
  return session.archived === archived || keepCurrentWork && hasCurrentWork(session);
}
