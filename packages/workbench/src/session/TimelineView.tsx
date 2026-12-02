import type {
  AgentInfo,
  Attachment,
  BlobOverview,
  RoundBatch,
  RoundBatchSummary,
  RoundLayer,
  RoundSummary,
  RoundTrunkSummary,
  SessionAgentTarget,
  SessionSummary,
  TimelineItem,
  ToolCallDetail,
  TurnStats,
  Usage,
} from "@genehub/proto";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { stringify as toYaml } from "yaml";
import { DiffLines } from "../ui/DiffLines";

import {
  canStartAgent,
  resolveAgentPresentation,
  resolveModelPresentation,
} from "../presentation/catalog/resolve";
import {
  ForkDialog,
  type ForkCatalog,
  type ForkMachineOption,
  type ForkSelection,
} from "./ForkDialog";
import { ForwardDialog } from "./ForwardDialog";
import { ImageThumbStrip } from "./ImageStrip";
import { CURRENT_MACHINE } from "./MachineCatalogPicker";
import { Markdown } from "./Markdown";
import { mediaTagsForTimeline, normalizeTags } from "./capability-preferences";

import { attachmentPreviewUrl, attachmentSizeLabel } from "./attachments";
import {
  attributeRounds,
  indexRounds,
  splitForwardMessage,
  type CapsuleMessage,
  type ForwardEnvelopeInfo,
  type ForwardSource,
} from "./forwardCapsule";
import {
  applySelectionAddMany,
  applySelectionClick,
  emptySelection,
  estimateSelectionTokens,
  isSelectableItem,
  toSelectable,
  MAX_FORWARD_SELECTION,
  type SelectionState,
} from "./selection";
import {
  appendUnlinkedThumbs,
  finalGalleryFromTrunks,
  galleryNotInMarkdown,
  hoistedImageIds,
  inlineImagesFromTrunks,
  isFinalSummaryBatch,
  isImageOnlyBatch,
  visibleProcessBatches,
} from "./roundGallery";
import { buildSelectionCopy } from "./selectionCopy";
import { localValue, saveLocalValue, markContentRead, type ReadingPosition } from "./localConversation";
import { useHistoryObjects, useSessionSummary, useAgentPreferences, useAgents, useWorkbench, useWorkspaces } from "./store";
import { catalogSession } from "../workspace/directory";
import type { PendingMessage, TimelineState } from "./timeline";
import type { HistoryObjects } from "../protocol/history-cache";
import { kindEmoji, kindLabel, ToolCallView } from "./ToolCall";
import { sessionPreviewTarget, useSessionArtifact } from "./useSessionArtifact";

/**
 * How long a send may stay silent before the wait is named.
 *
 * Under a warm agent the reply beats this and the spinner in the composer is the
 * whole story. A cold Cursor does not: it has a process to spawn and a handshake
 * to finish, and "正在启动 Cursor…" is the difference between a wait and a hang.
 */
const SLOW_START_MS = 800;

/** Someone sitting at the end of a long transcript, dragging the content back
 * down to find what scrolled past. Only that direction counts: chasing new
 * messages towards the bottom is when the composer is most wanted, so tucking
 * it away there would be exactly wrong. */
const TRAVEL_PX_PER_MS = 1;
const TRAVEL_HOLD_MS = 280;
/** Longer than this between samples and the run has ended, whatever the last
 * pair of them said — a jump from `scrollIntoView` arrives as one lone sample
 * and so can never accumulate a hold. */
const TRAVEL_GAP_MS = 220;

export interface TimelineScrollRun {
  time: number;
  top: number;
  /** When the current unbroken run backwards began, or null between them. */
  fastSince: number | null;
  /** The hold has already fired for this run. Stays set until it ends, so a
   * ten-second scroll tucks the composer once rather than nineteen times. */
  spent: boolean;
  /** True on the one sample that crosses the hold, so the caller fires once. */
  triggered: boolean;
}

export const idleTimelineScroll = (): TimelineScrollRun => ({
  time: 0,
  top: 0,
  fastSince: null,
  spent: false,
  triggered: false,
});

export function trackTimelineScroll(
  previous: TimelineScrollRun,
  top: number,
  time: number,
): TimelineScrollRun {
  const deltaMs = time - previous.time;
  // Positive when the transcript is being pulled back towards older turns.
  const backwards = previous.top - top;
  const continuous = deltaMs > 0 && deltaMs <= TRAVEL_GAP_MS;
  if (!continuous || backwards / deltaMs < TRAVEL_PX_PER_MS) {
    return { time, top, fastSince: null, spent: false, triggered: false };
  }
  const fastSince = previous.fastSince ?? previous.time;
  const triggered = !previous.spent && time - fastSince >= TRAVEL_HOLD_MS;
  return { time, top, fastSince, spent: previous.spent || triggered, triggered };
}

/** Far enough from the end to want a way back, with the two edges apart so the
 * button does not blink in and out while the reader hovers around the line. */
export function showsReturnToBottom(distance: number, shown: boolean): boolean {
  return shown ? distance > 120 : distance > 320;
}

// Named for the file rather than for the thing it draws, because `timeline.ts`
// next to it holds the state: two modules whose names differ only in casing are
// the same module on Windows and on a stock macOS disk, and the import that
// resolves to the wrong one of them fails nowhere except on those machines.
/**
 * The way from a failure to the rest of the story.
 *
 * A turn that failed says one line; what the agent wrote on its way out, and
 * everything before it, is in the log. Reachable from here rather than described
 * as a path, because the reader may be on a phone.
 */
function LogLink() {
  const openTab = useWorkbench((state) => state.openTab);
  return (
    <button
      type="button"
      className="mt-1 text-xs underline decoration-dotted hover:text-fg"
      onClick={() => openTab("logs")}
    >
      查看日志
    </button>
  );
}

export interface ForkController {
  sourceMachine: ForkMachineOption;
  listMachines(signal?: AbortSignal): Promise<ForkMachineOption[]>;
  loadCatalog(machine: ForkMachineOption, signal?: AbortSignal): Promise<ForkCatalog>;
  fork(turnId: string, selection: ForkSelection): Promise<boolean>;
}

/**
 * What forwarding can do beyond the machine on screen. Without it (a host
 * that cannot reach other machines) the dialog offers the current machine
 * only, which is exactly the v1 behavior.
 */
export interface ForwardController extends Pick<ForkController, "sourceMachine" | "listMachines" | "loadCatalog"> {
  loadSessions(machine: ForkMachineOption, signal?: AbortSignal): Promise<SessionSummary[]>;
  /**
   * Cross-machine delivery: sends the capsule to an existing session, or
   * creates one and sends. There is no composer to park a draft on over
   * there, so delivery is immediate — the dialog's preview is the review.
   */
  deliver(
    machine: ForkMachineOption,
    target: ForwardTarget,
    capsule: string,
  ): Promise<{ sessionId: string }>;
  jumpTo(machine: ForkMachineOption, sessionId: string): void;
}

export type ForwardTarget =
  | { kind: "session"; sessionId: string }
  | {
      kind: "new";
      workspaceId: string;
      target: SessionAgentTarget;
    };


