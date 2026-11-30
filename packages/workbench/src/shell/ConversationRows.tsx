import { EntityAvatar, EntityText } from "../ui/EntityIdentity";
import type {
  SessionSummary,
  WorkspaceInfo,
} from "@genehub/proto";
import { useContext, useEffect, useRef, useState, type ReactNode } from "react";

import { sessionAttention } from "../session/attention";
import { Hand, Loader2 } from "lucide-react";
import { pointCheckedAt } from "../workspace/directory";
import { catalogUnavailable, useCatalog, useWorkbench } from "../session/store";
import { orderSessions, sessionLatest } from "../session/session-order";
import { relativeTime } from "../ui/relativeTime";
import type { agentActivity } from "../workspace/useAgentActivity";
import { AgentDetailsEnvironment } from "../workspace/AgentDetails";
import { AgentAvatar } from "../workspace/AgentAvatar";
import { SessionStatusIcon } from "./SessionStatusIcon";
import { buildAgentSpaceTree } from "../workspace/agent-space-tree";

/** Every workspace, with its conversations under it. */
export function WorkspaceRow({
  workspace,
  activity,
  breadcrumb,
  relationAnomaly,
  active,
  deviceName,
  onPick,
  children,
  pick = false,
  density = "auto",
  expanded,
  onExpand,
  childCount = 0,
}: {
  /** Same row identity as the project list, used only to choose a project. */
  pick?: boolean;
  density?: "auto" | "comfortable" | "compact";
  expanded?: boolean;
  onExpand?(): void;
  childCount?: number;
  workspace: WorkspaceInfo;
  activity: ReturnType<typeof agentActivity>;
  breadcrumb: string;
  relationAnomaly: boolean;
  active: boolean;
  deviceName: string;
  onPick(): void;
  children: ReactNode;
}) {
  const environment = useContext(AgentDetailsEnvironment);
  const terminated = workspace.terminatedAtMs !== undefined;
  if (pick) {
    return (
      <li data-density={density} className="entity-row">
        <button
          type="button"
          role="option"
          aria-selected={active}
          aria-label={workspace.name}
          title={breadcrumb}
          className={`flex min-h-11 w-full items-center gap-3 rounded-lg px-2 py-1.5 text-left ${
            active ? "bg-accent/10 text-fg" : "text-fg hover:bg-raised"
          }`}
          onClick={onPick}
        >
          <EntityAvatar id={workspace.id} name={workspace.name} />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-sm font-medium">{workspace.name}</span>
            {breadcrumb && breadcrumb !== workspace.name ? (
              <span className="block truncate text-[11px] font-normal text-faint">{breadcrumb}</span>
            ) : null}
          </span>
        </button>
      </li>
    );
  }
  return (
    <li data-density={density} className="entity-row group relative mb-1">
      <div
        className={`agent-row-body relative flex min-h-14 w-full items-center gap-1 rounded-md pr-1 text-sm ${active ? "bg-raised text-fg" : "text-fg"}`}
      >
        <button
          type="button"
          className="entity-main flex min-w-0 flex-1 items-center gap-3 py-2 text-left font-medium hover:text-fg"
          aria-label={workspace.name}
          title={`${breadcrumb}\n${workspace.root}`}
          onClick={onPick}
        >
          <EntityAvatar id={workspace.id} name={workspace.name} badge={!activity.error && activity.running && !activity.pending ? <Loader2 aria-label="有执行活动" className="h-3 w-3 animate-spin text-ok" /> : undefined}/>
          <EntityText title={workspace.name} hint="当前会话及仍有活动的归档会话；待办可进入具体处理位置">
            {deviceName && <span className="block truncate text-[11px] text-muted">{deviceName}</span>}
            {terminated && <span className="block truncate text-[11px] text-danger">已终止 · 恢复前不会运行</span>}
            <span className="truncate">{activity.error ? "会话状态待同步" : activity.partial ? activity.count === undefined ? "展开后读取会话" : `已加载 ${activity.count} 条会话` : activity.count === undefined ? "正在读取会话…" : activity.label || `${relativeTime(activity.recent ?? 0)} · ${activity.count} 个会话`}</span>
          </EntityText>
        </button>
        {!!activity.pending && <button type="button" aria-label={`查看 ${workspace.name} 的 ${activity.pending} 项待办`} title="打开完整待办列表"
          className="inline-flex min-h-11 shrink-0 items-center gap-1 rounded-lg px-2 text-xs text-accent hover:bg-raised"
          onClick={() => environment?.onOverview ? environment.onOverview(workspace.id, "attention") : onPick()}>
          <Hand size={14} aria-hidden />{activity.pending}
        </button>}
        {!activity.pending && activity.tasks && <button type="button" aria-label={`查看 ${workspace.name} 的任务会话`}
          className="min-h-11 shrink-0 rounded-lg px-2 text-xs text-accent hover:bg-raised"
          onClick={() => environment?.onOverview ? environment.onOverview(workspace.id, "activity") : onPick()}>查看任务</button>}
        <div className="agent-row-actions">
          {relationAnomaly ? (
            <span className="text-[9px] text-danger" title="Parent 关系异常">
              !
            </span>
          ) : null}
          {childCount > 0 && onExpand && (
            <button
              type="button"
              aria-label={`${expanded ? "收起" : "展开"} ${workspace.name} 的子项目`}
              aria-expanded={expanded}
              onClick={onExpand}
              className="entity-expand flex h-11 w-11 shrink-0 items-center justify-center rounded-lg text-muted hover:bg-raised"
            >
              <span aria-hidden>{expanded ? "⌃" : "⌄"}</span>
            </button>
          )}
        </div>
      </div>
      {children}
    </li>
  );
}

