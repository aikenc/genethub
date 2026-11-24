import type { AgentInfo } from "@genehub/proto";
import type { Client } from "../protocol/client";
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
  updates: Partial<ReturnType<typeof useWorkbench.getState>> & { agents: AgentInfo[] },
) {
  const { agents, ...state } = updates;
  let client = ("client" in state ? state.client : useWorkbench.getState().client) ?? null;
  if (!client && agents.length) {
    client = { connectionState: "ready", act: async () => null } as unknown as Client;
    state.client = client;
  }
  if (client) {
    const publish = publishers.get(client) ?? fixtureAgentInventory(client, agents);
    publish(agents);
  }
  useWorkbench.setState(state);
}
