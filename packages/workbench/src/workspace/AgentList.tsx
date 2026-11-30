import { useState, type ReactNode } from "react";
import type { WorkspaceInfo, SessionSummary } from "@genehub/proto";
import { WorkspaceRow } from "../shell/ConversationRows";
import { projectFrontTime } from "../session/project-view";
import {
  buildAgentSpaceTree,
  type AgentSpaceTreeNode,
} from "./agent-space-tree";
import { agentActivity, useAgentActivities } from "./useAgentActivity";
import { catalogWorkspaceSessions } from "./directory";

/** Shared contact list and new-conversation picker. Expanding never selects an Agent. */
export function AgentList({
  workspaces,
  sessions = [],
  selectedId,
  onPick,
  query = "",
  density,
  deviceName = "",
  rootIds,
  memberIds,
  pick = false,
  listLabel = "项目列表",
}: {
  rootIds?: string[];
  memberIds?: string[];
  workspaces: WorkspaceInfo[];
  sessions?: SessionSummary[];
  selectedId?: string | null;
  onPick(id: string): void;
  query?: string;
  density: "comfortable" | "compact";
  deviceName?: string;
  /** Selection rows: same project list, without session activity or management. */
  pick?: boolean;
  listLabel?: string;
}) {
  const tree = buildAgentSpaceTree(workspaces);
  const activity = useAgentActivities();
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());
  const toggleExpand = (id: string) =>
    setExpanded((prev) => {
      const next = new Set(prev);
      next.has(id) ? next.delete(id) : next.add(id);
      return next;
    });
  const recent = (id: string) => activity.agents?.get(id)?.recent ??
    projectFrontTime(catalogWorkspaceSessions(sessions, id));
  const sorted = (nodes: AgentSpaceTreeNode[]) => [...nodes].sort((a, b) => recent(b.workspace.id) - recent(a.workspace.id) || a.workspace.name.localeCompare(b.workspace.name, "zh-CN") || a.workspace.id.localeCompare(b.workspace.id));
  const matching = (node: AgentSpaceTreeNode): AgentSpaceTreeNode[] => [
    node,
    ...node.children.flatMap(matching),
  ];
  const allRoots = [...tree.roots, ...tree.anomalies];
  const roots = rootIds ? allRoots.flatMap(matching).filter(node => rootIds.includes(node.workspace.id)) : allRoots;
  const term = query.trim().toLowerCase();
  const flatSearch = Boolean(term || memberIds);
  const visible = flatSearch ? roots.flatMap(matching).filter(({ workspace, breadcrumb }) =>
    (!memberIds || memberIds.includes(workspace.id)) && `${workspace.name} ${breadcrumb}`.toLowerCase().includes(term),
  ) : roots;
  const row = (node: AgentSpaceTreeNode): ReactNode => {
    const hasChildren = !flatSearch && node.children.length > 0;
    const isExpanded = expanded.has(node.workspace.id);
    return (
      <WorkspaceRow
        key={node.workspace.id}
        workspace={node.workspace}
        activity={agentActivity(activity, node.workspace.id)}
        breadcrumb={node.breadcrumb}
        relationAnomaly={tree.anomalies.includes(node)}
        active={selectedId === node.workspace.id}
        deviceName={deviceName}
        onPick={() => onPick(node.workspace.id)}
        density={density}
        pick={pick}
        childCount={hasChildren ? node.children.length : 0}
        expanded={isExpanded}
        onExpand={hasChildren ? () => toggleExpand(node.workspace.id) : undefined}
      >
        {hasChildren && isExpanded ? (
          <ul className="mt-1 space-y-1 border-l border-line/60 pl-3">
            {sorted(node.children).map((child) => row(child))}
          </ul>
        ) : null}
      </WorkspaceRow>
    );
  };
  return (
    <ul
      data-density={density}
      className="entity-list agent-list space-y-1"
      role={pick ? "listbox" : undefined}
      aria-label={listLabel}
    >
      {sorted(visible).map((node) => row(node))}
      {!visible.length && (
        <li className="px-4 py-8 text-sm text-muted">没有匹配的项目</li>
      )}
    </ul>
  );
}
