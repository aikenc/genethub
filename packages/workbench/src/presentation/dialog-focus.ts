import { useLayoutEffect, type KeyboardEvent, type RefObject } from "react";

export const controlTabStops =
  'button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex="-1"])';
export const formTabStops = `${controlTabStops}, select:not(:disabled), textarea:not(:disabled)`;
export const visibleTabStop = (element: HTMLElement) => !element.hasAttribute("hidden");
export const laidOutTabStop = (element: HTMLElement) => element.getClientRects().length > 0;

export function useDialogFocus(dialog: RefObject<HTMLElement>, open = true) {
  useLayoutEffect(() => {
    if (!open) return;
    const previous = document.activeElement;
    dialog.current?.querySelector<HTMLButtonElement>("button")?.focus();
    return () => { if (previous instanceof HTMLElement && previous.isConnected) previous.focus(); };
  }, [dialog, open]);
}


/** Wrap sequential focus at the boundaries of a dialog. */
export function cycleDialogTab(
  event: KeyboardEvent<HTMLElement>, selector: string, accepts?: (element: HTMLElement) => boolean,
) {
  if (event.key !== "Tab") return;
  const stops = Array.from(event.currentTarget.querySelectorAll<HTMLElement>(selector)).filter(
    element => accepts?.(element) !== false,
  );
  const from = event.shiftKey ? stops[0] : stops.at(-1);
  if (!from || document.activeElement !== from) return;
  event.preventDefault();
  (event.shiftKey ? stops.at(-1) : stops[0])?.focus();
}
