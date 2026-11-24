import { useSyncExternalStore } from "react";
import { useScope } from "../protocol/scopes";
import type { Client } from "../protocol/client";

const subscribe = (change: () => void) => {
  document.addEventListener("visibilitychange", change);
  return () => document.removeEventListener("visibilitychange", change);
};
const visible = () => document.visibilityState !== "hidden";

/** Stop observing processes when a panel or conversation is hidden. */
export function useProcessObservation(client: Client | null, enabled = true) {
  const visiblePage = useSyncExternalStore(subscribe, visible, () => false);
  return useScope(enabled && visiblePage ? client : null, "processes") ?? [];
}
