import { confirmHistorySnapshot, historyFor, timelineNarrative } from "../protocol/scopes";
import { confirmLiveHistory, timelineExecution } from "../protocol/history-cache";
import { sourceScopeCache, updateScopeObjects } from "../protocol/scope-cache";
import type { Client } from "../protocol/client";
import type { SessionSnapshot, TimelineItem } from "@genehub/proto";
import type { TimelineEvent } from "../protocol/client";
import { applyTimelineFixture as apply } from "../fixtures/timeline";
import { describe, expect, it } from "vitest";

import { idleTimelineScroll, showsReturnToBottom, trackTimelineScroll } from "./TimelineView";
import { assistantText, emptyTimeline, runtimeFields, sessionCreateArgs, unconfirmedInputs } from "./timeline";

function run(events: TimelineEvent[]) {
  return events.reduce(apply, emptyTimeline());
}

const bubble = (id: string, text: string): TimelineItem => ({
  type: "assistantMessage",
  id,
  text,
});

describe("the session timeline", () => {
  it("preserves the chosen runtime when creating a forwarded or local conversation", () => {
    expect(sessionCreateArgs("w1", {
      agentId: "codex", modelId: "text", modeId: "plan", effortId: "high",
      fast: true, runtimeValues: { verbosity: "brief" },
    })).toEqual({
      workspaceId: "w1", agentId: "codex", modelId: "text", modeId: "plan", effortId: "high",
      fast: true, runtimeValues: { verbosity: "brief" }, title: null, cwd: null,
    });
    expect(sessionCreateArgs("w1", {
      agentId: "codex", modelId: null, modeId: null, effortId: null, fast: false,
    })).toEqual({
      workspaceId: "w1", agentId: "codex", modelId: null, modeId: null, title: null, cwd: null,
    });
  });

  it("streams a reply into one bubble rather than one per token", () => {
    const state = run([
      { type: "turnStarted", turnId: "t1", startedAtMs: 1 },
      { type: "item", turnId: "t1", item: bubble("a1", "") },
      { type: "itemDelta", turnId: "t1", itemId: "a1", delta: { kind: "text", delta: "he" } },
      { type: "itemDelta", turnId: "t1", itemId: "a1", delta: { kind: "text", delta: "llo" } },
    ]);

    expect(state.items).toHaveLength(1);
    expect(assistantText(state)).toBe("hello");
  });

  it("replaces a bubble when the final version arrives instead of showing it twice", () => {
    const state = run([
      { type: "item", turnId: "t1", item: bubble("a1", "") },
      { type: "itemDelta", turnId: "t1", itemId: "a1", delta: { kind: "text", delta: "partial" } },
      { type: "item", turnId: "t1", item: bubble("a1", "the whole reply") },
    ]);

    expect(state.items).toHaveLength(1);
    expect(assistantText(state)).toBe("the whole reply");
  });

  it("moves a tool call through its states in place", () => {
    const call: TimelineItem = {
      type: "toolCall",
      id: "c1",
      name: "bash",
      status: "pending",
      detail: { kind: "shell", command: "ls", output: "", exitCode: undefined },
      images: [],
    };

    const running = apply(apply(emptyTimeline(), { type: "item", turnId: "t1", item: call }), {
      type: "itemDelta",
      turnId: "t1",
      itemId: "c1",
      delta: { kind: "toolStatus", status: "running", images: [] },
    });

    expect(running.items).toHaveLength(1);
    const item = running.items[0]!;
    expect(item.type === "toolCall" && item.status).toBe("running");
    // No new detail came with the status, so the command must survive.
    expect(item.type === "toolCall" && item.detail.kind === "shell" && item.detail.command).toBe("ls");
  });

  it("keeps the turn running when the user's own message echo clears the placeholder", () => {
    const waiting = {
      ...emptyTimeline(),
      pending: { text: "改这里", attachments: [], sentAtMs: 1, error: null },
    };
    const echoed = apply(waiting, {
      type: "item",
      turnId: "t1",
      item: { type: "userMessage", id: "u1", text: "改这里", attachments: [] },
    });

    expect(echoed.pending).toBeNull();
    expect(echoed.status).toBe("running");
    expect(echoed.items).toHaveLength(1);
  });

  it("takes the fuller detail when a status delta carries one", () => {
    const call: TimelineItem = {
      type: "toolCall",
      id: "c1",
      name: "bash",
      status: "running",
      detail: { kind: "shell", command: "ls", output: "", exitCode: undefined },
      images: [],
    };
    const done = apply(apply(emptyTimeline(), { type: "item", turnId: "t1", item: call }), {
      type: "itemDelta",
      turnId: "t1",
      itemId: "c1",
      delta: {
        kind: "toolStatus",
        status: "ok",
        detail: { kind: "shell", command: "ls", output: "a\nb", exitCode: 0 },
        images: [],
      },
    });

    const item = done.items[0]!;
    expect(item.type === "toolCall" && item.detail.kind === "shell" && item.detail.output).toBe("a\nb");
  });

  it("ignores a delta for something it has never seen", () => {
    const state = apply(emptyTimeline(), {
      type: "itemDelta",
      turnId: "t1",
      itemId: "ghost",
      delta: { kind: "text", delta: "..." },
    });
    expect(state.items).toEqual([]);
  });

  it("takes up the model, mode and thinking level from the confirmed summary", () => {
    const summary: SessionSnapshot["summary"] = {
      id: "s1", workspaceId: "w1", agentId: "a1", status: "idle",
      createdAtMs: 1, updatedAtMs: 1, archived: false,
      modelId: "deepseek/v4", modeId: "plan", effortId: "xhigh", fast: true,
      runtimeValues: { speed: "max" },
    };
    const state = runtimeFields(summary);
    expect(state).toMatchObject({
      modelId: "deepseek/v4", modeId: "plan", effortId: "xhigh", fast: true,
      runtimeValues: { speed: "max" },
    });
  });

  it("snapshots activeTurnModelId at turn start and preserves it across in-flight model changes", () => {
    let state = apply({ ...emptyTimeline(), modelId: "previous" }, {
      type: "turnStarted", turnId: "t1", startedAtMs: 1, turnModelId: "deepseek/v4",
    });
    expect(state.activeTurnModelId).toBe("deepseek/v4");

    // Model changes while turn is in flight
    state = { ...state, modelId: "codex-sol" };
    expect(state.modelId).toBe("codex-sol");
    expect(state.activeTurnModelId).toBe("deepseek/v4");

    // Turn completes, clearing activeTurnModelId
    state = apply(state, {
      type: "turnCompleted",
      turnId: "t1",
      usage: {
        inputTokens: 10,
        outputTokens: 5,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        llmRounds: 1,
        toolOutputTokens: 0,
        compactionCount: 0,
        outputRateEstimated: false,
      },
    });
    expect(state.activeTurnModelId).toBeUndefined();
    expect(state.modelId).toBe("codex-sol");
  });

  it("updates token totals while a turn is still running", () => {
    const state = run([
      { type: "turnStarted", turnId: "t1", startedAtMs: 1 },
      {
        type: "turnProgress",
        turnId: "t1",
        usage: {
          inputTokens: 12,
          outputTokens: 3,
          cacheReadTokens: 8,
          cacheWriteTokens: 0,
          llmRounds: 1,
          toolOutputTokens: 20,
          compactionCount: 0,
          outputRateEstimated: false,
        },
      },
    ]);

    expect(state.activeTurn).toBe("t1");
    expect(state.usage?.inputTokens).toBe(12);
    expect(state.usage?.llmRounds).toBe(1);
    expect(state.usage?.toolOutputTokens).toBe(20);
  });

  it("clears the previous failure when a new turn starts", () => {
    const state = run([
      { type: "turnStarted", turnId: "t1", startedAtMs: 1 },
      { type: "turnFailed", turnId: "t1", error: { code: "upstream", message: "boom" } },
      { type: "turnStarted", turnId: "t2", startedAtMs: 2 },
    ]);

    expect(state.lastError).toBeNull();
    expect(state.status).toBe("running");
    expect(state.activeTurn).toBe("t2");
  });

  it("leaves a failure visible until something replaces it", () => {
    const state = run([
      { type: "turnStarted", turnId: "t1", startedAtMs: 1 },
      { type: "turnFailed", turnId: "t1", error: { code: "missingCredentials", message: "no key" } },
    ]);

    expect(state.lastError?.code).toBe("missingCredentials");
    expect(state.activeTurn).toBeNull();
    expect(state.status).toBe("failed");
  });

  it("shows an approval request and takes it down once it is answered", () => {
    const request = {
      id: "p1",
      kind: "permission" as const,
      title: "run this?",
      options: [{ id: "yes", label: "Allow", kind: "allowOnce" as const }],
    };
    const asked = apply(emptyTimeline(), { type: "permissionRequested", request });
    expect(asked.pendingPermission?.id).toBe("p1");

    const answered = apply(asked, {
      type: "permissionResolved",
      requestId: "p1",
      outcome: { outcome: "selected", optionId: "yes" },
    });
    expect(answered.pendingPermission).toBeNull();
    expect(answered.permissionProgress?.message).toBe("授权已接受，Agent 正在继续执行。");

    const finished = apply(answered, {
      type: "turnCompleted",
      turnId: "t1",
      usage: {
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        llmRounds: 0,
        toolOutputTokens: 0,
        compactionCount: 0,
        outputRateEstimated: false,
      },
    });
    expect(finished.permissionProgress).toBeNull();
  });

  it("names a confirmed plan while its continuation is starting", () => {
    const request = {
      id: "plan-1",
      kind: "planApproval" as const,
      title: "Initialize the PM project",
      options: [{ id: "yes", label: "Confirm", kind: "allowOnce" as const }],
    };
    const asked = apply(emptyTimeline(), { type: "permissionRequested", request });
    const answered = apply(asked, {
      type: "permissionResolved",
      requestId: request.id,
      outcome: { outcome: "selected", optionId: "yes" },
    });

    expect(answered.pendingPermission).toBeNull();
    expect(answered.permissionProgress).toEqual({
      requestId: "plan-1",
      stage: "continuing",
      message: "计划确认已保存，等待 Agent 恢复执行。",
    });
  });

  it("explains that an expired plan is being recomputed", () => {
    const request = {
      id: "plan-expired",
      kind: "planApproval" as const,
      title: "Initialize the PM project",
      options: [{ id: "yes", label: "Confirm", kind: "allowOnce" as const }],
    };
    const asked = apply(emptyTimeline(), { type: "permissionRequested", request });
    const refreshing = apply(asked, {
      type: "permissionResolved",
      requestId: request.id,
      outcome: { outcome: "timedOut", appliedDefault: "refreshPlan" },
    });

    expect(refreshing.pendingPermission).toBeNull();
    expect(refreshing.permissionProgress?.message).toBe(
      "原计划已过期，正在重新核对并生成新的确认。",
    );
  });

  it("does not clear an approval that a different request resolved", () => {
    const request = {
      id: "p1",
      kind: "permission" as const,
      title: "run this?",
      options: [],
    };
    const asked = apply(emptyTimeline(), { type: "permissionRequested", request });
    const other = apply(asked, {
      type: "permissionResolved",
      requestId: "p-other",
      outcome: { outcome: "canceled" },
    });
    expect(other.pendingPermission?.id).toBe("p1");
  });

  it("comes back from a snapshot still waiting for the approval the agent is waiting for", () => {
    // A reconnect too old to replay leaves only the snapshot. Ignoring the
    // pending request there was a hang with no way out: the session sat paused
    // for an approval whose card never appeared again.
    const client = {} as Client;
    confirmLiveHistory(sourceScopeCache(client), "s1", {
      summary: {
        id: "s1",
        title: "t",
        agentId: "claude",
        workspaceId: "w1",
        status: "running",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
        modelId: null,
        modeId: null,
      },
      items: [],
      seq: 42,
      pendingPermissions: [
        {
          id: "p1",
          kind: "permission",
          turnId: "t1",
          title: "写文件",
          detail: null,
          options: [{ id: "allow", label: "允许", kind: "allowOnce" }],
          toolCallId: null,
        },
      ],
    } as unknown as SessionSnapshot);
    const state = timelineExecution(client, "s1")!;

    expect(state.pendingPermission?.id).toBe("p1");
    // A snapshot cannot recover the transient turn id, but it does recover the
    // durable fact the composer needs in order to keep showing Stop.
    expect(state.activeTurn).toBeNull();
    expect(state.status).toBe("waiting");
  });

  it("keeps confirmed bodies and pending input across an overlapping history window", () => {
    const complete = bubble("complete", "confirmed body");
    const pending = { text: "input", attachments: [], sentAtMs: 1, error: null };
    const previous = {
      ...emptyTimeline(),
      items: [bubble("only-earlier", "excerpt"), complete, bubble("expand", "excerpt")],
      historyExcerptIds: ["only-earlier", "expand"],
      inputOutbox: [{ ...pending, messageId: "echoed" }, { ...pending, messageId: "pending" }],
    };
    const page: SessionSnapshot = {
      summary: { id: "s1", agentId: "claude", workspaceId: "w1", status: "idle", createdAtMs: 0, updatedAtMs: 1, archived: false },
      seq: 3, pendingPermissions: [], historyWindowed: true, historyBefore: "current",
      historyExcerptIds: ["complete", "new-excerpt"],
      items: [bubble("complete", "abbreviated"), bubble("expand", "full text"), bubble("echoed", "input"), bubble("new-excerpt", "excerpt")],
    };
    const client = {} as Client;
    confirmHistorySnapshot(sourceScopeCache(client), "s1", {
      ...page, items: previous.items, historyExcerptIds: previous.historyExcerptIds, historyBefore: "older",
    });
    confirmLiveHistory(sourceScopeCache(client), "s1", page);
    const installed = timelineNarrative(client, "s1");
    expect(installed.items.map(item => item.id)).toEqual(["only-earlier", "complete", "expand", "echoed", "new-excerpt"]);
    expect(installed.items[1]).toBe(complete);
    expect(installed.items[2]).toEqual(bubble("expand", "full text"));
    expect(installed.historyExcerptIds).toEqual(["only-earlier", "new-excerpt"]);
    const outbox = unconfirmedInputs(previous.inputOutbox, new Set(page.items.map(item => item.id)));
    expect(outbox.map(input => input.messageId)).toEqual(["pending"]);
    expect(historyFor(client, "s1").before).toBe("older");
  });

  it("confirms an earlier page in its gap without replacing full live bodies", () => {
    const live = bubble("live", "already confirmed");
    const previous = {
      ...emptyTimeline(),
      items: [bubble("old", "excerpt"), live, bubble("anchor", "current")],
      historyExcerptIds: ["old"],
    };
    const full = bubble("old", "full old body");
    const partial = bubble("middle", "first 2 KB");
    const client = {} as Client;
    const cache = sourceScopeCache(client);
    confirmHistorySnapshot(cache, "s1", { ...previous, historyWindowed: true, historyBefore: "anchor" });
    confirmHistorySnapshot(cache, "s1", {
      items: [full, partial, bubble("live", "earlier reply")],
      historyExcerptIds: ["middle", "live"], historyWindowed: true,
    }, "anchor");
    const earlier = timelineNarrative(client, "s1");
    expect(earlier.items).toEqual([full, partial, live, previous.items[2]]);
    expect(earlier.items[2]).toBe(live);
    expect(earlier.historyExcerptIds).toEqual(["middle"]);
    confirmHistorySnapshot(cache, "s1", { items: [bubble("middle", "full middle body")], historyWindowed: true });
    expect(timelineNarrative(client, "s1").historyExcerptIds).toEqual([]);
  });

  it("keeps process cards already on screen when a reset snapshot has no expanded round", () => {
    const client = {} as Client;
    updateScopeObjects(sourceScopeCache(client), [
      [JSON.stringify(["session-history", "s1", "layers", "r1"]), {
        trunks: [{ index: 0, firstItemId: "a1", blobCount: 2, title: "在做", batches: [] }],
      }],
      [JSON.stringify(["session-history", "s1", "trunks", "r1:0"]), {
        summary: { index: 0, firstItemId: "a1", blobCount: 2, title: "在做", batches: [] }, batches: [],
      }],
      [JSON.stringify(["session-history", "s1", "blobs", "blob1"]), { id: "blob1", value: { text: "kept" } }],
    ], []);

    confirmHistorySnapshot(sourceScopeCache(client), "s1", {
      summary: {
        id: "s1",
        title: "t",
        agentId: "claude",
        workspaceId: "w1",
        status: "running",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
        modelId: null,
        modeId: null,
      },
      items: [{ type: "userMessage", id: "u1", text: "继续", attachments: [] }],
      seq: 99,
      rounds: [
        {
          roundId: "r1",
          userItemId: "u1",
          startedAtMs: 1,
          endedAtMs: 0,
          outcome: "running",
          trunkCount: 1,
        },
      ],
    } as unknown as SessionSnapshot);

    expect(historyFor(client, "s1").layers.r1?.trunks).toHaveLength(1);
    expect(historyFor(client, "s1").trunk("r1:0")?.summary.title).toBe("在做");
    expect(historyFor(client, "s1").blob("blob1")?.value).toEqual({ text: "kept" });
    expect(timelineNarrative(client, "s1").items).toHaveLength(1);
  });

  it("keeps the first tool start when a completed replacement restamps now", () => {
    const started = apply(emptyTimeline(), {
      type: "item",
      turnId: "t1",
      item: {
        type: "toolCall",
        id: "c1",
        name: "bash",
        status: "running",
        detail: { kind: "shell", command: "cargo check", output: "", exitCode: undefined },
        images: [],
        startedAtMs: 1_000,
      },
    });
    const done = apply(started, {
      type: "item",
      turnId: "t1",
      item: {
        type: "toolCall",
        id: "c1",
        name: "bash",
        status: "ok",
        detail: { kind: "shell", command: "cargo check", output: "ok", exitCode: 0 },
        images: [],
        startedAtMs: 21_000,
        finishedAtMs: 21_000,
      },
    });
    const item = done.items[0]!;
    expect(item.type).toBe("toolCall");
    if (item.type !== "toolCall") return;
    expect(item.startedAtMs).toBe(1_000);
    expect(item.finishedAtMs).toBe(21_000);
  });
});

