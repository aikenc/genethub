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
  byId: ReadonlyMap<string, WorkspaceInfo>;
  breadcrumbById: Record<string, string>;
  projectRootById: Record<string, string>;
}

const byName = (left: WorkspaceInfo, right: WorkspaceInfo) =>
  left.name.localeCompare(right.name, undefined, { sensitivity: "base", numeric: true });

const trees = new WeakMap<WorkspaceInfo[], AgentSpaceTree>();

/**
 * The one defensive Parent projection shared by every Workspace picker.
 *
 * Kernel writes reject missing parents and cycles. Stored data can still come
 * from an older/corrupt build, so UI readers isolate those nodes instead of
 * recursing forever or pretending they are healthy project roots.
 */
export function buildAgentSpaceTree(workspaces: WorkspaceInfo[]): AgentSpaceTree {
  const existing = trees.get(workspaces);
  if (existing) return existing;
  const byId = new Map(workspaces.map(workspace => [workspace.id, workspace]));
  const order = new Map(workspaces.map((workspace, index) => [workspace, index]));
  const childrenByParent = new Map<string, WorkspaceInfo[]>();
  for (const workspace of workspaces) {
    const parent = workspace.agentSpace?.parentWorkspaceId;
    if (!parent) continue;
    const children = childrenByParent.get(parent);
    if (children) children.push(workspace);
    else childrenByParent.set(parent, [workspace]);
  }

  const breadcrumbById: Record<string, string> = {};
  const projectRootById: Record<string, string> = {};
  const reached = new Set<WorkspaceInfo>();
  const makeNode = (workspace: WorkspaceInfo, parentPath: string | null, projectRootId: string): { node: AgentSpaceTreeNode; priority: number } => {
    const breadcrumb = parentPath !== null ? `${parentPath} / ${workspace.name}` : workspace.name;
    breadcrumbById[workspace.id] = breadcrumb;
    projectRootById[workspace.id] = projectRootId;
    reached.add(workspace);
    let priority = order.get(workspace)!;
    const children: AgentSpaceTreeNode[] = [];
    for (const child of (childrenByParent.get(workspace.id) ?? []).sort(byName)) {
      if (reached.has(child)) continue;
      const entry = makeNode(child, breadcrumb, projectRootId);
      priority = Math.min(priority, entry.priority);
      children.push(entry.node);
    }
    return { node: { workspace, children, breadcrumb }, priority };
  };
  // Use the caller's activity order for projects and stable names for children.
  const roots = workspaces.filter(workspace => !workspace.agentSpace?.parentWorkspaceId)
    .map(workspace => makeNode(workspace, null, workspace.id))
    .sort((left, right) => left.priority - right.priority)
    .map(({ node }) => node);
  const anomalies = workspaces
    .filter(workspace => !reached.has(workspace))
    .sort(byName)
    .map((workspace) => {
      const breadcrumb = `关系异常 / ${workspace.name}`;
      breadcrumbById[workspace.id] = breadcrumb;
      projectRootById[workspace.id] = workspace.id;
      return { workspace, children: [], breadcrumb };
    });
  const tree = { roots, anomalies, byId, breadcrumbById, projectRootById };
  trees.set(workspaces, tree);
  return tree;
}

/** A picker checks many candidates against the same confirmed relationships. */
export function descendantCheck(workspaces: WorkspaceInfo[]) {
  const { byId } = buildAgentSpaceTree(workspaces);
  const parentOf = (id: string) => byId.get(id)?.agentSpace?.parentWorkspaceId;
  return (descendant: string, ancestor: string): boolean => {
    const seen = new Set<string>();
    for (let parent = parentOf(descendant); parent && !seen.has(parent); parent = parentOf(parent)) {
      if (parent === ancestor) return true;
      seen.add(parent);
    }
    return false;
  };
}
