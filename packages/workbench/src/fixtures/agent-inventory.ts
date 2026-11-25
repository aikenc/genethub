import { catalogSources } from "../protocol/scopes";
import type { AgentInfo, SessionSummary, WorkspaceInfo } from "@genehub/proto";
import type { Client } from "../protocol/client";
import { catalogSourceSnapshot, notifyCatalogSource, sessionObject, type MachineSummary } from "../workspace/directory";
import { hasCurrentWork } from "../session/attention";
import { useWorkbench } from "../session/store";

type Change = (value: AgentInfo[], initial: boolean) => void;
const publishers = new WeakMap<Client, (agents: AgentInfo[]) => void>();

/** Give a synthetic client the same snapshot and subscriber contract as a scope. */
export function fixtureAgentInventory(client: Client, initial: AgentInfo[] = []) {
  let agents = initial;
  const upstream = client.watchScope?.bind(client);
  const listeners = new Set<Change>();
  let stop: (() => void) | undefined;
  function publish(value: AgentInfo[], initial = false) {
    agents = value;
    for (const listener of listeners) listener(value, initial);
  }
  client.watchScope = ((
    scope: string, options?: Parameters<Client["watchScope"]>[1],
  ) => {
    if (scope !== "agents") return upstream?.(scope, options) ??
      { snapshot: () => undefined, subscribe: () => () => {} };
    return {
      snapshot: () => agents,
      subscribe(listener: Change) {
        listeners.add(listener);
        if (listeners.size === 1) stop = upstream?.(scope, options).subscribe(publish as never);
        return () => {
          listeners.delete(listener);
          if (!listeners.size) stop?.();
        };
      },
    };
  }) as Client["watchScope"];
  publishers.set(client, publish);
  return publish;
}

/** Set UI state and publish the associated machine facts from a fixture scope. */
export function setAgentFixtureState(
  updates: WorkbenchFixture & { agents: AgentInfo[]; workspaces?: WorkspaceInfo[] },
) {
  const { agents, workspaces, ...state } = updates;
  let client = ("client" in state ? state.client : useWorkbench.getState().client) ?? null;
  if (!client && (agents.length || workspaces?.length)) {
    client = { connectionState: "ready", act: async () => null } as unknown as Client;
    state.client = client;
  }
  if (client) {
    const publish = publishers.get(client) ?? fixtureAgentInventory(client, agents);
    publish(agents);
    if (workspaces) publishWorkspaceFixture(client, workspaces);
  }
  setWorkbenchFixture(state);
}

/** Publish synthetic facts through the same selector used by the Workbench. */
export function publishCatalogFixture(
  client: Client, updates: Partial<Pick<MachineSummary, "activeSessionKeys" | "sessions" | "workspaces">>,
) {
  const previous = catalogSourceSnapshot(client);
  const observedAt = new Date().toISOString();
  const row: MachineSummary = {
    target: { id: client.identity?.machineId ?? "test-machine", label: "Fixture", kind: "local" },
    state: "ready", stateSource: "daemon", activityComplete: true,
    observedAt, updatedAt: observedAt, catalogRevision: 1,
    sessions: [], workspaces: [],
    ...previous,
    ...updates,
  };
  if (updates.sessions && !updates.activeSessionKeys) {
    row.activeSessionKeys = new Set(updates.sessions.filter(session => hasCurrentWork(session, updates.sessions)).map(session => sessionObject(session.workspaceId, session.id)));
  }
  catalogSources.set(client, {
    current: row,
    confirm(summary, revision) {
      const previous = catalogSourceSnapshot(client) ?? row;
      const key = sessionObject(summary.workspaceId, summary.id);
      if (revision <= (previous.pointChecks?.get(key)?.revision ?? -1)) return false;
      publishCatalogFixture(client, { sessions: [...previous.sessions.filter(item => item.id !== summary.id), summary] });
      const current = catalogSourceSnapshot(client)!;
      notifyCatalogSource(client, { ...current, pointChecks: new Map(current.pointChecks).set(key, { revision, at: Date.now() }) });
      return true;
    },
  });
  notifyCatalogSource(client, row);
  return row;
}

export function publishWorkspaceFixture(client: Client, workspaces: WorkspaceInfo[]) {
  publishCatalogFixture(client, { workspaces });
}

export function setWorkspaceFixtureState(updates: WorkbenchFixture & { workspaces: WorkspaceInfo[] }) {
  const { workspaces, ...state } = updates;
  const client = ("client" in state ? state.client : useWorkbench.getState().client) ?? null;
  if (!client) throw new Error("workspace fixture requires a client");
  publishWorkspaceFixture(client, workspaces);
  setWorkbenchFixture(state);
}

type WorkbenchFixture = Partial<ReturnType<typeof useWorkbench.getState>> & { sessions?: SessionSummary[] };

export function setWorkbenchFixture({ sessions, ...state }: WorkbenchFixture) {
  const client = "client" in state ? state.client : useWorkbench.getState().client;
  if (client && sessions) publishCatalogFixture(client, { sessions });
  useWorkbench.setState(state);
}