export function TimelineView({
  readingKey,
  visible = true,
  state,
  forkController,
  forwardController,
  onForwardToNewSession,
  bottomInset = 0,
  onScrollBack,
  onReturnToBottom,
}: {
  readingKey?: string;
  visible?: boolean;
  state: TimelineState;
  forkController?: ForkController;
  forwardController?: ForwardController;
  /** Opens the shell detail that owns a newly parked forward draft. */
  onForwardToNewSession?(): void;
  /** Overlay clearance added to scroll content without shrinking its viewport. */
  bottomInset?: number;
  /** Fired once a sustained drag back through history says the reader has left
   * the end of the transcript, so the composer can get out of the way. */
  onScrollBack?(): void;
  /** Fired when the end comes back into view, however they got there. */
  onReturnToBottom?(): void;
}) {
  const [historyLoading, setHistoryLoading] = useState(false);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const scroller = useRef<HTMLDivElement>(null);
  const loadHistory = async () => {
    if (historyLoading) return;
    const element = scroller.current;
    const oldHeight = element?.scrollHeight ?? 0;
    const oldTop = element?.scrollTop ?? 0;
    setPinned(false);
    pinnedRef.current = false;
    setHistoryLoading(true); setHistoryError(null);
    try {
      await useWorkbench.getState().loadHistory();
      requestAnimationFrame(() => { if (element) element.scrollTop = oldTop + element.scrollHeight - oldHeight; });
    } catch (error) { setHistoryError(error instanceof Error ? error.message : "历史读取失败"); }
    finally { setHistoryLoading(false); }
  };
  const content = useRef<HTMLDivElement>(null);
  const scrollRun = useRef(idleTimelineScroll());
  const [savedReading] = useState(() => readingKey ? localValue<ReadingPosition>(`position:${readingKey}`) : null);
  const restorePending = useRef(Boolean(savedReading && !savedReading.bottom));
  const pinnedRef = useRef(!restorePending.current);
  const [pinned, setPinned] = useState(!restorePending.current);
  const visibleRef = useRef(visible); visibleRef.current = visible;
  const activeClient = useWorkbench(state => state.client);
  const activeSessionId = useWorkbench(state => state.activeSessionId);
  const observeReading = useCallback(() => {
    const el = scroller.current;
    if (!el || !visibleRef.current || !el.clientHeight) return;
    const viewport = el.getBoundingClientRect();
    if (readingKey && !restorePending.current) {
      const anchor = [...el.querySelectorAll<HTMLElement>("[data-reading-anchor]")]
        .find(node => node.getBoundingClientRect().bottom > viewport.top);
      if (anchor) saveLocalValue(`position:${readingKey}`, {
        anchor: anchor.dataset.readingAnchor,
        offset: anchor.getBoundingClientRect().top - viewport.top,
        bottom: pinnedRef.current,
      });
    }
    if (document.visibilityState !== "visible") return;
    const { client, activeSessionId: selected } = useWorkbench.getState();
    if (client !== activeClient || selected !== activeSessionId) return;
    const summary = catalogSession(client, selected);
    const reply = summary?.latestReply;
    if (!summary || !reply || !client?.identity) return;
    const node = [...el.querySelectorAll<HTMLElement>("[data-message-id]")]
      .find(item => item.dataset.messageId === reply.itemId);
    const message = node?.getBoundingClientRect();
    if (message && message.height > 0 && message.bottom > viewport.top && message.bottom <= viewport.bottom + 2) {
      markContentRead(client.identity.machineId, summary.id, reply);
    }
  }, [activeClient, activeSessionId, readingKey]);
  useLayoutEffect(() => {
    if (!visible || !savedReading || !restorePending.current || !scroller.current) return;
    const el = scroller.current;
    const anchor = [...el.querySelectorAll<HTMLElement>("[data-reading-anchor]")].find(node => node.dataset.readingAnchor === savedReading.anchor);
    if (anchor) { el.scrollTop += anchor.getBoundingClientRect().top - el.getBoundingClientRect().top - savedReading.offset; restorePending.current = false; }
  }, [visible, savedReading, state.items]);
  const [adrift, setAdrift] = useState(false);
  const [forkRequest, setForkRequest] = useState<{
    turnId: string;
    hasNativeCheckpoint: boolean;
  } | null>(null);
  // Selection mode (multi-select + forward/copy). `null` is mode off; the
  // state machine itself is pure and lives in `selection.ts`.
  const [selection, setSelection] = useState<SelectionState | null>(null);
  const [selectionNotice, setSelectionNotice] = useState<string | null>(null);
  // The dialog builds from the selection as it was when opened. Freezing that
  // input here keeps every later render (store polls, streaming ticks) from
  // handing the dialog fresh identities that would restart the build.
  const [forwardInput, setForwardInput] = useState<{
    source: ForwardSource;
    messages: CapsuleMessage[];
    rounds: RoundSummary[];
  } | null>(null);
  const { rounds, trunk: trunkBody, layers: roundLayers, before } = useHistoryObjects(objects => objects);
  const agents = useAgents();
  const workspaces = useWorkspaces();
  const agentPreferences = useAgentPreferences();
  const activeSession = useSessionSummary(activeSessionId);
  const activeModelId = state.modelId ?? activeSession?.modelId ?? null;
  const liveTurnModelId =
    state.activeTurnModelId !== undefined ? state.activeTurnModelId : activeModelId;
  const liveTurnRuntimeLabels = runtimeLabels(
    agents,
    activeSession?.agentId ?? null,
    liveTurnModelId,
  );
  const forkMediaTags = forkRequest
    ? normalizeTags([
        ...(activeSession?.mediaTags ?? []),
        ...mediaTagsForTimeline(state.items.slice(0, forkTurnEnd(state.items, forkRequest.turnId))),
      ])
    : [];
  const canFork = Boolean(activeSession && agents.some(canStartAgent));
  const agentLabel = agents.find(agent => agent.id === activeSession?.agentId)?.label ?? null;
  const items = state.items;
  const roundIndex = useMemo(() => indexRounds(items, rounds), [items, rounds]);
  const excerpts = useMemo(() => new Set(state.historyExcerptIds), [state.historyExcerptIds]);
  const { turns, looseRounds, latestPromptAt } = useMemo(
    () => projectTurns(items, rounds, roundIndex, roundLayers, excerpts, Boolean(state.activeTurn)),
    [items, rounds, roundIndex, roundLayers, excerpts, state.activeTurn],
  );
  const hasLaterPrompt = (round: RoundSummary) =>
    (roundIndex.positions.get(round.userItemId ?? "") ?? latestPromptAt) < latestPromptAt;
  const selectableOrder = turns.flatMap(turn => turn.selectable);
  const selectableSet = new Set(selectableOrder);

  const toggleSelectable = (id: string) => {
    setSelection((current) => {
      if (!current) return current;
      const step = applySelectionClick(current, id, selectableOrder);
      setSelectionNotice(step.notice);
      return step.next;
    });
  };

  const selectedCapsuleInput = (): {
    messages: CapsuleMessage[];
    involvedRounds: typeof rounds;
  } => {
    const selectedIds = selection?.selected ?? new Set<string>();
    const { roundIdByItem, involved } = attributeRounds(items, rounds, selectedIds, roundIndex);
    const roundById = new Map(rounds.map((round) => [round.roundId, round]));
    const messages: CapsuleMessage[] = state.items
      .filter(
        (item): item is Extract<TimelineItem, { type: "userMessage" | "assistantMessage" }> =>
          selectedIds.has(item.id) && isSelectableItem(item),
      )
      .map((item) => {
        const roundId = roundIdByItem.get(item.id) ?? null;
        const owning = roundId ? roundById.get(roundId) : undefined;
        return {
          ...toSelectable(item),
          roundId,
          atMs: owning
            ? item.type === "userMessage"
              ? owning.startedAtMs
              : owning.endedAtMs || owning.startedAtMs
            : null,
        };
      });
    return { messages, involvedRounds: involved };
  };

  const forwardSource = (): ForwardSource => {
    const agent = agents.find((entry) => entry.id === activeSession?.agentId);
    const span =
      rounds.length > 0
        ? {
            start: rounds[0]!.startedAtMs,
            end: rounds[rounds.length - 1]!.endedAtMs || rounds[rounds.length - 1]!.startedAtMs,
          }
        : null;
    return {
      sessionId: activeSessionId ?? "",
      agentLabel: agent?.label ?? activeSession?.agentId ?? null,
      sessionTitle: activeSession?.title ?? null,
      spanMs: span,
    };
  };

  const copySelection = async () => {
    if (!selection || selection.selected.size === 0) return;
    const { messages } = selectedCapsuleInput();
    const messagesWithGallery = messages.map((message) => {
      if (message.role !== "assistant") return message;
      const turn = turns.find((block) => block.finalAssistant?.id === message.id);
      if (!turn?.round) return message;
      const layer = roundLayers[turn.round.roundId];
      if (!layer) return message;
      const trunks = roundTrunkBodies(turn.round.roundId, layer, trunkBody);
      const text = appendUnlinkedThumbs(message.text, inlineImagesFromTrunks(trunks));
      return text === message.text ? message : { ...message, text };
    });
    const source = forwardSource();
    const built = buildSelectionCopy(
      {
        sessionId: source.sessionId,
        agentLabel: source.agentLabel,
        spanMs: source.spanMs,
      },
      messagesWithGallery,
    );
    if (
      built.exceedsSoftLimit &&
      !window.confirm("复制内容超过 200k 字符，可能不适合粘贴到输入框。仍要复制吗？")
    ) {
      return;
    }
    try {
      await navigator.clipboard.writeText(built.text);
      setSelectionNotice(`已复制 ${messages.length} 条`);
    } catch {
      setSelectionNotice("复制失败：浏览器拒绝了剪贴板访问");
    }
  };

  pinnedRef.current = pinned;

  // Stick to the end when the painted tree grows or shrinks, not when the
  // underlying arrays are replaced. Token events used to call scrollIntoView
  // even when the visible process cards had not changed, which made the
  // scrollbar jump independently of the content.
  useEffect(() => {
    const root = content.current, element = scroller.current;
    if (!root || !element) return;
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(() => {
      if (visibleRef.current && pinnedRef.current) element.scrollTo?.({ top: element.scrollHeight });
      observeReading();
    });
    observer?.observe(root);
    observer?.observe(element);
    document.addEventListener("visibilitychange", observeReading);
    return () => {
      observer?.disconnect();
      document.removeEventListener("visibilitychange", observeReading);
    };
  }, [observeReading]);

  useEffect(() => {
    const element = scroller.current;
    if (visible && pinned && element) element.scrollTo?.({ top: element.scrollHeight });
    observeReading();
  }, [pinned, bottomInset, visible, observeReading]);

  const replyId = activeSession?.latestReply?.itemId;
  const replyRendered = replyId !== undefined && items.some(item => item.id === replyId);
  useEffect(observeReading, [observeReading, replyId, replyRendered]);

  useEffect(() => {
    if (!selection) return;
    const dismiss = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || forwardInput) return;
      event.preventDefault();
      setSelection(null);
      setSelectionNotice(null);
    };
    document.addEventListener("keydown", dismiss);
    return () => document.removeEventListener("keydown", dismiss);
  }, [selection, forwardInput]);

  const returnToBottom = () => {
    const element = scroller.current;
    // A run that ends in a jump home is over, and the smooth scroll it starts
    // runs the other way anyway, so nothing left in it should be believed.
    scrollRun.current = idleTimelineScroll();
    restorePending.current = false;
    setPinned(true);
    setAdrift(false);
    onReturnToBottom?.();
    element?.scrollTo({ top: element.scrollHeight, behavior: "smooth" });
  };

  return (
    <>
      <div
        ref={scroller}
        className="mx-auto h-full min-w-0 max-w-chat flex-1 overflow-x-hidden overflow-y-auto px-4 py-6"
        data-testid="timeline"
        style={{ paddingBottom: `calc(1.5rem + ${bottomInset}px)` }}
        onScroll={(event) => {
          const element = event.currentTarget;
          const distance = element.scrollHeight - element.scrollTop - element.clientHeight;
          const home = distance < 40;
          pinnedRef.current = home;
          observeReading();
          setPinned(home);
          setAdrift(showsReturnToBottom(distance, adrift));
          if (home && !pinned) onReturnToBottom?.();
          const run = trackTimelineScroll(
            scrollRun.current,
            element.scrollTop,
            performance.now(),
          );
          scrollRun.current = run;
          if (run.triggered) onScrollBack?.();
        }}
      >
        <div ref={content} className="space-y-4">
        {before && <button type="button" disabled={historyLoading} className="mx-auto block min-h-11 rounded-lg px-4 text-sm text-accent" onClick={() => void loadHistory()}>{historyLoading ? "正在加载历史…" : "加载更早的 10 轮"}</button>}
        {restorePending.current && <p className="text-xs text-muted">原阅读位置尚未加载，可加载更早历史恢复，或返回最新消息。</p>}
        {historyError && <p role="alert" className="text-sm text-danger">{historyError}</p>}
        {turns.map(
          ({ key, turn, startedRounds, finalAssistant, roundFinalText, liveTurn, processItems, provisional, narrative, selectable }) => {
            const displayed = startedRounds.map(round =>
              roundDisplay(round, roundLayers, trunkBody, hasLaterPrompt(round), roundFinalText));
            const completedRuntimeLabels = turn.stats
              ? runtimeLabels(
                  agents,
                  turn.stats.agentId ?? activeSession?.agentId ?? null,
                  turn.stats.agentId ? (turn.stats.modelId ?? null) : activeModelId,
                )
              : liveTurnRuntimeLabels;
            const renderItem = (item: TimelineItem) => {
              if (excerpts.has(item.id)) return <div key={item.id}><Item item={item} /><button type="button" disabled={state.status === "running"} className="min-h-11 text-sm text-accent disabled:text-muted" onClick={() => void useWorkbench.getState().loadNarrativeItem(item.id).catch(error => setHistoryError(String(error)))}>长消息仅显示摘要 · 加载完整内容与附件</button></div>;
              if (!selection || !selectableSet.has(item.id)) {
                return <div key={item.id} data-message-id={item.id}><Item item={item} /></div>;
              }
              const checked = selection.selected.has(item.id);
              return (
                <div
                  key={item.id}
                  role="checkbox"
                  aria-checked={checked}
                  aria-disabled={liveTurn}
                  tabIndex={liveTurn ? -1 : 0}
                  className={`flex items-start gap-2 rounded-lg transition-colors ${
                    liveTurn
                      ? "cursor-not-allowed opacity-50"
                      : "cursor-pointer hover:bg-surface/60"
                  } ${checked ? "bg-accent/5" : ""} ${
                    selection.anchor === item.id
                      ? "ring-1 ring-accent/40 ring-dashed"
                      : ""
                  }`}
                  onClick={() => {
                    if (!liveTurn) toggleSelectable(item.id);
                  }}
                  onKeyDown={(event) => {
                    if (liveTurn) return;
                    if (event.key === " " || event.key === "Enter") {
                      event.preventDefault();
                      toggleSelectable(item.id);
                    }
                  }}
                >
                  <span
                    aria-hidden
                    className={`mt-2 flex h-5 w-5 shrink-0 items-center justify-center rounded-full border text-[11px] ${
                      checked
                        ? "border-accent bg-accent text-on-accent"
                        : "border-line-strong bg-surface text-transparent"
                    }`}
                  >
                    ✓
                  </span>
                  <div className="min-w-0 flex-1">
                    <Item item={item} />
                  </div>
                </div>
              );
            };
            return (
              <section key={key} data-reading-anchor={key} className="space-y-4">
                {selection && selectable.length > 0 ? (
                  <div className="flex justify-end">
                    <button
                      type="button"
                      disabled={liveTurn}
                      className="text-xs text-accent underline decoration-dotted disabled:opacity-50"
                      onClick={() => {
                        const step = applySelectionAddMany(
                          selection,
                          selectable,
                        );
                        setSelection(step.next);
                        setSelectionNotice(step.notice);
                      }}
                    >
                      选择整个 Turn（{selectable.length} 条）
                    </button>
                  </div>
                ) : null}
                {narrative.map((item) => renderItem(item))}
                {displayed.map((display) => (
                  <RoundProgress
                    key={display.round.roundId}
                    display={display}
                    processItems={processItems}
                    live={liveTurn}
                    liveUsage={state.usage ?? undefined}
                    turnStartedAtMs={state.activeTurnStartedAtMs ?? undefined}
                  />
                ))}
                {provisional ? (
                  <ProvisionalProcess
                    items={processItems}
                    compactions={turn.items.filter(
                      (item): item is Extract<TimelineItem, { type: "compaction" }> =>
                        item.type === "compaction",
                    )}
                    live={liveTurn}
                    usage={state.usage ?? undefined}
                    turnStartedAtMs={state.activeTurnStartedAtMs ?? undefined}
                  />
                ) : null}
                {finalAssistant ? renderItem(finalAssistant) : null}
                {displayed.map(({ round, gallery, showGallery }) => showGallery && (
                  <TurnBodyGallery key={round.roundId} gallery={gallery} markdown={finalAssistant?.text} />
                ))}
                {(turn.stats || liveTurn) && (
                  <TurnFooter
                    stats={turn.stats ?? undefined}
                    liveStartedAtMs={state.activeTurnStartedAtMs ?? undefined}
                    liveUsage={state.usage}
                    liveItems={liveTurn ? turn.items : undefined}
                    hideElapsed={liveTurn && provisional}
                    agentLabel={completedRuntimeLabels.agent}
                    modelLabel={completedRuntimeLabels.model}
                    canFork={canFork}
                    onFork={() => setForkRequest({
                      turnId: turn.stats?.turnId ?? state.activeTurn!,
                      hasNativeCheckpoint: Boolean(turn.stats?.forkCheckpoint),
                    })}
                    onSelect={turn.stats && !selection && selectable.length > 0 ? () => {
                      const step = applySelectionAddMany(emptySelection(), selectable);
                      setSelection({ ...step.next, anchor: selectable.at(-1) ?? null });
                      setSelectionNotice(step.notice);
                    } : undefined}
                  />
                )}
              </section>
            );
          },
        )}


        {looseRounds.map((round) => (
            <RoundProgress
              key={round.roundId}
              display={roundDisplay(round, roundLayers, trunkBody, hasLaterPrompt(round))}
              liveUsage={state.usage ?? undefined}
              turnStartedAtMs={state.activeTurnStartedAtMs ?? undefined}
            />
          ))}

        {state.inputOutbox?.map(input => <PendingBubble key={input.messageId} pending={input} agentLabel={agentLabel} />)}
        {state.pending ? (
          <PendingBubble pending={state.pending} agentLabel={agentLabel} />
        ) : null}

        {state.lastError && <TimelineError message={state.lastError.message} announce />}
        <div aria-hidden="true" />
        </div>
      </div>
      <div
        className="pointer-events-none absolute inset-x-0 px-4"
        style={{ bottom: `calc(0.75rem + ${bottomInset}px)` }}
      >
        <div className="mx-auto flex max-w-chat justify-end">
          <button
            type="button"
            aria-label="回到最新消息"
            onClick={returnToBottom}
            tabIndex={adrift ? 0 : -1}
            className={`flex h-10 w-10 items-center justify-center rounded-full border border-line-strong bg-surface/95 text-muted shadow-[0_4px_16px_rgb(0_0_0_/0.35)] backdrop-blur transition-opacity hover:text-fg ${
              adrift ? "pointer-events-auto opacity-100" : "opacity-0"
            }`}
          >
            <svg viewBox="0 0 20 20" className="h-5 w-5" fill="none" aria-hidden>
              <path
                d="M10 4v11m0 0 4.5-4.5M10 15l-4.5-4.5"
                stroke="currentColor"
                strokeWidth="1.6"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
          </button>
        </div>
      </div>

      {selection ? (
        <div
          className="absolute inset-x-0 px-4"
          style={{ bottom: `calc(0.75rem + ${bottomInset}px)` }}
          data-testid="selection-bar"
        >
          <div className="mx-auto max-w-chat rounded-2xl border border-line-strong bg-surface/95 px-4 py-2.5 shadow-[0_8px_30px_rgb(0_0_0_/0.35)] backdrop-blur">
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
              <span className="text-sm text-fg">
                已选 {selection.selected.size}/{MAX_FORWARD_SELECTION} 条
              </span>
              <span className="text-xs text-muted">
                约 {formatTokenEstimate(
                  estimateSelectionTokens(
                    selectedCapsuleInput().messages,
                  ),
                )}{" "}
                tokens
              </span>
              <span className="min-w-0 flex-1" />
              <button
                type="button"
                disabled={selection.selected.size === 0}
                className="rounded-lg px-3 py-1.5 text-sm text-muted hover:bg-raised hover:text-fg disabled:opacity-50"
                onClick={() => void copySelection()}
              >
                复制
              </button>
              <button
                type="button"
                disabled={selection.selected.size === 0}
                className="rounded-lg bg-accent px-3 py-1.5 text-sm font-medium text-on-accent disabled:opacity-50"
                onClick={() => {
                  const input = selectedCapsuleInput();
                  setForwardInput({
                    source: forwardSource(),
                    messages: input.messages,
                    rounds: input.involvedRounds,
                  });
                }}
              >
                转发…
              </button>
              <button
                type="button"
                className="rounded-lg px-3 py-1.5 text-sm text-muted hover:bg-raised hover:text-fg"
                onClick={() => {
                  setSelection(null);
                  setSelectionNotice(null);
                }}
              >
                取消
              </button>
            </div>
            {selectionNotice ? (
              <p className="mt-1 text-xs text-muted" role="status">
                {selectionNotice}
              </p>
            ) : null}
          </div>
        </div>
      ) : null}

      {forwardInput && activeSession ? (
        <ForwardDialog
          source={forwardInput.source}
          messages={forwardInput.messages}
          rounds={forwardInput.rounds}
          controller={forwardController}
          onNewSession={onForwardToNewSession}
          onClose={() => setForwardInput(null)}
          onConfirmed={() => {
            setForwardInput(null);
            setSelection(null);
            setSelectionNotice(null);
          }}
        />
      ) : null}
      {forkRequest && activeSession ? (
        <ForkDialog
          sourceMachine={forkController?.sourceMachine ?? CURRENT_MACHINE}
          sourceWorkspaceId={activeSession.workspaceId}
          sourceAgentId={activeSession.agentId}
          sourceModelId={activeSession.modelId ?? null}
          sourceTags={activeSession.routingTags ?? []}
          sourceMediaTags={forkMediaTags}
          sourceCatalog={{
            agents,
            workspaces,
            agentPreferences: agentPreferences,
          }}
          hasNativeCheckpoint={forkRequest.hasNativeCheckpoint}
          listMachines={forkController?.listMachines}
          loadCatalog={forkController?.loadCatalog}
          onClose={() => setForkRequest(null)}
          onConfirm={(selection) => {
            if (forkController) return forkController.fork(forkRequest.turnId, selection);
            return useWorkbench
              .getState()
              .forkSession(forkRequest.turnId, { target: selection.target ?? undefined });
          }}
        />
      ) : null}
    </>
  );
}

