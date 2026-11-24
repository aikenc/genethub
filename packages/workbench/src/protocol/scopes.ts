import type { RegisteredViews } from "@genehub/proto/sync-types";
import { useCallback, useEffect, useState } from "react";
import type { ActionArgs, Client, RegisteredAction } from "./client";

type Scope = keyof RegisteredViews;

export function readScope<Name extends Scope>(client: Client, name: Name, query?: RegisteredViews[Name]["query"]) {
  return client.readObject<RegisteredViews[Name]["value"]>(name, query);
}

export function useScope<Name extends Scope>(client: Client | null, name: Name, query?: RegisteredViews[Name]["query"]) {
  type Value = RegisteredViews[Name]["value"];
  const key = JSON.stringify(query ?? null);
  const [current, setCurrent] = useState<{ client: Client; name: Name; key: string; value: Value }>();
  useEffect(() => client?.observeObject<Value>(name, value =>
    setCurrent({ client, name, key, value }), { query: JSON.parse(key) }), [client, name, key]);
  return current && current.client === client && current.name === name && current.key === key ? current.value : undefined;
}

export async function act<Name extends RegisteredAction>(client: Client | null, name: Name, args: ActionArgs<Name>) {
  if (!client) throw new Error("the workbench is not connected yet");
  return client.act(name, args);
}

export function useAction<Name extends RegisteredAction>(client: Client | null, name: Name) {
  return useCallback((args: ActionArgs<Name>) => act(client, name, args), [client, name]);
}
