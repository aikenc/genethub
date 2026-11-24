import { usePageVisible, useScope } from "../protocol/scopes";
import type { Client } from "../protocol/client";

/** Stop observing processes when a panel or conversation is hidden. */
export function useProcessObservation(client: Client | null, enabled = true) {
  const visiblePage = usePageVisible();
  return useScope(enabled && visiblePage ? client : null, "processes") ?? [];
}
