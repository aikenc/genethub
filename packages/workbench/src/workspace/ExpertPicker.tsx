import { ListSearch } from "../ui/ListLayout";
import { useState } from "react";
import { useSessions, useWorkspaces } from "../session/store";
import { AgentList } from "./AgentList";
import { WorkspaceDetailsDialog } from "./WorkspaceDetailsDialog";

export function ExpertPickerDialog({ selectedId, onPick, onClose, onCreate, allowedIds, allowNone = false, noneLabel = "不限项目", title = "选择项目" }: {
  selectedId?: string; onPick(id: string): void; onClose(): void; onCreate?(): void;
  allowedIds?: string[]; allowNone?: boolean; noneLabel?: string; title?: string;
}) {
  const sessions = useSessions();
  const workspaces = useWorkspaces();
  const [query, setQuery] = useState("");
  return <WorkspaceDetailsDialog title={title} onClose={onClose}><section aria-label="选择项目" className="flex min-h-0 flex-col rounded-xl border border-line p-2">
    {onCreate && <p className="mb-2 text-xs text-muted">从当前项目列表开始，选择或新建文件夹作为新项目。</p>}
    {onCreate && <button type="button" className="mb-2 min-h-11 rounded-lg bg-accent px-3 text-sm text-white" onClick={onCreate}>新建项目</button>}
    <div className="mb-2"><ListSearch label="搜索项目" value={query} onChange={setQuery}/></div>
    {allowNone && <button type="button" className="min-h-11 w-full rounded-lg px-3 text-left text-sm hover:bg-raised" onClick={() => onPick("")}>{noneLabel}</button>}
    <div className="max-h-64 min-h-0 overflow-y-auto"><AgentList workspaces={workspaces} sessions={sessions} memberIds={allowedIds} selectedId={selectedId} density="comfortable" query={query} onPick={onPick} /></div>
  </section></WorkspaceDetailsDialog>;
}