/**
 * The user's own message, before the daemon has echoed it back.
 *
 * Drawn where the real one will be and dimmed, so it reads as this message
 * rather than as a different kind of thing that will be replaced by one. When it
 * fails it stays put: the text is here and nowhere else, and a red line at the
 * top of the window with an empty composer below it is how a message gets lost.
 */
function PendingBubble({
  pending,
  agentLabel,
}: {
  pending: PendingMessage;
  agentLabel: string | null;
}) {
  const retry = useWorkbench((state) => state.retryPending);
  const edit = useWorkbench((state) => state.editPending);
  const [slow, setSlow] = useState(() => Date.now() - pending.sentAtMs >= SLOW_START_MS);

  useEffect(() => {
    if (pending.error) return;
    const remaining = SLOW_START_MS - (Date.now() - pending.sentAtMs);
    if (remaining <= 0) {
      setSlow(true);
      return;
    }
    setSlow(false);
    const timer = window.setTimeout(() => setSlow(true), remaining);
    return () => window.clearTimeout(timer);
  }, [pending.sentAtMs, pending.error]);

  return (
    <div className="flex flex-col items-end gap-1.5" data-testid="pending-message">
      <MessageAttachments attachments={pending.attachments} pending={pending} />
      <MessageText text={pending.text} tone={pending.error ? "bg-accent/50" : "bg-accent/70"} />
      {pending.error ? (
        <div
          className="flex max-w-[80%] flex-wrap items-baseline justify-end gap-x-2 text-xs text-danger"
          role="alert"
        >
          <span className="min-w-0">{pending.messageId ? "接收待核对：" : "发送失败："}{pending.error}</span>
          <button type="button" className="text-accent" onClick={() => void retry(pending.messageId)}>
            重试
          </button>
          <button type="button" className="text-accent" onClick={() => edit(pending.messageId)}>
            编辑
          </button>
        </div>
      ) : slow ? (
        <p className="text-xs text-muted" role="status">
          {pending.messageId ? "正在确认消息接收…" : agentLabel ? `正在启动 ${agentLabel}…` : "正在启动 Agent…"}
        </p>
      ) : null}
    </div>
  );
}

