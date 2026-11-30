import { useEffect, useRef } from "react";
import { SessionDialogFrame } from "../session/SessionDialogFrame";

import { useSessionSummary, useWorkbench } from "../session/store";
import { ProcessesPanel } from "./ProcessesPanel";

export function SessionProcessesDialog({
  sessionId,
  onClose,
}: {
  sessionId: string;
  onClose(): void;
}) {
  const close = useRef<HTMLButtonElement>(null);
  const workspaceId = useWorkbench(state => state.activeWorkspaceId);
  const title = useSessionSummary(sessionId, workspaceId ?? undefined)?.title ?? "这个会话";

  useEffect(() => {
    const dismiss = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      onClose();
    };
    document.addEventListener("keydown", dismiss);
    const frame = window.requestAnimationFrame(() => close.current?.focus());
    return () => {
      document.removeEventListener("keydown", dismiss);
      window.cancelAnimationFrame(frame);
    };
  }, [onClose]);

  return (
    <SessionDialogFrame
      titleId="session-processes-title"
      title="会话的后台进程"
      subtitle={<p className="truncate text-xs text-faint">{title} · 只显示这个会话留下的进程</p>}
      closeLabel="关闭会话后台进程"
      size="h-[min(82dvh,38rem)] max-w-3xl"
      closeRef={close}
      onClose={onClose}
    >
      <div className="min-h-0 flex-1">
        <ProcessesPanel sessionId={sessionId} />
      </div>
    </SessionDialogFrame>
  );
}
