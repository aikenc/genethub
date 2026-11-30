import { useEffect, useRef, type ReactNode } from "react";
import { createPortal } from "react-dom";

/** Shared overlay and close controls for a session action. */
export function SessionDialogFrame({
  titleId, title, subtitle, closeLabel, busy = false, size,
  initialFocus, onEscape, onClose, children,
}: {
  titleId: string;
  title: ReactNode;
  subtitle: ReactNode;
  closeLabel: string;
  busy?: boolean;
  size: string;
  initialFocus?: "close" | "deferred-close" | "checked-radio";
  onEscape?(): void;
  onClose(): void;
  children: ReactNode;
}) {
  const dialog = useRef<HTMLElement>(null);
  const close = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const dismiss = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || busy) return;
      event.preventDefault();
      (onEscape ?? onClose)();
    };
    document.addEventListener("keydown", dismiss);
    const focus = () => {
      const picked = initialFocus === "checked-radio"
        ? dialog.current?.querySelector<HTMLInputElement>('input[type="radio"]:checked:not(:disabled)')
        : null;
      (picked ?? close.current)?.focus();
    };
    if (initialFocus === "close") focus();
    const frame = initialFocus && initialFocus !== "close" ? window.requestAnimationFrame(focus) : null;
    return () => {
      document.removeEventListener("keydown", dismiss);
      if (frame !== null) window.cancelAnimationFrame(frame);
    };
  }, [busy, initialFocus, onEscape, onClose]);

  if (typeof document === "undefined") return null;
  return createPortal(
    <div className="fixed inset-0 z-[80] flex items-end justify-center bg-black/60 md:items-center md:p-4"
      onMouseDown={event => { if (event.target === event.currentTarget && !busy) onClose(); }}>
      <section ref={dialog} role="dialog" aria-modal="true" aria-labelledby={titleId}
        className={`flex ${size} w-full flex-col overflow-hidden rounded-t-2xl border border-line-strong bg-surface shadow-2xl md:rounded-2xl`}>
        <header className="flex items-center gap-3 border-b border-line px-4 py-3">
          <div className="min-w-0 flex-1">
            <h2 id={titleId} className="font-medium text-fg">{title}</h2>
            {subtitle}
          </div>
          <button ref={close} type="button" aria-label={closeLabel} disabled={busy} onClick={onClose}
            className="flex h-10 w-10 items-center justify-center rounded-full text-xl text-muted hover:bg-raised hover:text-fg disabled:opacity-50">
            ×
          </button>
        </header>
        {children}
      </section>
    </div>,
    document.body,
  );
}