function MessageAttachments({ attachments, pending }: { attachments: Attachment[]; pending?: PendingMessage }) {
  if (!attachments.length && !pending?.videoFiles?.length && !pending?.files?.length) return null;
  return (
    <div className="flex max-w-[80%] flex-wrap justify-end gap-1.5">
      {attachments.map((attachment, index) => {
        const url = attachmentPreviewUrl(attachment);
        return url ? (
          <img key={index} src={url} alt={attachment.name}
            className={`h-28 w-28 rounded-xl border border-line object-cover ${pending ? "opacity-70" : ""}`} />
        ) : pending ? <AttachmentLabel key={index} label={attachment.name} />
          : <FileAttachmentChip key={index} attachment={attachment} />;
      })}
      {pending?.videoFiles?.map((file, index) => <AttachmentLabel key={`video-${index}`} label={`视频 · ${file.name}`} />)}
      {pending?.files?.map((file, index) => <AttachmentLabel key={`file-${index}`} label={fileLabel("文件", file.name, file.size)} />)}
    </div>
  );
}

function fileLabel(kind: string, name: string, bytes?: number | null): string {
  const size = attachmentSizeLabel(bytes);
  return `${kind} · ${name}${size ? ` · ${size}` : ""}`;
}

function AttachmentLabel({ label }: { label: string }) {
  return <span className="rounded border border-line px-2 py-1 text-xs">{label}</span>;
}

function MessageText({ text, tone = "bg-accent" }: { text: string; tone?: string }) {
  return text ? <p className={`max-w-[80%] whitespace-pre-wrap rounded-2xl px-3 py-2 text-white ${tone}`}>{text}</p> : null;
}

function TimelineError({ message, announce = false }: { message: string; announce?: boolean }) {
  return (
    <div className="rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 text-danger" role={announce ? "alert" : undefined}>
      <p className="whitespace-pre-wrap break-words">{message}</p>
      <LogLink />
    </div>
  );
}

/** A short trigger label for the reasons adapters report; import-time
 * markers already carry an explanatory Chinese sentence worth showing. */
function compactionTrigger(reason: string): string {
  // The built-in agent reports manual compactions as "manual:cited".
  if (reason === "auto" || reason.startsWith("auto:")) return "自动";
  if (reason === "manual" || reason.startsWith("manual:")) return "手动";
  if (/[\u4e00-\u9fff]/.test(reason)) return reason;
  return "";
}

/** A dashed rule with a label, rendered at the exact spot a compaction
 * interrupted the work — inside the batch flow when the round layer carries
 * it, or between turns for markers no round owns (e.g. session imports). */
function CompactionMarker({ reason }: { reason: string }) {
  const trigger = compactionTrigger(reason);
  return (
    <div
      className="flex items-center gap-2 py-1"
      role="separator"
      data-testid="compaction-marker"
      title={`为腾出上下文空间，Agent 已把此线之前的对话压缩为摘要继续工作；聊天记录仍完整保留，但此前给出的细节要求可能需要重申。${reason ? `（${reason}）` : ""}`}
    >
      <span className="flex-1 border-t border-dashed border-line" aria-hidden="true" />
      <span className="flex items-center gap-1.5 text-xs text-muted">
        <span aria-hidden="true">🗜️</span>
        上下文压缩{trigger ? ` · ${trigger}` : ""}
      </span>
      <span className="flex-1 border-t border-dashed border-line" aria-hidden="true" />
    </div>
  );
}

/**
 * A forwarded capsule parked in a user message renders as a collapsed card,
 * not a text wall (proposal §3.6). The full text is one tap away.
 */
function ForwardedHistoryCard({ text, info }: { text: string; info: ForwardEnvelopeInfo }) {
  return <HistoryDisclosure kind="forward" text={text}>
    转发的会话历史
    {info.messageCount !== null ? ` · ${info.messageCount} 条` : ""}
    {info.sourceSessionId ? ` · 来自 ${info.sourceSessionId}` : ""}
  </HistoryDisclosure>;
}

/** Scripts present their notices on the left of the conversation. */
function SystemNotice({ text }: { text: string }) {
  const headline = (text.split("\n").find(line => line.trim()) ?? "").trim();
  return <HistoryDisclosure kind="system" text={text}>系统消息 · {headline}</HistoryDisclosure>;
}

