import type { WorkspaceInfo } from "@genehub/proto";

export interface AgentSpaceTreeNode {
  workspace: WorkspaceInfo;
  children: AgentSpaceTreeNode[];
  breadcrumb: string;
}

export interface AgentSpaceTree {
  roots: AgentSpaceTreeNode[];
  /** Corrupt/missing relationships are visible but never mixed into a valid tree. */
  anomalies: AgentSpaceTreeNode[];
  breadcrumbById: Record<string, string>;
  projectRootById: Record<string, string>;
}

const byName = (left: WorkspaceInfo, right: WorkspaceInfo) =>
  left.name.localeCompare(right.name, undefined, { sensitivity: "base", numeric: true });

/**
 * The one defensive Parent projection shared by every Workspace picker.
 *
 * Kernel writes reject missing parents and cycles. Stored data can still come
 * from an older/corrupt build, so UI readers isolate those nodes instead of
 * recursing forever or pretending they are healthy project roots.
 */
export function buildAgentSpaceTree(workspaces: WorkspaceInfo[]): AgentSpaceTree {
  const byId = new Map(workspaces.map((workspace, index) => [workspace.id, { workspace, index }]));
  const validity = new Map<string, boolean>();
  const valid = (workspaceId: string): boolean => {
    const known = validity.get(workspaceId);
    if (known !== undefined) return known;
    const workspace = byId.get(workspaceId)?.workspace;
    if (!workspace) return false;
    // A path that reaches a node still on its own ancestor walk is invalid.
    validity.set(workspaceId, false);
    const parent = workspace.agentSpace?.parentWorkspaceId;
    const confirmed = !parent || valid(parent);
    validity.set(workspaceId, confirmed);
    return confirmed;
  };

  for (const workspace of workspaces) valid(workspace.id);

  const members = new Map<string, WorkspaceInfo[]>();
  for (const workspace of workspaces) {
    if (!validity.get(workspace.id)) continue;
    const parent = workspace.agentSpace?.parentWorkspaceId;
    if (!parent) continue;
    const children = members.get(parent);
    if (children) children.push(workspace);
    else members.set(parent, [workspace]);
  }

  const breadcrumbById: Record<string, string> = {};
  const projectRootById: Record<string, string> = {};
  const makeNode = (workspace: WorkspaceInfo, parentPath: string | null, projectRootId: string): { node: AgentSpaceTreeNode; priority: number } => {
    const breadcrumb = parentPath !== null ? `${parentPath} / ${workspace.name}` : workspace.name;
    breadcrumbById[workspace.id] = breadcrumb;
    projectRootById[workspace.id] = projectRootId;
    let priority = byId.get(workspace.id)!.index;
    const children: AgentSpaceTreeNode[] = [];
    for (const child of (members.get(workspace.id) ?? []).sort(byName)) {
      const entry = makeNode(child, breadcrumb, projectRootId);
      priority = Math.min(priority, entry.priority);
      children.push(entry.node);
    }
    return { node: { workspace, children, breadcrumb }, priority };
  };
  // Use the caller's activity order for projects and stable names for children.
  const roots = workspaces.filter(workspace =>
    validity.get(workspace.id) && !workspace.agentSpace?.parentWorkspaceId)
    .map(workspace => makeNode(workspace, null, workspace.id))
    .sort((left, right) => left.priority - right.priority)
    .map(({ node }) => node);
  const anomalies = workspaces
    .filter((workspace) => !validity.get(workspace.id))
    .sort(byName)
    .map((workspace) => {
      const breadcrumb = `关系异常 / ${workspace.name}`;
      breadcrumbById[workspace.id] = breadcrumb;
      projectRootById[workspace.id] = workspace.id;
      return { workspace, children: [], breadcrumb };
    });
  return { roots, anomalies, breadcrumbById, projectRootById };
}

/** A picker checks many candidates against the same confirmed relationships. */
export function descendantCheck(workspaces: WorkspaceInfo[]) {
  const parents = new Map(workspaces.map(space => [space.id, space.agentSpace?.parentWorkspaceId]));
  return (descendant: string, ancestor: string): boolean => {
    const seen = new Set<string>();
    for (let parent = parents.get(descendant); parent && !seen.has(parent); parent = parents.get(parent)) {
      if (parent === ancestor) return true;
      seen.add(parent);
    }
    return false;
  };
}
