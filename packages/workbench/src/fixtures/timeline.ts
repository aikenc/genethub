import { publishCatalogFixture } from "./agent-inventory";
import { catalogSourceSnapshot } from "../workspace/directory";
import type { Client, TimelineEvent, TimelineSnapshot, TimelineStreamRequest } from "../protocol/client";
import { sourceScopeCache, writeScopeValue } from "../protocol/scope-cache";
import { applyExecutionEvent, confirmHistorySnapshot, confirmLiveHistory, confirmLiveUpdate, historyKey, installNarrativeEvent, timelineNarrative, type TimelineExecution, type TimelineNarrative } from "../protocol/history-cache";
import { timelineControlChanges, type TimelineRuntime, type TimelineState } from "../session/timeline";

export function applyTimelineFixture({ items, historyExcerptIds, ...runtime }: TimelineState, event: TimelineEvent): TimelineState {
  const { execution, controls } = splitTimelineFixture(runtime);
  let body: TimelineNarrative = { items, historyExcerptIds };
  if (event.type === "item" || event.type === "itemDelta") {
    const client = {} as Client;
    const cache = sourceScopeCache(client);
    confirmHistorySnapshot(cache, "fixture", body);
    installNarrativeEvent(cache, "fixture", event);
    body = timelineNarrative(client, "fixture");
  }
  return {
    ...controls, ...timelineControlChanges(controls, event, execution),
    ...applyExecutionEvent(execution, event, () => runtime.modelId),
    ...body,
  };
}

export function splitTimelineFixture({
  status, activeTurn, activeTurnStartedAtMs, activeTurnModelId, pendingPermission, lastError, usage, ...controls
}: TimelineRuntime) {
  return { execution: { status, activeTurn, activeTurnStartedAtMs, activeTurnModelId, pendingPermission, lastError, usage }, controls };
}

export function seedTimelineExecution(client: Client, id: string, execution: TimelineExecution): void {
  writeScopeValue(sourceScopeCache(client), historyKey(id, "execution", ""), execution);
}

export function fixtureTimeline(
  read: (sessionId: string, handlers: TimelineStreamRequest) => Promise<{ snapshot?: unknown }>,
  closed?: (sessionId: string) => unknown,
  other?: (request: any, ...options: any[]) => unknown,
) {
  return function(this: Client, request: TimelineStreamRequest, ...options: unknown[]) {
    if (!("timeline" in request)) return other?.(request, ...options);
    const { timeline: { sessionId }, signal } = request;
    signal?.throwIfAborted();
    if (closed) signal?.addEventListener("abort", () => closed(sessionId), { once: true });
    const admit = (snapshot: TimelineSnapshot) => {
      if (!signal?.aborted && snapshot.summary?.id === sessionId &&
          (snapshot.source === undefined || snapshot.source === this.identity?.daemonInstanceId)) {
        confirmLiveHistory(sourceScopeCache(this), sessionId, snapshot);
      }
      if (!catalogSourceSnapshot(this)) publishCatalogFixture(this, {});
      return { ...snapshot, source: snapshot.source ?? this.identity?.daemonInstanceId, observation: snapshot.observation ?? confirmationFixture(1) };
    };
    return read(sessionId, {
      ...request,
      onEvent: update => {
        if (signal?.aborted) return;
        confirmLiveUpdate(sourceScopeCache(this), sessionId, update.event,
          request.executionModel ?? (() => null), before => request.onEvent(update, before));
      },
      onSnapshot: (snapshot, initial) => request.onSnapshot?.(admit(snapshot), initial),
    }).then(({ snapshot }) => {
      if (!snapshot) return snapshot;
      const confirmed = admit(snapshot as TimelineSnapshot);
      if (!signal?.aborted) request.onSnapshot?.(confirmed, true);
      return confirmed;
    });
  };
}

export const confirmationFixture = (revision: number) => [revision, `${"a".repeat(64)}:0`] as const;
