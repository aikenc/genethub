import type { BackgroundProcess } from "@genehub/proto";
import { useEffect } from "react";
import { useWorkbench } from "../session/store";

/** Process work is needed only while a panel or the active conversation shows it. */
export function useProcessObservation(enabled = true): void {
  const client = useWorkbench(state => state.client);
  useEffect(() => {
    if (!enabled || !client) return;
    let stop: (() => void) | undefined;
    const visibility = () => {
      if (document.visibilityState === "hidden") {
        stop?.();
        stop = undefined;
      } else {
        stop ??= client.observeObject<BackgroundProcess[]>("processes", rows => {
          if (useWorkbench.getState().client === client) {
            useWorkbench.setState({ backgroundProcesses: rows });
          }
        });
      }
    };
    document.addEventListener("visibilitychange", visibility);
    visibility();
    return () => {
      document.removeEventListener("visibilitychange", visibility);
      stop?.();
    };
  }, [client, enabled]);
}