function HistoryDisclosure({ kind, text, children }: {
  kind: "forward" | "system"; text: string; children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const system = kind === "system";
  return (
    <div
      data-testid={system ? "system-notice" : undefined}
      className={`max-w-[80%] border border-line bg-surface px-3 ${system ? "rounded-lg py-1.5" : "rounded-xl py-2"}`}
    >
      <button
        type="button"
        className="flex w-full items-center gap-2 text-left text-xs text-muted hover:text-fg"
        onClick={() => setOpen(current => !current)}
        aria-expanded={open}
      >
        <span aria-hidden>{system ? "⚙" : "↪"}</span>
        <span className="min-w-0 flex-1 truncate">{children}</span>
        <span className="shrink-0 text-faint">{open ? "收起" : "展开"}</span>
      </button>
      {open ? (
        <pre className="mt-2 max-h-72 overflow-auto rounded-lg border border-line bg-raised/50 p-2 font-mono text-[11px] whitespace-pre-wrap text-muted">
          {text}
        </pre>
      ) : null}
    </div>
  );
}

/** A stored file or video chip. Clicking opens the original through Asset
 * Preview; when the workspace context is unavailable it stays a plain label. */
function FileAttachmentChip({ attachment }: { attachment: Attachment }) {
  const artifact = useSessionArtifact();
  const openPreviewFloat = useWorkbench((state) => state.openPreviewFloat);
  const label = fileLabel(attachment.mime.startsWith("video/") ? "视频" : "文件", attachment.name, attachment.bytes);
  const target = sessionPreviewTarget(attachment.path, artifact);
  if (!target) {
    return <AttachmentLabel label={label} />;
  }
  return (
    <button
      type="button"
      title="打开文件"
      onClick={() => openPreviewFloat(target)}
      className="rounded border border-line px-2 py-1 text-xs hover:bg-raised"
    >
      {label}
    </button>
  );
}

function Item({ item }: { item: TimelineItem }) {
  switch (item.type) {
    case "userMessage": {
      const { origin, attachments, text } = item;
      if (origin?.sessionId === "system") {
        return <div className="flex flex-col items-start"><SystemNotice text={text} /></div>;
      }
      const parts = splitForwardMessage(text);
      return (
        <div className="flex flex-col items-end gap-1.5">
          {origin && (
            <span data-testid="user-message-origin" className="max-w-[80%] truncate text-xs text-muted"
              title={`${origin.machineName ?? origin.machineId} · ${origin.sessionId}`}>
              来自 Agent · {origin.machineName || origin.machineId} · {origin.sessionId}
            </span>
          )}
          <MessageAttachments attachments={attachments} />
          {parts.some(part => part.kind === "forward") ? parts.map((part, index) => part.kind === "forward"
            ? <ForwardedHistoryCard key={index} text={part.capsule} info={part.info} />
            : <MessageText key={index} text={part.text} />
          ) : <MessageText text={text} />}
        </div>
      );
    }

    case "assistantMessage":
      return (
        <div data-testid="assistant-message">
          <SessionMarkdown text={item.text} />
        </div>
      );

    case "reasoning":
      return <Reasoning text={item.text} />;

    case "toolCall":
      return (
        <ToolCallView
          name={item.name}
          status={item.status}
          detail={item.detail}
          images={item.images}
        />
      );

    case "todo":
      return (
        <ul className="space-y-1 rounded-lg border border-line bg-surface px-3 py-2">
          {item.items.map((entry, index) => (
            <li key={index} className={entry.status === "completed" ? "text-muted line-through" : ""}>
              {entry.text}
            </li>
          ))}
        </ul>
      );

    case "compaction":
      return <CompactionMarker reason={item.reason} />;

    case "error":
      return <TimelineError message={item.message} />;

    case "turnSummary":
      return null;
  }
}

/** How many one-line blobs the live window keeps in view. */
const LIVE_TAIL_ROWS = 5;

/**
 * Two phone lines of Chinese at text-sm, after the icon and counts take
 * their share. Longer text stays in the expanded body; hover is not a
 * reading path on a phone.
 */
const HEADER_FULLY_VISIBLE_CHARS = 32;

const HEADER_TITLE_CLASS = "min-w-0 flex-1 break-words line-clamp-2";

/** Manual toggle wins; otherwise the card follows the default for this moment. */
function useCardOpen(defaultOpen: boolean): {
  open: boolean;
  toggle(): void;
} {
  const [manualOpen, setManualOpen] = useState<boolean | null>(null);
  const open = manualOpen ?? defaultOpen;
  return { open, toggle: () => setManualOpen(!open) };
}

function formatTokenEstimate(tokens: number): string {
  return tokens >= 1000 ? `${(tokens / 1000).toFixed(1)}k` : String(tokens);
}

function isProcessItem(
  item: TimelineItem,
): item is Extract<TimelineItem, { type: "reasoning" | "toolCall" }> {
  return item.type === "reasoning" || item.type === "toolCall";
}

function processRowOverview(
  item: Extract<TimelineItem, { type: "reasoning" | "toolCall" }>,
): string {
  if (item.type === "reasoning") {
    return (
      item.text
        .replace(/\r\n/gu, "\n")
        .split("\n")
        .find((line) => line.trim())
        ?.trim() || "思考"
    );
  }
  switch (item.detail.kind) {
    case "overview":
      return item.detail.overview;
    case "shell":
      return item.detail.command;
    case "read":
    case "edit":
    case "write":
      return item.detail.path;
    case "search":
      return item.detail.query;
    case "fetch":
      return item.detail.url;
    case "plan":
      return "计划";
    case "subAgent":
      return item.detail.agent;
    case "unknown":
      return "";
  }
}

function processBlobsFromItems(items: TimelineItem[]): BlobOverview[] {
  return items.filter(isProcessItem).map((item) => {
    if (item.type === "reasoning") {
      return { itemId: item.id, kind: "reasoning" as const, overview: processRowOverview(item) };
    }
    const startedAtMs = item.startedAtMs;
    const finishedAtMs = item.finishedAtMs;
    const durationMs =
      startedAtMs != null && finishedAtMs != null && finishedAtMs >= startedAtMs
        ? finishedAtMs - startedAtMs
        : undefined;
    return {
      itemId: item.id,
      kind: "toolCall" as const,
      overview: processRowOverview(item),
      startedAtMs,
      durationMs,
      toolKind: toolKindFromDetail(item.detail),
      status: item.status,
    };
  });
}

function toolKindFromDetail(detail: ToolCallDetail) {
  switch (detail.kind) {
    case "overview":
      return detail.toolKind;
    case "subAgent":
      return "subAgent" as const;
    case "unknown":
      return "other" as const;
    default:
      return detail.kind;
  }
}

function provisionalProcessTitle(items: TimelineItem[], live: boolean): string {
  const firstReasoning = items.find((item) => item.type === "reasoning");
  if (firstReasoning?.type === "reasoning") {
    const line = processRowOverview(firstReasoning);
    return splitMonologue(line).first || line;
  }
  const firstTool = items.find((item) => item.type === "toolCall");
  if (firstTool?.type === "toolCall") return processRowOverview(firstTool);
  return live ? "进行中" : "工作过程";
}

function forkTurnEnd(items: TimelineItem[], turnId: string): number {
  const summary = items.findIndex(
    item => item.type === "turnSummary" && item.stats.turnId === turnId,
  );
  return summary < 0 ? items.length : summary + 1;
}

function projectTurns(
  items: TimelineItem[],
  rounds: readonly RoundSummary[],
  { starts }: ReturnType<typeof indexRounds>,
  layers: Record<string, Pick<RoundLayer, "trunks">>,
  excerpts: ReadonlySet<string>,
  active: boolean,
) {
  const anchoredRounds = new Set<string>();
  const markers = new Set(Object.values(layers).flatMap(layer =>
    layer.trunks.flatMap(trunk => trunk.batches.filter(batch => batch.marker).map(batch => batch.firstItemId)),
  ));
  let from = 0, promptAt = -1, latestPromptAt = -1, roundAt = 0;
  let round: RoundSummary | undefined;
  let final: Extract<TimelineItem, { type: "assistantMessage" }> | undefined;

  const take = (end: number, stats: TurnStats | null, liveTurn = false) => {
    const block = items.slice(from, end);
    const request = promptAt >= 0;
    const openings = [];
    while (roundAt < starts.length && starts[roundAt]!.position < end) {
      const opening = starts[roundAt++]!;
      const next = starts[roundAt]?.position ?? items.length;
      round = opening.round;
      final = round.outcome === "running" ? undefined : lastAssistantMessage(items, opening.position, next, true);
      if (items[opening.position]?.type === "userMessage") anchoredRounds.add(round.roundId);
      openings.push(opening);
    }
    if (request && openings.length === 0) round = final = undefined;
    const layer = round && layers[round.roundId];
    const processItems = block.filter(isProcessItem);
    const provisional = openings.length === 0 && !layer && request && (liveTurn || processItems.length > 0);
    const finalAssistant = final && block.includes(final) ? final :
      round && stats?.outcome === "completed" ? lastAssistantMessage(block) : undefined;
    const narrative = block.filter(item =>
      item !== finalAssistant &&
      (!request && !layer || !isProcessItem(item)) &&
      (item.type !== "assistantMessage" || !layer) &&
      (item.type !== "compaction" || !provisional && (!layer || !markers.has(item.id))),
    );
    const selectable = new Set<string>();
    for (const item of finalAssistant ? [...narrative, finalAssistant] : narrative) {
      if (isSelectableItem(item) && !excerpts.has(item.id)) selectable.add(item.id);
    }
    const key = stats?.turnId || (items[promptAt]?.id ?? block[0]?.id);
    promptAt = -1;
    from = end + Number(stats !== null);
    return {
      key, turn: { items: block, stats }, liveTurn, processItems, provisional, finalAssistant, narrative,
      startedRounds: openings.sort((a, b) => a.order - b.order).map(entry => entry.round),
      round, roundFinalText: final?.text, selectable: [...selectable],
    };
  };

  const turns: ReturnType<typeof take>[] = [];
  for (const [position, item] of items.entries()) {
    if (item.type === "userMessage") {
      if (promptAt >= 0) turns.push(take(position, null));
      latestPromptAt = promptAt = position;
    } else if (item.type === "turnSummary") {
      turns.push(take(position, item.stats));
    }
  }
  if (from < items.length || turns.length === 0) turns.push(take(items.length, null, active));
  return {
    turns: turns.map((turn, index) => ({ ...turn, key: turn.key ?? `loose-${index}` })),
    looseRounds: rounds.filter(round => !anchoredRounds.has(round.roundId)),
    latestPromptAt,
  };
}

function roundTrunkBodies(roundId: string, layer: Pick<RoundLayer, "trunks">, trunkBody: HistoryObjects["trunk"]) {
  return layer.trunks.map(summary => trunkBody(`${roundId}:${summary.index}`) ?? { summary, batches: [] });
}

function roundDisplay(
  round: RoundSummary, layers: HistoryObjects["layers"], trunkBody: HistoryObjects["trunk"],
  olderRequest: boolean, finalText?: string,
) {
  const layer = layers[round.roundId];
  const settled: RoundSummary = round.outcome === "running" && olderRequest
    ? { ...round, outcome: "completed", endedAtMs: round.endedAtMs || round.startedAtMs }
    : round;
  const bodies = layer?.trunks.map(summary => ({
    summary, detail: trunkBody(`${round.roundId}:${summary.index}`),
  })) ?? [];
  const gallery = finalGalleryFromTrunks(
    bodies.map(({ summary, detail }) => detail ?? { summary, batches: [] }), settled.outcome, finalText,
  );
  const hoisted = hoistedImageIds(gallery);
  const rows = bodies.flatMap(({ summary, detail }) => {
    if (finalText && summary.batches.length && summary.batches.every(batch => isFinalSummaryBatch(batch, finalText))) {
      return [];
    }
    const batches = detail && visibleProcessBatches(detail.batches, finalText, hoisted);
    return batches?.length === 0 && hoisted.size ? [] : [{ summary, batches }];
  });
  return { round: settled, layer, rows, last: bodies.at(-1), gallery, showGallery: round.outcome !== "running" };
}

function TurnBodyGallery({ gallery, markdown }: { gallery: BlobOverview[]; markdown?: string }) {
  const images = galleryNotInMarkdown(gallery, markdown);
  return images.length > 0 && (
    <div data-testid="turn-body-gallery"><HistoryImages blobs={images} documentSize /></div>
  );
}

function HistoryImages({ blobs, documentSize = false }: { blobs: BlobOverview[]; documentSize?: boolean }) {
  return <ImageThumbStrip size={documentSize ? "document" : undefined} images={blobs.map(blob => ({
    id: blob.itemId,
    alt: blob.overview,
    thumb: blob.thumb,
    path: blob.path,
    blob: blob.blob,
  }))} />;
}

function useDisplayClock(intervalMs?: number, startedAtMs?: number) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!intervalMs) return;
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [intervalMs, startedAtMs]);
  return now;
}

