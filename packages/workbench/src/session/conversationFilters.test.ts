import type { SessionSummary, WorkspaceInfo } from "@genehub/proto";
import { describe, expect, it } from "vitest";
import { catalogWorkspaceSessions } from "../workspace/directory";
import {
  SYSTEM_STARTED_LABEL,
  isDefaultConversationSession,
  matchesConversationArchive,
} from "./conversationFilters";

const workspace = (id: string, parentWorkspaceId?: string) =>
  ({ id, agentSpace: parentWorkspaceId ? { parentWorkspaceId } : undefined }) as unknown as WorkspaceInfo;

const session = (patch: Partial<SessionSummary>) =>
  ({ id: "s", workspaceId: "w", status: "idle", ...patch }) as unknown as SessionSummary;

const workspaces = [workspace("w"), workspace("child", "w")];

describe("confirmed conversation scopes", () => {
  it("includes unarchived sessions in the current view", () => {
    const current = session({ archived: false });
    expect(matchesConversationArchive(current, false, true)).toBe(true);
    expect(matchesConversationArchive(current, true, false)).toBe(false);
  });

  it("keeps work that still needs attention in a view that asks for it", () => {
    const pending = session({ archived: true, status: "waiting" });
    expect(matchesConversationArchive(pending, false, true)).toBe(true);
    expect(matchesConversationArchive(pending, false, false)).toBe(false);
  });

  it("keeps system and member sessions available in their own project histories", () => {
    const front = session({ id: "front" });
    const member = session({ id: "member", workspaceId: "child" });
    const system = session({ id: "system", labels: [SYSTEM_STARTED_LABEL] });
    const source = [front, member, system];
    expect(catalogWorkspaceSessions(source, "child")).toEqual([member]);
    expect(catalogWorkspaceSessions(source, "w")).toEqual([front, system]);
  });

  it("still separates archived from live sessions", () => {
    const archived = session({ archived: true });
    expect(matchesConversationArchive(archived, false, true)).toBe(false);
    expect(matchesConversationArchive(archived, true, false)).toBe(true);
  });
});

describe("default session view inclusion", () => {
  it("includes a human session in a project root", () => {
    expect(isDefaultConversationSession(session({}), workspaces[0])).toBe(true);
  });

  it("excludes a system-started session even when it lives in a project root", () => {
    expect(isDefaultConversationSession(session({ labels: [SYSTEM_STARTED_LABEL] }), workspaces[0])).toBe(false);
  });

  it("excludes any session in a child Space", () => {
    expect(isDefaultConversationSession(session({ workspaceId: "child" }), workspaces[1])).toBe(false);
    expect(isDefaultConversationSession(session({ workspaceId: "child", labels: [SYSTEM_STARTED_LABEL] }), workspaces[1])).toBe(false);
  });

  it("excludes a session whose workspace is not in the catalogue", () => {
    expect(isDefaultConversationSession(session({ workspaceId: "missing" }), undefined)).toBe(false);
  });
});
