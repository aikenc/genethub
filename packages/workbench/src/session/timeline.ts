import { idleTimelineExecution, type TimelineExecution } from "../protocol/history-cache";
import type { TimelineEvent } from "../protocol/client";
import type { TimelineNarrative } from "../protocol/scopes";
import type {
  Attachment,
  PermissionRequest,
  SessionAgentTarget,
  SessionEvent,
  SessionSummary,
  TimelineItem,
} from "@genehub/proto";

import { definedRuntimeValues } from "./capability-preferences";

/**
 * A message that has left the composer but that the daemon has not echoed yet.
 *
 * The daemon does not publish the user's own message until the agent process is
 * up and the prompt has been handed over (`SessionManager::start_turn`), which
 * for a cold third-party CLI is seconds — tens of them for a Cursor that has to
 * spawn, handshake and open a session. Waiting for that echo to draw the bubble
 * meant the text left the composer and nothing took its place.
 */
export interface PendingMessage {
  messageId?: string;
  taskRunId?: string;
  missingAttachments?: number;
  text: string;
  attachments: Attachment[];
  /** Browser-owned videos awaiting chunk upload; never persisted in the log. */
  videoFiles?: File[];
  /** Browser-owned arbitrary files awaiting chunk upload; never persisted. */
  files?: File[];
  /** When it left the composer, so a slow agent start can be named. */
  sentAtMs: number;
  /** Set only when the send definitely failed, so the text stays recoverable. */
  error: string | null;
}

export interface PermissionProgress {
  requestId: string;
  stage: "submitting" | "continuing";
  message: string;
}

export interface TimelineControls {
  /** Human-visible acknowledgement between answering a card and turn end. */
  permissionProgress: PermissionProgress | null;
  /** The message this client has sent and not seen come back, if any. */
  pending: PendingMessage | null;
  inputOutbox?: PendingMessage[];
  modelId: string | null;
  modeId: string | null;
  effortId: string | null;
  fast: boolean | null;
  runtimeValues: Record<string, string>;
}

export type TimelineRuntime = TimelineExecution & TimelineControls;
export type TimelineState = TimelineRuntime & TimelineNarrative;

export function emptyTimeline(): TimelineState {
  return { ...emptyTimelineRuntime(), items: [] };
}

export function emptyTimelineRuntime(): TimelineRuntime {
  return {
    ...idleTimelineExecution,
    permissionProgress: null,
    pending: null,
    modelId: null,
    modeId: null,
    effortId: null,
    fast: null,
    runtimeValues: {},
  };
}

type Runtime = Pick<TimelineState, "modelId" | "modeId" | "effortId" | "fast" | "runtimeValues">;

export function sessionCreateArgs(
  workspaceId: string,
  { agentId, modelId, modeId, effortId, fast, runtimeValues }: SessionAgentTarget | (Partial<Runtime> & Pick<SessionSummary, "agentId">),
) {
  return {
    workspaceId, agentId, modelId: modelId ?? null, modeId: modeId ?? null,
    ...(effortId ? { effortId } : {}), ...(fast ? { fast: true } : {}),
    runtimeValues, title: null, cwd: null,
  };
}

export function runtimeFields(summary: Pick<SessionSummary, keyof Runtime> | Runtime): Runtime {
  return {
    modelId: summary.modelId ?? null,
    modeId: summary.modeId ?? null,
    effortId: summary.effortId ?? null,
    fast: summary.fast ?? null,
    runtimeValues: definedRuntimeValues(summary.runtimeValues),
  };
}

export function unconfirmedInputs(inputs: Iterable<PendingMessage>, confirmed: ReadonlySet<string>): PendingMessage[] {
  return Array.from(inputs).filter(input => !input.messageId || !confirmed.has(input.messageId));
}

export function timelineControlChanges(
  state: Partial<TimelineControls>, event: TimelineEvent, before?: TimelineExecution,
): Partial<TimelineControls> | undefined {
  switch (event.type) {
    case "item":
      if (event.item.type === "userMessage") return {
        pending: !state.pending?.messageId || state.pending.messageId === event.item.id ? null : state.pending,
        inputOutbox: state.inputOutbox?.filter(input => input.messageId !== event.item.id),
      };
      break;
    case "turnCompleted":
    case "turnFailed":
    case "turnCanceled":
    case "permissionRequested":
      return { permissionProgress: null };
    case "permissionResolved":
      if (before?.pendingPermission?.id === event.requestId) return {
        permissionProgress: {
          requestId: event.requestId,
          stage: "continuing",
          message: permissionResolutionMessage(before.pendingPermission, event.outcome),
        },
      };
      break;
  }
}

function permissionResolutionMessage(
  request: PermissionRequest,
  outcome: Extract<SessionEvent, { type: "permissionResolved" }>["outcome"],
): string {
  if (outcome.outcome === "timedOut" && outcome.appliedDefault === "refreshPlan") {
    return "原计划已过期，正在重新核对并生成新的确认。";
  }
  if (outcome.outcome === "timedOut") return "确认已超时；任务不会继续执行。";
  if (outcome.outcome === "canceled") return "已取消；任务不会继续执行。";
  if (outcome.outcome === "answered") return "回答已保存。";

  const option = request.options.find((candidate) => candidate.id === outcome.optionId);
  if (option?.kind === "reject") return "已拒绝；Agent 正在安全结束本次任务。";
  if (request.kind === "planApproval") return "计划确认已保存，等待 Agent 恢复执行。";
  return "授权已接受，Agent 正在继续执行。";
}

/** The text of every assistant bubble, in order. Used by tests and search. */
export function assistantText(state: TimelineState): string {
  return state.items
    .filter((item): item is Extract<TimelineItem, { type: "assistantMessage" }> =>
      item.type === "assistantMessage",
    )
    .map((item) => item.text)
    .join("");
}
