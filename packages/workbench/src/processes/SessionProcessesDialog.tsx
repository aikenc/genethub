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
  const workspaceId = useWorkbench(state => state.activeWorkspaceId);
  const title = useSessionSummary(sessionId, workspaceId ?? undefined)?.title ?? "这个会话";

  return (
    <SessionDialogFrame
      titleId="session-processes-title"
      title="会话的后台进程"
      subtitle={<p className="truncate text-xs text-faint">{title} · 只显示这个会话留下的进程</p>}
      closeLabel="关闭会话后台进程"
      size="h-[min(82dvh,38rem)] max-w-3xl"
      initialFocus="deferred-close"
      onClose={onClose}
    >
      <div className="min-h-0 flex-1">
        <ProcessesPanel sessionId={sessionId} />
      </div>
    </SessionDialogFrame>
  );
}