function ProcessCard({ title, open, toggle, metrics, children, batch = false }: {
  title: string;
  open: boolean;
  toggle(): void;
  metrics: ReactNode;
  children?: ReactNode;
  batch?: boolean;
}) {
  return (
    <div className={`overflow-hidden rounded-lg border border-line ${batch ? "bg-surface" : "bg-bg"}`}
      data-testid={batch ? "round-batch" : "round-trunk"}>
      <button type="button" className="flex w-full items-center gap-2 px-3 py-2 text-left"
        aria-expanded={open} onClick={toggle}>
        <span className="shrink-0" aria-hidden="true">{batch ? "💭" : "🧭"}</span>
        <span className={`${HEADER_TITLE_CLASS} ${batch ? "text-xs" : "text-sm font-medium"}`} title={title}>{title}</span>
        {metrics}
        <span className="shrink-0 text-xs text-accent" aria-hidden="true">{open ? "▴" : "▾"}</span>
      </button>
      {open && (batch ? children : <div className="space-y-2 px-2 pb-2">{children}</div>)}
    </div>
  );
}

function ProvisionalProcess({
  items,
  compactions = [],
  live,
  usage,
  turnStartedAtMs,
}: {
  items: TimelineItem[];
  compactions?: Extract<TimelineItem, { type: "compaction" }>[];
  live: boolean;
  usage?: Usage;
  turnStartedAtMs?: number;
}) {
  const blobs = processBlobsFromItems(items);
  const title = provisionalProcessTitle(items, live);
  const { open, toggle } = useCardOpen(live);
  const summary = liveProcessSummary(items, blobs.length, usage, turnStartedAtMs);
  const showElapsed = live && turnStartedAtMs != null;
  const now = useDisplayClock(showElapsed ? 1_000 : undefined, turnStartedAtMs);
  return (
    <div className="space-y-2" data-testid="round-progress">
      <ProcessCard title={title} open={open} toggle={toggle} metrics={<>
        {summary ? <SummaryMetrics summary={summary} live liveSpan /> :
          <span className="shrink-0 text-xs text-muted">{blobs.length} 项</span>}
        {showElapsed && <span className="shrink-0 text-xs text-muted">
          耗时 {formatDuration(Math.max(0, now - turnStartedAtMs))}
        </span>}
      </>}>
        {open && <>
          {compactions.map((item) => <CompactionMarker key={item.id} reason={item.reason} />)}
          <LiveTail blobs={blobs} />
        </>}
      </ProcessCard>
    </div>
  );
}

/** A live process has not yet been written to the round layer. */
function liveProcessSummary(
  items: TimelineItem[],
  blobCount: number,
  usage: Usage | undefined,
  turnStartedAtMs: number | undefined,
): RoundTrunkSummary | undefined {
  let startedAtMs: number | undefined;
  let toolDurationMs = 0;
  const now = Date.now();
  for (const item of items) {
    const at =
      item.type === "toolCall"
        ? item.startedAtMs
        : "receivedAtMs" in item
          ? item.receivedAtMs
          : undefined;
    if (at != null && (startedAtMs == null || at < startedAtMs)) startedAtMs = at;
    if (item.type === "toolCall" && item.startedAtMs != null) {
      toolDurationMs += Math.max(0, (item.finishedAtMs ?? now) - item.startedAtMs);
    }
  }
  startedAtMs = startedAtMs ?? turnStartedAtMs;
  const llmRounds = usage && usage.llmRounds > 0 ? usage.llmRounds : undefined;
  if (startedAtMs == null && llmRounds == null) return undefined;
  return {
    index: 0,
    firstItemId: "",
    blobCount,
    title: "",
    batches: [],
    llmRounds,
    startedAtMs,
    toolDurationMs: toolDurationMs > 0 ? toolDurationMs : undefined,
  };
}

function RoundProgress({
  display,
  processItems = [],
  live = false,
  liveUsage,
  turnStartedAtMs,
}: {
  display: ReturnType<typeof roundDisplay>;
  processItems?: TimelineItem[];
  live?: boolean;
  liveUsage?: Usage;
  turnStartedAtMs?: number;
}) {
  const { round, layer, rows, last } = display;
  const loadRound = useWorkbench(state => state.loadRound);
  const loadTrunk = useWorkbench(state => state.loadTrunk);
  const index = last?.summary.index;
  const detail = last?.detail;
  useEffect(() => {
    if (!layer) void loadRound(round.roundId);
    else if (round.outcome !== "running" && index !== undefined && !detail) {
      void loadTrunk(round.roundId, index).catch(() => undefined);
    }
  }, [layer, index, detail, loadRound, loadTrunk, round.outcome, round.roundId]);

  if (!layer) {
    const occupy = live || round.outcome === "running" || processItems.length > 0;
    if (!occupy) return null;
    return (
      <ProvisionalProcess
        items={processItems}
        live={live || round.outcome === "running"}
        usage={liveUsage}
        turnStartedAtMs={turnStartedAtMs}
      />
    );
  }

  return (
    <div className="space-y-2" data-testid="round-progress">
      {layer.nextCursor ? (
        <button
          type="button"
          className="w-full rounded-lg px-2 py-1 text-xs text-accent hover:bg-surface"
          onClick={() => void loadRound(round.roundId, layer.nextCursor ?? undefined)}
        >
          加载更早过程
        </button>
      ) : null}
      {rows.map((row, index) => (
        <TrunkCard key={row.summary.index} roundId={round.roundId} {...row}
          live={round.outcome === "running"}
          active={round.outcome === "running" && index === rows.length - 1} />
      ))}
    </div>
  );
}

function SummaryMetrics({
  summary,
  live = false,
  liveSpan = false,
}: {
  summary: RoundTrunkSummary | RoundBatchSummary;
  live?: boolean;
  liveSpan?: boolean;
}) {
  const now = useDisplayClock(live && summary.startedAtMs != null ? (liveSpan ? 1_000 : 30_000) : undefined, summary.startedAtMs);
  if (summary.llmRounds == null && summary.startedAtMs == null) {
    return <span className="shrink-0 text-xs text-muted">{summary.blobCount} 项</span>;
  }
  const durationMs =
    liveSpan && summary.startedAtMs != null
      ? Math.max(0, now - summary.startedAtMs)
      : summary.durationMs;
  const top: string[] = [];
  if (summary.llmRounds != null) top.push(`${summary.llmRounds} 轮`);
  if (durationMs != null) top.push(formatDuration(durationMs));
  const bottom: string[] = [];
  if (summary.startedAtMs != null) bottom.push(relativeTime(summary.startedAtMs, now));
  if (summary.toolDurationMs != null && summary.toolDurationMs > 0) {
    bottom.push(`工具 ${formatToolDuration(summary.toolDurationMs)}`);
  }
  return (
    <span className="flex shrink-0 flex-col items-end leading-tight" data-testid="summary-metrics">
      {top.length > 0 ? <span className="text-xs text-muted">{top.join(" · ")}</span> : null}
      {bottom.length > 0 ? (
        <span className="text-[10px] text-faint">{bottom.join(" · ")}</span>
      ) : null}
    </span>
  );
}

function TrunkCard({ roundId, summary, batches, live, active }: {
  roundId: string;
  summary: RoundTrunkSummary;
  batches?: RoundBatch[];
  live: boolean;
  active: boolean;
}) {
  const loadTrunk = useWorkbench((state) => state.loadTrunk);
  const { open, toggle } = useCardOpen(active);
  useEffect(() => {
    if (open && !batches) void loadTrunk(roundId, summary.index).catch(() => undefined);
  }, [batches, loadTrunk, open, roundId, summary.index]);
  const firstBatch = batches?.[0];
  const flattenCompleted =
    !live && batches?.length === 1 && !firstBatch?.summary.marker ? firstBatch : undefined;
  const singleBatchTitle = splitMonologue(firstBatch?.monologue ?? "").first;
  const trunkTitle = singleBatchTitle || progressTitle(summary.title);
  const liveBlobs = live ? (batches?.flatMap((batch) => batch.blobs) ?? []) : [];

  return (
    <ProcessCard title={trunkTitle} open={open} toggle={toggle}
      metrics={<SummaryMetrics summary={summary} live={live && active} />}>
      {open && <>
        {!batches && <p className="px-2 py-1 text-xs text-muted">正在加载…</p>}
        {flattenCompleted ? (
          <BatchContent batch={flattenCompleted}
            monologue={monologueAfterTitle(flattenCompleted.monologue ?? "", trunkTitle)} />
        ) : batches?.map((batch) =>
          batch.summary.marker ? (
            <CompactionMarker key={batch.summary.firstItemId} reason={batch.summary.marker} />
          ) : isImageOnlyBatch(batch) ? (
            <ImageBatchCard key={batch.summary.index} batch={batch} />
          ) : (
            <BatchCard key={batch.summary.index} batch={batch} />
          )
        )}
        {live && active && <LiveTail blobs={liveBlobs} />}
      </>}
    </ProcessCard>
  );
}

