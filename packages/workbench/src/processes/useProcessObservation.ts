import { usePageVisible, useScopeHandle } from "../protocol/scopes";
import type { Client } from "../protocol/client";

/** Stop observing processes when a panel or conversation is hidden. */
export function useProcessObservation(client: Client | null, enabled = true) {
  const visiblePage = usePageVisible();
  const { value, refresh } = useScopeHandle(enabled && visiblePage ? client : null, "processes");
  return { processes: value ?? [], refresh };
}