/** Recent history and session selection share the same read-only rows. */
export function RecentSessions({
  density = "auto", sessions, workspaces, activeSessionId, pick = false,
  listLabel = "最近会话", limit, unread, onPickSession,
}: {
  density?: "auto" | "comfortable" | "compact";
  sessions: readonly SessionSummary[];
  workspaces: WorkspaceInfo[];
  activeSessionId: string | null;
  pick?: boolean;
  listLabel?: string;
  limit?: number;
  unread?(session: SessionSummary): boolean;
  onPickSession(id: string): void;
}) {
  const { byId, breadcrumbById } = buildAgentSpaceTree(workspaces);
  const ordered = orderSessions(sessions);
  return <ul data-density={density}
    className={`entity-list conversation-list w-full min-w-0 max-w-full space-y-1 ${pick ? "overflow-hidden" : ""}`}
    role={pick ? "listbox" : undefined} aria-label={listLabel}>
    {(limit === undefined ? ordered : ordered.slice(0, limit)).map(session =>
      <SessionRow key={session.id} session={session} pick={pick} active={session.id === activeSessionId} unread={unread?.(session)}
        project={byId.get(session.workspaceId)} breadcrumb={breadcrumbById[session.workspaceId]}
        onPickSession={onPickSession} />)}
  </ul>;
}

function SessionRow({ session, active, project, breadcrumb, pick, unread, onPickSession }: {
  session: SessionSummary;
  active: boolean;
  unread?: boolean;
  project?: WorkspaceInfo;
  breadcrumb?: string;
  pick: boolean;
  onPickSession(id: string): void;
}) {
  const catalog = useCatalog();
  const observedAtMs = Math.max(Date.parse(catalog?.updatedAt ?? "") || 0, pointCheckedAt(catalog, session));
  const disconnected = useWorkbench(state => state.connection !== "ready");
  const failedAtMs = catalogUnavailable(catalog) ? Date.parse(catalog?.observedAt ?? "") || Date.now() : -Infinity;
  const stale = disconnected || observedAtMs <= failedAtMs;
  const facts = sessionAttention(session);
  // Written by a newer build into this project's folder. Listed, so the
  // conversation does not appear to have vanished, but not openable here.
  const messageDate = new Date(sessionLatest(session));
  const unsupported = session.unsupported;
  const historyOnly = session.historyOnly === true;
  const displayTitle = title(session, Boolean(project?.agentSpace?.parentWorkspaceId));
  const projectPath = breadcrumb ?? project?.name ?? "项目";

  return (
    <li className={`conversation-row group relative w-full min-w-0 max-w-full ${pick ? "overflow-hidden" : ""}`}>
      <div className="flex w-full min-w-0 items-center">
        <div className="relative min-w-0 flex-1">
          <button
            type="button"
            role={pick ? "option" : undefined}
            aria-selected={pick ? active : undefined}
            disabled={Boolean(unsupported)}
            title={unsupported ? whyUnsupported(unsupported) : undefined}
            className={`entity-main conversation-main block min-h-16 w-full min-w-0 rounded-lg px-3 py-3 text-left text-sm transition-colors ${
              unsupported
                ? "cursor-not-allowed text-faint"
                : active
                  ? "bg-raised text-fg"
                  : "text-muted hover:bg-sidebar-hover hover:text-fg"
            }`}
            onClick={() => onPickSession(session.id)}
          >
            {/* Always three lines: title, time and project, then a short status icon with labels. */}
            <span className="entity-copy block min-w-0">
              <span className="gh-conversation-title entity-title flex min-w-0 items-center gap-1.5 font-medium leading-5 text-fg">
                {unread && <span role="img" aria-label="有未读新回复" title="有未读新回复" className="block h-2 w-2 shrink-0 rounded-full bg-accent" />}
                <span className="truncate" title={displayTitle}>{displayTitle}</span>
              </span>
              <span className={`conversation-facts entity-secondary flex min-w-0 items-center gap-1 text-xs font-normal leading-4 text-muted ${!pick ? "conversation-row-meta" : ""}`} title={`${messageDate.toLocaleString()} · ${projectPath}`}>
                <AgentAvatar id={session.workspaceId} name={project?.name ?? "项目"} size="small" />
                <span className="min-w-0 truncate"><time dateTime={messageDate.toISOString()}>{relativeTime(messageDate.getTime())}</time> · {projectPath}{session.draftCount ? ` · ${session.draftCount} 个草稿` : ""}{historyOnly ? " · 只读" : ""}{session.archived ? " · 已归档" : ""}{unsupported ? " · 需升级" : ""}</span>
              </span>
              <span className={`conversation-marks entity-secondary flex min-h-3.5 min-w-0 items-center gap-1 text-[10px] font-normal leading-[14px] ${!pick ? "conversation-row-meta" : ""}`}>
                {(facts.kind || stale) && <SessionStatusIcon session={session} stale={stale} disconnected={disconnected} observedAtMs={observedAtMs} showLabel={stale} />}
                {session.labels?.filter(label => label !== "系统发起").map((label) => <span key={label} className="session-label shrink-0 rounded bg-accent/10 px-1 text-accent">{label}</span>)}
              </span>
            </span>
          </button>

        </div>
      </div>
    </li>
  );
}

