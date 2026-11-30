import type { KeyboardEvent } from "react";

export const controlTabStops =
  'button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex="-1"])';
export const formTabStops = `${controlTabStops}, select:not(:disabled), textarea:not(:disabled)`;
export const visibleTabStop = (element: HTMLElement) => !element.hasAttribute("hidden");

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