function ImageBatchCard({ batch }: { batch: RoundBatch }) {
  const images = batch.blobs.filter((blob) => blob.kind === "image");
  if (images.length === 0) return null;
  return (
    <div
      className="overflow-hidden rounded-lg border border-line bg-surface px-2 py-2"
      data-testid="round-image-batch"
    >
      <HistoryImages blobs={images} />
    </div>
  );
}

function BatchCard({ batch }: { batch: RoundBatch }) {
  const { open, toggle } = useCardOpen(false);
  const monologue = batch.monologue ?? "";
  const title = splitMonologue(monologue).first || batch.summary.text;
  return (
    <ProcessCard batch title={title} open={open} toggle={toggle} metrics={<SummaryMetrics summary={batch.summary} />}>
      {open && <BatchContent batch={batch} monologue={monologueAfterTitle(monologue, title)} />}
    </ProcessCard>
  );
}

function BatchContent({
  batch,
  monologue = batch.monologue,
}: {
  batch: RoundBatch;
  monologue?: string;
}) {
  const images = batch.blobs.filter((blob) => blob.kind === "image");
  const rows = batch.blobs.filter((blob) => blob.kind !== "image");
  return (
    <div className="space-y-1 px-2 pb-2">
      {monologue ? (
        <div className="px-1 py-1 text-sm" data-testid="batch-monologue">
          <SessionMarkdown text={monologue} />
        </div>
      ) : null}
      {images.length > 0 ? (
        <HistoryImages blobs={images} />
      ) : null}
      {rows.map((blob) => <BlobRow key={blob.itemId} blob={blob} />)}
    </div>
  );
}

function LiveTail({ blobs }: { blobs: BlobOverview[] }) {
  const tail = blobs.slice(-LIVE_TAIL_ROWS);
  return (
    <div className="overflow-hidden rounded-md border border-line bg-bg" data-testid="live-tail">
      {tail.length === 0 ? (
        <p className="px-2 py-1.5 text-xs text-muted">进行中</p>
      ) : (
        tail.map((blob) => (
          <div key={blob.itemId} className="px-2 py-1.5 text-xs">
            <BlobLine blob={blob} testId="live-blob-row" />
          </div>
        ))
      )}
    </div>
  );
}

function splitMonologue(monologue: string): { first: string; rest: string } {
  const lines = monologue.replace(/\r\n/gu, "\n").split("\n");
  while (lines[0]?.trim() === "") lines.shift();
  const firstLine = lines.shift()?.trim() ?? "";
  const ends = [...firstLine.matchAll(/[。！？!?]|[.](?=\s|$)/gu)];
  const longEnough = ends.find(
    (match) =>
      [...firstLine.slice(0, (match.index ?? 0) + match[0].length)].filter(
        (character) => !/\s/u.test(character),
      ).length > 15,
  );
  const end = longEnough
    ? (longEnough.index ?? 0) + longEnough[0].length
    : firstLine.length;
  const first = firstLine.slice(0, end).trim().replace(/(?:\.{3}|…)+$/u, "");
  const sameLineRest = firstLine.slice(end).trim();
  const rest = [sameLineRest, ...lines].filter(Boolean).join("\n").trim();
  return { first, rest };
}

function headerShowsFullText(text: string): boolean {
  return [...text].filter((character) => !/\s/u.test(character)).length <= HEADER_FULLY_VISIBLE_CHARS;
}

function monologueAfterTitle(monologue: string, title: string): string {
  const { first, rest } = splitMonologue(monologue);
  if (!headerShowsFullText(first) || !headerShowsFullText(title)) return monologue;
  const comparable = (text: string) =>
    normalizeProgressTitle(text)
      .replace(/[\p{P}\p{S}\s]/gu, "")
      .toLocaleLowerCase();
  const firstKey = comparable(first);
  const titleKey = comparable(title);
  const duplicate =
    firstKey.length >= 4 &&
    titleKey.length >= 4 &&
    (firstKey.startsWith(titleKey) || titleKey.startsWith(firstKey));
  return duplicate ? rest : monologue;
}

function normalizeProgressTitle(title: string): string {
  const normalized = title
    .trim()
    .replace(/^我(?:会|将|要|准备)?(?:先|再|继续|开始)?\s*/, "")
    .replace(/^接下来(?:我)?(?:会|将|要)?\s*/, "")
    .replace(/^现在(?:我)?(?:会|将|要)?\s*/, "");
  return normalized || title.trim();
}

function progressTitle(title: string): string {
  const normalized = normalizeProgressTitle(title);
  return splitMonologue(normalized).first || normalized.replace(/(?:\.{3}|…)+$/u, "").trim();
}

function blobKindMark(blob: BlobOverview): string {
  if (blob.kind === "reasoning") return "💭";
  if (blob.kind === "image") return "🖼";
  return kindEmoji(blob.toolKind ?? "other");
}

function blobKindLabel(blob: BlobOverview): string {
  if (blob.kind === "reasoning") return "思考";
  if (blob.kind === "image") return "图片";
  return kindLabel(blob.toolKind ?? "other");
}

function formatToolDuration(ms: number): string {
  if (ms < 100) return "<0.1s";
  if (ms < 10_000) return `${(ms / 1000).toFixed(1)}s`;
  return formatDuration(ms);
}

function BlobTiming({ blob, now }: { blob: BlobOverview; now: number }) {
  if (blob.kind !== "toolCall" || blob.startedAtMs == null) return null;
  const running =
    blob.status === "pending" || blob.status === "running" || blob.durationMs == null;
  const duration = blob.durationMs ?? Math.max(0, now - blob.startedAtMs);
  return (
    <span className="shrink-0 text-muted" data-testid="blob-timing">
      {running ? "进行中" : relativeTime(blob.startedAtMs, now)} · {formatToolDuration(duration)}
    </span>
  );
}

function BlobLine({ blob, testId }: { blob: BlobOverview; testId?: string }) {
  const live =
    blob.kind === "toolCall" && blob.startedAtMs != null && blob.durationMs == null;
  const now = useDisplayClock(blob.startedAtMs != null ? (live ? 1_000 : 60_000) : undefined, blob.startedAtMs);
  return (
    <span className="flex min-w-0 flex-1 items-center gap-2" data-testid={testId}>
      <span className="shrink-0" role="img" aria-label={blobKindLabel(blob)}>
        {blobKindMark(blob)}
      </span>
      <span className="min-w-0 flex-1 truncate">{blob.overview}</span>
      <BlobTiming blob={blob} now={now} />
    </span>
  );
}

function BlobRow({ blob }: { blob: BlobOverview }) {
  const payload = useHistoryObjects(objects => blob.blob && objects.blob(blob.blob.id));
  const fetchBlobPayloads = useWorkbench((state) => state.fetchBlobPayloads);
  const [open, setOpen] = useState(false);
  return (
    <div className="rounded-md bg-bg" data-testid="blob-row">
      <button
        type="button"
        className="flex w-full items-center gap-2 px-2 py-1.5 text-left text-xs"
        aria-expanded={open}
        disabled={!blob.blob}
        onClick={() => {
          const next = !open;
          setOpen(next);
          const sessionId = useWorkbench.getState().activeSessionId;
          if (next && blob.blob && !payload && sessionId) void fetchBlobPayloads(sessionId, [blob.blob]);
        }}
      >
        <BlobLine blob={blob} />
        {blob.blob ? <span className="shrink-0 text-accent">{open ? "收起" : "详情"}</span> : null}
      </button>
      {open ? (
        <div className="max-h-96 overflow-auto border-t border-line p-2 text-xs">
          {payload ? <BlobPayloadView blob={blob} value={payload.value} /> : "正在加载…"}
        </div>
      ) : null}
    </div>
  );
}

function BlobPayloadView({ blob, value }: { blob: BlobOverview; value: unknown }) {
  if (blob.kind === "reasoning") {
    const text = reasoningText(value);
    return text ? (
      <div className="whitespace-pre-wrap text-sm leading-relaxed" data-testid="reasoning-text">
        {text}
      </div>
    ) : (
      <Markdown text={yamlMarkdown(value)} />
    );
  }

  const edit = editPayload(value);
  if (edit) {
    return (
      <div className="space-y-2">
        <p className="font-mono text-xs text-muted">{edit.path}</p>
        <div className="whitespace-pre-wrap break-all font-mono text-xs leading-relaxed" data-testid="blob-diff">
          <DiffLines text={edit.diff} />
        </div>
      </div>
    );
  }

  return <Markdown text={yamlMarkdown(value)} />;
}

function reasoningText(value: unknown): string | undefined {
  if (typeof value === "string") return value;
  const record = jsonObject(value);
  return typeof record?.text === "string" ? record.text : undefined;
}

function editPayload(value: unknown): { path: string; diff: string } | undefined {
  const item = jsonObject(value);
  const detail = jsonObject(item?.detail);
  if (detail?.kind !== "edit" || typeof detail.diff !== "string") return undefined;
  return {
    path: typeof detail.path === "string" ? detail.path : "",
    diff: detail.diff,
  };
}