/** Mirrors the daemon's limit so an over-long label is refused before it is sent. */
const MAX_LABEL_CHARS = 10;

/**
 * Add, remove and rename a conversation's labels in place.
 *
 * A rename is one `remove` + `add` request, so another device never sees the
 * label briefly missing.
 */
export function LabelEditor({
  labels,
  onChange,
  onDone,
}: {
  labels: string[];
  onChange(change: { add?: string[]; remove?: string[] }): Promise<boolean>;
  onDone(): void;
}) {
  const [draft, setDraft] = useState("");
  const [renaming, setRenaming] = useState<string | null>(null);
  const [error, setError] = useState("");
  const field = useRef<HTMLInputElement>(null);
  useEffect(() => {
    field.current?.focus();
  }, [renaming]);

  const commit = async () => {
    const label = draft.trim();
    if (!label) return setRenaming(null);
    if ([...label].length > MAX_LABEL_CHARS) return setError(`标签最多 ${MAX_LABEL_CHARS} 个字符`);
    if (await onChange({ add: [label], remove: renaming ? [renaming] : [] })) {
      setDraft("");
      setRenaming(null);
      setError("");
    }
  };

  return (
    <div role="group" aria-label="会话标签" className="mx-1 mb-2 rounded-lg border border-line-strong bg-surface p-2 text-xs">
      {labels.length > 0 && (
        <ul className="mb-2 flex flex-wrap gap-1">
          {labels.map((label) => (
            <li key={label} className={`inline-flex items-center rounded text-accent ${label === renaming ? "bg-accent/25" : "bg-accent/10"}`}>
              <button type="button" aria-label={`修改标签 ${label}`} className="min-h-8 px-1.5" onClick={() => { setRenaming(label); setDraft(label); setError(""); }}>{label}</button>
              <button type="button" aria-label={`删除标签 ${label}`} className="min-h-8 px-1.5 text-muted hover:text-danger" onClick={() => void onChange({ remove: [label] })}>×</button>
            </li>
          ))}
        </ul>
      )}
      <div className="flex gap-2">
        <input
          ref={field}
          aria-label={renaming ? `把标签 ${renaming} 改为` : "添加标签"}
          placeholder={renaming ? "新的标签名，回车确认" : "添加标签，回车确认"}
          value={draft}
          onChange={(event) => { setDraft(event.target.value); setError(""); }}
          onKeyDown={(event) => {
            if (event.key === "Enter" && !event.nativeEvent.isComposing) {
              event.preventDefault();
              void commit();
            }
            if (event.key === "Escape") {
              event.preventDefault();
              if (renaming) { setRenaming(null); setDraft(""); } else onDone();
            }
          }}
          className="min-h-9 min-w-0 flex-1 rounded-md border border-line bg-surface px-2 text-base text-fg outline-none focus:border-accent md:text-xs"
        />
        <button type="button" className="min-h-9 shrink-0 px-2 text-accent" onClick={onDone}>完成</button>
      </div>
      {error ? <p role="alert" className="mt-1 text-danger">{error}</p> : <p className="mt-1 text-faint">每个标签最多 {MAX_LABEL_CHARS} 个字符；点标签可修改。</p>}
    </div>
  );
}

/** The daemon names a session from its first message; long-lived team role sessions update `description` as milestones advance. */
const title = (session: SessionSummary, preferDescription = false) =>
  (preferDescription && session.description?.trim()) || session.title || "新会话";

/**
 * Why a conversation sitting in this workspace cannot be opened by this build.
 *
 * Sessions are stored with the code, so a beta and a release share them. The
 * beta may write a shape the release does not know how to read, and reading it
 * anyway would show the wrong thing rather than less.
 */
const whyUnsupported = (format: NonNullable<SessionSummary["unsupported"]>) =>
  `这个会话由更新版本的 GeneHub 写入（数据格式 ${format.written}，当前版本读到 ${format.supported}），升级后才能打开。`;
