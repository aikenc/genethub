import type { RegisteredViews } from "@genehub/proto/sync-types";
import { useCallback, useMemo, useSyncExternalStore } from "react";
import { scopeValue } from "./sync";
import type { ActionArgs, Client, RegisteredAction } from "./client";

type Scope = keyof RegisteredViews;

export function readScope<Name extends Scope>(client: Client, name: Name, query?: RegisteredViews[Name]["query"]) {
  return client.readObject<RegisteredViews[Name]["value"]>(name, query);
}

const absent = {
  snapshot: () => undefined,
  subscribe: () => () => {},
};

export function useScope<Name extends Scope>(client: Client | null, name: Name, query?: RegisteredViews[Name]["query"]) {
  type Value = RegisteredViews[Name]["value"];
  const key = JSON.stringify(query ?? null);
  const subscription = useMemo(() => client?.watchScope(name, { query: JSON.parse(key) }) ?? absent, [client, name, key]);
  const objects = useSyncExternalStore(subscription.subscribe, subscription.snapshot, absent.snapshot);
  return useMemo(() => objects && !objects.has("error") ? scopeValue<Value>(name, objects) : undefined, [name, objects]);
}

export async function act<Name extends RegisteredAction>(client: Client | null, name: Name, args: ActionArgs<Name>) {
  if (!client) throw new Error("the workbench is not connected yet");
  return client.act(name, args);
}

export function useAction<Name extends RegisteredAction>(client: Client | null, name: Name) {
  return useCallback((args: ActionArgs<Name>) => act(client, name, args), [client, name]);
}