function jsonObject(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function yamlMarkdown(value: unknown): string {
  const yaml = toYaml(value, { lineWidth: 0 }).trimEnd();
  const longestFence = Math.max(
    0,
    ...Array.from(yaml.matchAll(/`+/gu), (match) => match[0].length),
  );
  const fence = "`".repeat(Math.max(3, longestFence + 1));
  return `${fence}yaml\n${yaml}\n${fence}`;
}

function lastAssistantMessage(
  items: TimelineItem[], start = 0, end = items.length, afterProcess = false,
): Extract<TimelineItem, { type: "assistantMessage" }> | undefined {
  for (let index = end - 1; index >= start; index--) {
    const item = items[index]!;
    if (afterProcess && isProcessItem(item)) return;
    if (item.type === "assistantMessage" && (afterProcess || item.text.length > 0)) return item;
  }
  return undefined;
}

function countTools(items: TimelineItem[]): number {
  const count = (item: TimelineItem): number => {
    if (item.type !== "toolCall") return 0;
    if (item.detail.kind !== "subAgent") return 1;
    return 1 + item.detail.items.reduce((total, child) => total + count(child), 0);
  };
  return items.reduce((total, item) => total + count(item), 0);
}

const EMPTY_USAGE: Usage = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  llmRounds: 0,
  toolOutputTokens: 0,
  compactionCount: 0,
  outputRateEstimated: false,
};

function uncachedTokens(usage: Usage): number {
  return usage.inputTokens >= usage.cacheReadTokens
    ? usage.inputTokens - usage.cacheReadTokens
    : usage.inputTokens;
}

/** A token count the provider actually sent, or an em-dash when it never did. */
function reportedTokens(value: number): string {
  return value > 0 ? formatTokens(value) : "—";
}

function estimateToolOutputTokens(items: TimelineItem[]): number {
  const textOf = (item: TimelineItem): string => {
    if (item.type !== "toolCall") return "";
    switch (item.detail.kind) {
      case "overview":
      case "shell":
        return item.detail.output;
      case "read":
        return item.detail.content;
      case "edit":
        return item.detail.diff;
      case "search":
        return item.detail.matches
          .map((entry) => (entry.preview ? `${entry.path}:${entry.preview}` : entry.path))
          .join("\n");
      case "fetch":
        return item.detail.summary;
      case "plan":
        return item.detail.markdown;
      case "subAgent":
        return item.detail.items.map(textOf).join("\n");
      case "unknown": {
        const raw = item.detail.raw as { output?: unknown };
        return typeof raw.output === "string" ? raw.output : "";
      }
      default:
        return "";
    }
  };
  return items.reduce((total, item) => total + Math.floor((textOf(item).length + 3) / 4), 0);
}

function runtimeLabels(
  agents: AgentInfo[],
  agentId: string | null,
  modelId: string | null,
): { agent: string; model: string } {
  const agent = agents.find((candidate) => candidate.id === agentId);
  const resolvedModelId = modelId ?? agent?.catalog.defaultModel ?? null;
  const model = agent?.catalog.models.find((candidate) => candidate.id === resolvedModelId);
  return {
    agent: agent ? resolveAgentPresentation(agent).label : agentId ?? "未知 Agent",
    model: resolvedModelId
      ? resolveModelPresentation({
          agentId: agentId ?? "",
          modelId: resolvedModelId,
          modelLabel: model?.label,
        }).fullLabel
      : "默认模型",
  };
}

function TurnFooter({
  stats,
  liveUsage,
  liveStartedAtMs,
  liveItems,
  hideElapsed = false,
  agentLabel,
  modelLabel,
  canFork,
  onFork,
  onSelect,
}: {
  stats?: TurnStats;
  liveUsage?: Usage | null;
  liveStartedAtMs?: number;
  liveItems?: TimelineItem[];
  /** The process card already shows elapsed time, so the footer does not repeat it. */
  hideElapsed?: boolean;
  agentLabel: string;
  modelLabel: string;
  canFork: boolean;
  onFork?: () => void;
  /** Enters selection mode with this turn checked; absent while selecting. */
  onSelect?: () => void;
}) {
  const live = !stats;
  const now = useDisplayClock(live ? 1_000 : 60_000);
  const [details, setDetails] = useState(false);

  const duration = stats?.durationMs ?? Math.max(0, now - (liveStartedAtMs ?? now));
  const usage = stats?.usage ?? (live ? (liveUsage ?? EMPTY_USAGE) : undefined);
  const tools = stats?.toolCalls ?? (liveItems && countTools(liveItems));
  const toolOut =
    usage?.toolOutputTokens ||
    (liveItems ? estimateToolOutputTokens(liveItems) : 0);
  const rounds = usage?.llmRounds ?? 0;
  const tokenStatus = usage?.tokenUsageStatus ?? (usage && (usage.inputTokens || usage.outputTokens || usage.cacheReadTokens || usage.cacheWriteTokens) ? "reported" : "unavailable");
  const tokenLabel = tokenStatus === "unavailable" ? "未提供 token 统计"
    : `${formatTokens(usage!.outputTokens)} 输出 tokens${tokenStatus === "partial" ? "（部分统计）" : ""}`;
  const forkTitle = canFork
    ? live
      ? "从当前进行中的内容重建分支"
      : "从这个 turn 创建分支并选择标签"
    : "当前没有匹配所选标签的可用 Agent 与模型";

  return (
    <footer className="ml-auto max-w-full text-xs text-muted" data-testid="turn-footer">
      <div className="flex flex-wrap items-center justify-end gap-x-2 gap-y-1">
        <span title={`Agent：${agentLabel}`}>{agentLabel}</span>
        <span aria-hidden="true">·</span>
        <span title={`模型：${modelLabel}`}>{modelLabel}</span>
        <span aria-hidden="true">·</span>
        <button
          type="button"
          className="text-accent"
          aria-expanded={details}
          onClick={() => setDetails((value) => !value)}
        >
          {tokenLabel}
          <span aria-hidden="true">{details ? " ▴" : " ▾"}</span>
        </button>
        <button
          type="button"
          className="text-accent disabled:cursor-not-allowed disabled:text-faint"
          disabled={!canFork}
          title={forkTitle}
          onClick={onFork}
        >
          Fork
        </button>
        {onSelect ? (
          <button
            type="button"
            className="text-accent"
            title="进入多选并选中本 Turn，继续点选上方或下方消息可连选"
            onClick={onSelect}
          >
            选择
          </button>
        ) : null}
      </div>
      {details ? (
        <div className="mt-1 flex flex-wrap justify-end gap-x-3 rounded-md bg-raised px-2 py-1">
          {hideElapsed ? null : (
            <span data-testid="turn-timing">
              {stats ? relativeTime(stats.finishedAtMs, now) : "进行中"} · 耗时 {formatDuration(duration)}
            </span>
          )}
          <span data-testid="usage-summary">
            {usage
              ? `本 Turn · input(cached:${tokenStatus === "unavailable" ? "—" : formatTokens(usage.cacheReadTokens)}, uncached:${tokenStatus === "unavailable" ? "—" : formatTokens(uncachedTokens(usage))}) output ${tokenStatus === "unavailable" ? "—" : formatTokens(usage.outputTokens)}${tokenStatus === "partial" ? "（部分统计）" : ""} · 工具 ${tools} 次 · 模型 ${rounds} 轮 · 工具输出约 ${reportedTokens(toolOut)} tokens`
              : "—"}
          </span>
          {usage && usage.compactionCount > 0 ? (
            <span data-testid="usage-compactions">压缩 {usage.compactionCount}</span>
          ) : null}
          {usage?.avgTtftMs != null ? (
            <span data-testid="usage-ttft">TTFT {formatDuration(usage.avgTtftMs)}</span>
          ) : null}
          {usage?.avgOutputRateTps != null ? (
            <span
              data-testid="usage-rate"
              title={
                usage.outputRateEstimated
                  ? "可见输出文本(chars/4) ÷ 各轮生成时间之和（不含 TTFT 与工具执行）；该 Agent 未上报 output token，为估算值"
                  : "Provider 上报 output tokens ÷ 各轮生成时间之和（不含 TTFT 与工具执行）"
              }
            >
              {usage.outputRateEstimated ? "~" : ""}
              {usage.avgOutputRateTps.toFixed(1)} tok/s
            </span>
          ) : null}
        </div>
      ) : null}
    </footer>
  );
}

function relativeTime(timestamp: number, now: number): string {
  const seconds = Math.max(0, Math.floor((now - timestamp) / 1_000));
  if (seconds < 60) return "刚刚";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} 分钟前`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时前`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days} 天前`;
  return new Intl.DateTimeFormat("zh-CN", { month: "short", day: "numeric" }).format(timestamp);
}

function formatDuration(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1_000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const rest = seconds % 60;
  if (minutes < 60) return rest ? `${minutes}m ${rest}s` : `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const remainder = minutes % 60;
  return remainder ? `${hours}h ${remainder}m` : `${hours}h`;
}

function formatTokens(value: number): string {
  if (value < 1_000) return String(value);
  if (value < 1_000_000) return `${(value / 1_000).toFixed(value < 10_000 ? 1 : 0)}k`;
  return `${(value / 1_000_000).toFixed(1)}m`;
}

/** Collapsed by default: it is context, not the answer. */
function Reasoning({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="rounded-lg border border-line bg-raised px-3 py-2 text-xs text-muted">
      <button type="button" onClick={() => setOpen((value) => !value)} className="text-accent">
        {open ? "收起思考过程" : "思考过程"}
      </button>
      {open ? (
        <div className="mt-1">
          <SessionMarkdown text={text} />
        </div>
      ) : null}
    </div>
  );
}

function SessionMarkdown({ text }: { text: string }) {
  const artifact = useSessionArtifact();
  return <Markdown text={text} artifact={artifact} />;
}