describe("the scroll that should tuck the composer", () => {
  /** Well down a long transcript, with room to drag either way. */
  const startedAt = (top: number) => ({ ...idleTimelineScroll(), top });

  /** Feeds samples every 50ms, moving `pxPerFrame` towards older turns, and
   * counts how many times the composer would have been asked to tuck away. */
  function scrollBack(ms: number, pxPerFrame: number, from = startedAt(20_000)) {
    let run = from;
    let fired = 0;
    let top = from.top;
    for (let time = from.time + 50; time <= from.time + ms; time += 50) {
      top -= pxPerFrame;
      run = trackTimelineScroll(run, top, time);
      if (run.triggered) fired += 1;
    }
    return { run, fired };
  }

  it("ignores a flick that decays before the hold is up", () => {
    expect(scrollBack(250, 60).fired).toBe(0);
  });

  it("ignores a long but unhurried read", () => {
    // 40px a frame is 0.8px/ms: a deliberate drag, and under the bar however
    // long it is kept up.
    expect(scrollBack(4000, 40).fired).toBe(0);
  });

  it("fires once for a sustained drag back, however long it runs", () => {
    expect(scrollBack(300, 60).fired).toBe(1);
    expect(scrollBack(8000, 60).fired).toBe(1);
  });

  it("leaves the composer alone when the reader is chasing new messages", () => {
    // Same speed, same duration, towards the bottom instead of away from it:
    // that is where the field is wanted, so it must not go anywhere.
    expect(scrollBack(8000, -60).fired).toBe(0);
  });

  it("starts over once the scrolling stops", () => {
    const first = scrollBack(300, 60);
    expect(first.fired).toBe(1);
    // A gap longer than a frame or two is a new gesture, not a continuation.
    const resumed = trackTimelineScroll(first.run, first.run.top, first.run.time + 900);
    expect(resumed.fastSince).toBeNull();
    expect(scrollBack(300, 60, resumed).fired).toBe(1);
  });

  it("does not read a jump through the transcript as a drag", () => {
    const jumped = trackTimelineScroll(startedAt(20_000), 500, 500);
    expect(jumped.triggered).toBe(false);
    expect(scrollBack(4000, 0, jumped).fired).toBe(0);
  });
});

describe("the way back to the newest message", () => {
  it("appears only once the end is well out of sight", () => {
    expect(showsReturnToBottom(200, false)).toBe(false);
    expect(showsReturnToBottom(400, false)).toBe(true);
  });

  it("stays put while the reader hovers around the line it appeared on", () => {
    expect(showsReturnToBottom(200, true)).toBe(true);
    expect(showsReturnToBottom(60, true)).toBe(false);
  });
});
