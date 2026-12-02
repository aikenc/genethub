import { DetailBackButton } from "../ui/ListLayout";
import { WORKBENCH_SPLIT_WIDTH } from "../ui/breakpoints";
import "../ui/entity-lists.css";
import { usePageNavigation } from "./usePageNavigation";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type {
  ForkTransfer,
  ForkTarget,
  HistoryCoverage,
  SessionSummary,
} from "@genehub/proto";

import { ChangesPanel } from "../changes/ChangesPanel";
import { claimMachine, deviceName } from "../devices/claim";
import { emitClientDiagnostic } from "../diagnostics";
import { MachineConnections, dialOf, type MachineLease } from "../protocol/machine-connections";
import { MachineConnectionsContext } from "../protocol/machine-connection-context";
import { readRecentSessions } from "../protocol/session-pages";
import { DevicesPanel } from "../devices/DevicesPanel";
import { FilesPanel } from "../files/FilesPanel";
import { BackgroundBadge } from "../processes/BackgroundBadge";
import { ProcessesPanel } from "../processes/ProcessesPanel";
import { detectHost, type Endpoint, type Host } from "../host";
import { setLandingIntent } from "../location/landing";
import { encodeTabToken, expandLocator, expandPreviewPath, locatorsMatch } from "../location/locator";
import { readWorkbenchDialog, readWorkbenchLocation, useWorkbenchHrefSync } from "../location/sync";
import { useWorkbenchDocumentTitle } from "../location/title";
import { NEW_SESSION_ID, scopedWorkbenchLocation } from "../location/workbench";
import type { Target } from "../host";
import { LogsPanel } from "../logs/LogsPanel";
import { PreviewFloat } from "../preview/PreviewFloat";
import { Client, type ProtocolDial } from "../protocol/client";
import { SettingsPanel } from "../settings/SettingsPanel";
import { readRtcEnabled } from "../settings/rtc";
import { Composer, resolveComposerPhase } from "../session/Composer";
import { NewSessionPanel } from "../session/NewSessionPanel";
import { PermissionCard } from "../session/Permission";
import { ProviderConfigurationCard } from "../settings/ProviderConfigurationCard";
import { TimelineView } from "../session/TimelineView";
import { InputDelivery } from "../session/InputDelivery";
import { humanController } from "../session/attention";
import type {
  ForkController,
  ForwardController,
  ForwardTarget,
} from "../session/TimelineView";
import type { ForkMachineOption } from "../session/ForkDialog";
import type { MachineCatalog } from "../session/MachineCatalogPicker";
import { useWorkbench, workbenchForClient } from "../session/store";
import {
  mediaTagsForTimeline,
  normalizeTags,
  normalizeAgentPreferences,
  resolveTagRoute,
} from "../session/capability-preferences";
import { MachineSummaryDirectory, type MachineSummary } from "../protocol/summary-directory";
import { SessionCoordination } from "../session/SessionCoordination";
import { MachineDirectoryLists } from "./MachineDirectoryLists";
import { ToolsMenu } from "../shell/ToolsMenu";
import { WorkbenchNavigation } from "../shell/WorkbenchNavigation";
import { AgentDetailsEnvironment } from "../workspace/AgentDetails";
import { draftIdentities, readLocalDraft, saveLocalDraft, hasLocalDraftContent } from "../session/localConversation";
import { SessionHeading } from "../session/SessionHeading";
import type { ExtraTab } from "../shell/tabs";
import { TitleBar } from "../shell/TitleBar";
import { useTheme } from "../theme/store";
import { TerminalPanel } from "../terminal/TerminalPanel";
import { UpdateToast } from "../updates/UpdateToast";
import { AgentConfigDialog } from "../agents/AgentConfigDialog";
import { AgentRequestDialog } from "../agents/AgentRequestDialog";
import { OpenProject, type OpenWorkspaceHandle } from "../workspace/OpenProject";
import { WorkspaceAffordance } from "../workspace/WorkspaceAffordance";
import { WorkspaceIcon } from "../workspace/WorkspaceIcon";
import { PreviewEntryStrip } from "../workspace/PreviewEntryStrip";
import type { SpeechInputProblem } from "../speech/useSpeechInput";
import { canStartAgent } from "../presentation/catalog/resolve";

/**
 * Both defaults live out here, and they have to.
 *
 * A default written inline is a new value on every render, and both of these
 * are effect dependencies: the effect below would tear down its connection and
 * open another one every time anything changed, which React rightly treats as
 * a runaway loop and answers by rendering nothing at all.
 */
const openConnection = (
  endpoint: Endpoint,
  redial: () => Promise<string | ProtocolDial>,
) =>
  new Client({
    bulk: endpoint.bulk,
    url: endpoint.url,
    redial,
    credential: endpoint.credential,
    channelCredential: endpoint.channelCredential,
    fabricRouteTicket: endpoint.fabricRouteTicket,
    fabricAuthorizationExpiresAt: endpoint.fabricAuthorizationExpiresAt,
    localServerProof: endpoint.localServerProof,
    rtcEnabled: readRtcEnabled(),
    onDiagnostic: emitClientDiagnostic,
  });

/**
 * Everything a dialog can do with a machine that is not the one on screen:
 * read its catalogs and sessions, create and send on it, and — only when the
 * user asks — jump over to what was made. Fork and Forward both speak to
 * machines through this, so the dialing details live in exactly one place.
 */
interface MachineBroker {
  sourceMachine: ForkMachineOption;
  listMachines(): Promise<ForkMachineOption[]>;
  loadCatalog(machine: ForkMachineOption): Promise<MachineCatalog>;
  loadSessions(machine: ForkMachineOption): Promise<SessionSummary[]>;
  /** One connection for the whole delivery: create when asked, then send. */
  deliverForward(
    machine: ForkMachineOption,
    target: ForwardTarget,
    capsule: string,
  ): Promise<{ sessionId: string }>;
  createFork(
    machine: ForkMachineOption,
    transfer: ForkTransfer,
    target: ForkTarget,
  ): Promise<SessionSummary>;
  jumpTo(machine: ForkMachineOption, sessionId: string): void;
}

/**
 * The workbench shell: left session tree, closable tabs, chat in the middle,
 * Workspace changes/files optionally docked on the right. Chat stays open while the
 * right panel is used — looking at a diff must not hide the conversation.
 */
export function App({
  host = detectHost(),
  connect = openConnection,
  extraTabs = [],
  claim = claimMachine,
  welcome,
  mobileTools,
  desktopTools,
  sidebarMenu,
  onReportSpeechProblem,
  onReportSession,
}: {
  host?: Host;
  /**
   * `redial` asks the shell where to connect *now*, and is used for retries.
   * Some addresses cannot be used twice — a forwarding ticket is spent by the
   * connection that used it — so a client that kept redialling the first one
   * would give up for good at the first dropped socket.
   */
  connect?: (
    endpoint: Endpoint,
    redial: () => Promise<string | ProtocolDial>,
  ) => Client;
  /**
   * Pages contributed by whoever embedded this package. Passing none is the
   * plain workbench, which is exactly what a self-hosted deployment wants.
   */
  extraTabs?: ExtraTab[];
  claim?: typeof claimMachine;
  /**
   * What to show when this browser knows of no machine yet. A deployment that
   * can offer a way out of that — sign in, start something — puts it here.
   * Without it the page can only say what happened, which is all a self-hosted
   * copy honestly can say: someone has to pair a machine first.
   */
  welcome?: () => React.ReactNode;
  /** Product-specific actions shown with the workbench tools on phones. */
  mobileTools?: React.ReactNode;
  /** Product-specific actions shown with the workbench tools on desktop. */
  desktopTools?: React.ReactNode;
  /** Product-specific global actions in the right-hand 全局 section. */
  sidebarMenu?: React.ReactNode;
  /** Opens the embedding product's feedback flow with content-free speech metadata. */
  onReportSpeechProblem?(problem: SpeechInputProblem): void;
  /** Opens the embedding product feedback flow for this exact conversation. */
  onReportSession?(sessionId: string, initialDescription?: string): void;
}) {
  const [endpoint, setEndpoint] = useState<Endpoint | null | "loading">(
    "loading",
  );
  // Null means "wherever the shell points by default", which on the desktop is
  // this computer and in a browser is the address it was opened with. It only
  // becomes an id when someone picks a *remote* machine, because from then on
  // the shell's default is the wrong answer and has to stop being consulted.
  const [target, setTarget] = useState<string | null>(null);
  // Decided during the first render, not in an effect. An effect would run
  // after the one below it has already resolved an endpoint, and the page
  // would connect uncredentialed while the pairing was still in flight.
  const [claiming, setClaiming] = useState<
    "idle" | "working" | { error: string }
  >(() => (host.pendingPairing?.() ? "working" : "idle"));
  const {sessionsOpen, setSessionsOpen, section, setSection, back: backPage, replaceNextPage,
    rootNextPage, nested, overviewSurface, setOverviewSurface} = usePageNavigation();
  const expertCreator = useRef<OpenWorkspaceHandle>(null);
  const [composerHeight, setComposerHeight] = useState(128);
  const [composerMinimized, setComposerMinimized] = useState(false);
  // Two different questions. `sessionsOpen` is the phone's drawer, which starts
  // shut because it covers the conversation; `sidebarHidden` is someone on a
  // desktop asking for the room back, which starts false because the left
  // column is how the workbench is read.
  const [sidebarHidden, setSidebarHidden] = useState(false);
  const pickedMachine = useRef<Target | null>(null);
  const connections = useMemo(() => new MachineConnections({
    targets: async options => {
      if (host.targets) return host.targets(options);
      const found = await host.endpoint();
      if (!found) return [];
      return [{ id:"default", kind:"local", label:found.label, online:true,
        deviceHandle:found.localServerProof?.machineId ?? useWorkbench.getState().client?.identity?.machineId }];
    },
    openTarget: async id => {
      if (host.openTarget && id !== "default") return host.openTarget(id, { remember: false });
      const found = await host.endpoint();
      if (!found) throw new Error("没有可连接的机器。");
      return found;
    },
  }, { connect, rtcEnabled: readRtcEnabled }), [host, connect]);
  const directory = useMemo(() => new MachineSummaryDirectory(connections, {cacheScope:host.cacheScope}), [connections,host]);
  const closeConnections = useRef(new Map<MachineConnections, ReturnType<typeof setTimeout>>());
  useEffect(() => {
    const pending = closeConnections.current;
    const timer = pending.get(connections);
    if (timer) clearTimeout(timer);
    pending.delete(connections);
    return () => { pending.set(connections, setTimeout(() => { directory.close(); connections.close(); pending.delete(connections); }, 0)); };
  }, [connections]);
  useEffect(() => {
    const media = window.matchMedia?.(`(min-width: ${WORKBENCH_SPLIT_WIDTH}px)`);
    // Each open directory source holds one client for its live subscription.
    const update = () => connections.setLimit(media?.matches === false ? 4 : 8);
    update(); media?.addEventListener?.("change", update);
    return () => media?.removeEventListener?.("change", update);
  }, [connections]);
  const [draftSources, setDraftSources] = useState<MachineSummary[]>([]);
  const [draftChooser, setDraftChooser] = useState(false);
  const [pendingProject, setPendingProject] = useState<{ machineId: string; workspaceId?: string | null; addProject?: boolean; newDraft?: boolean; localId?: string } | null>(null);
  const [pendingJumpSession, setPendingJumpSession] = useState<string | null>(null);
  const [pendingJumpFrom,setPendingJumpFrom]=useState<Client|null>(null);
  const pickTarget = useCallback((picked: Target, next: Endpoint) => {
    setPendingJumpSession(null);setPendingJumpFrom(null);
    pickedMachine.current = picked;
    // The local machine goes back to following the shell, which is the only
    // thing that knows where its daemon moved to.
    setTarget(picked.kind === "local" ? null : picked.id);
    // Keeping the object when the address did not move, so that picking the
    // machine you are already on does not tear the connection down and build
    // an identical one.
    setEndpoint((current) =>
      current !== "loading" && current?.url === next.url ? current : next,
    );
  }, []);

  useEffect(() => host.onTargetRequested?.(pickTarget), [host, pickTarget]);
  const workbench = useWorkbench();
  useEffect(() => connections.onInvalidated(machine => {
    const state = useWorkbench.getState();
    const client = state.client;
    const matches = machine.deviceHandle ? machine.deviceHandle === client?.identity?.machineId
      : machine.fingerprint ? machine.fingerprint === client?.identity?.fingerprint
      : machine.id === "default" || machine.id === pickedMachine.current?.id;
    if (!client || !matches) return;
    state.detach(client);
    useWorkbench.setState({ notice: "此机器的访问授权已失效，请重新连接。", connection: "closed" });
  }), [connections]);
  useEffect(() => {
    const client = workbench.client;
    if (!client) return;
    const visibilityChanged = () => {
      const state = useWorkbench.getState();
      if (state.client !== client) return;
      if (document.visibilityState === "hidden" || section !== "sessions" ||
          !state.activeSessionId || state.activeTabId !== `chat:${state.activeSessionId}`) state.pauseSessionBody();
      else state.resumeSessionBody();
    };
    document.addEventListener("visibilitychange", visibilityChanged);
    visibilityChanged();
    return () => document.removeEventListener("visibilitychange", visibilityChanged);
  }, [workbench.client, section, workbench.activeSessionId, workbench.activeTabId, workbench.connection, workbench.sessionsLoaded]);
  // A background initial draft must not pull the user out of Space browsing.
  // Explicit navigation here handles drafts; external session/tool jumps still
  // reveal their destination (for example Preview feedback or a deep link).
  const previousSession = useRef(workbench.activeSessionId);
  const firstSessionSeen = useRef(false);
  const previousDraft = useRef(workbench.draft?.localId);
  useEffect(() => {
    const tab = workbench.tabs.find((item) => item.id === workbench.activeTabId);
    if (workbench.activeSessionId && !firstSessionSeen.current) {
      firstSessionSeen.current = true;
      if (!previousDraft.current && !readWorkbenchLocation()?.sessionId) { previousSession.current = workbench.activeSessionId; return; }
    }
    if ((workbench.activeSessionId && workbench.activeSessionId !== previousSession.current) || (tab && tab.kind !== "chat")) {
      setSection("sessions");
      setSessionsOpen(false);
    }
    previousSession.current = workbench.activeSessionId;
    previousDraft.current = workbench.draft?.localId;
  }, [workbench.activeTabId, workbench.activeSessionId, workbench.draft?.localId]);
  const theme = useTheme((state) => state.resolved);
  const pairing = workbench.hub?.state === "pairing";
  const activeTab = workbench.tabs.find(
    (tab) => tab.id === workbench.activeTabId,
  );
  const session = workbench.sessions.find(
    (item) => item.id === workbench.activeSessionId,
  );
  const interactionController = session ? humanController(session, workbench.sessions) : undefined;
  // `activeTurn` is learned from the live `turnStarted` event and deliberately
  // is not part of a snapshot. The durable session status is: after leaving a
  // chat and coming back while either the built-in agent or a third-party
  // adapter is still working, the snapshot says `running` even though there is
  // no turn id to restore. Using the transient id here used to turn Stop back
  // into Send and made an in-flight turn look lost.
  // Three states, not two. Between pressing send and the daemon reporting a
  // turn there is nothing to interrupt — the agent process may still be
  // starting — so that gap gets its own non-interactive treatment rather than a
  // stop button that cannot work or a send button that only earns a refusal.
  // `activeTurn` is safe to consult here, unlike on its own, because it is only
  // asked about while this client is holding a message: a reconnect into a
  // running session has no pending message and still resolves to `running`.
  const durableInput = !!workbench.client?.identity?.features?.includes("session.input.v1") && !session?.historyOnly;
  const pending = workbench.timeline.pending;
  const phase = resolveComposerPhase({
    pending,
    timelineStatus: workbench.timeline.status,
    activeTurn: workbench.timeline.activeTurn,
    sessionStatus: session?.status,
  });
  // A draft is a conversation with nothing in it yet, so the composer answers to
  // the choices held on the draft until there is a session to hold them.
  const draft = workbench.draft;
  const agentId = session?.agentId ?? draft?.agentId ?? null;
  const currentAgent = workbench.agents.find((agent) => agent.id === agentId);
  const agentPreferences = normalizeAgentPreferences(
    workbench.settings?.agentPreferences,
    workbench.agents,
  );
  const selectedTags = normalizeTags(
    session?.routingTags?.length
      ? session.routingTags
      : draft?.tags?.length
        ? draft.tags
        : agentPreferences.selectedTags ?? ["Flash"],
  );
  const automaticMediaTags = normalizeTags([
    ...(session?.mediaTags ?? []),
    ...mediaTagsForTimeline(workbench.timeline.items),
  ]);
  const importedReadOnly = session?.imported?.continuation === "readOnly";
  const historyOnly = session?.historyOnly === true;
  const sessionReadOnly = importedReadOnly || historyOnly;
  const composing = Boolean(workbench.activeSessionId || draft);
  // An unstarted conversation: no session on the machine, and so nothing a
  // transcript could be drawn from.
  const starting = Boolean(draft && !workbench.activeSessionId);
  const deviceHandle =
    workbench.client?.identity?.machineId ?? readWorkbenchLocation()?.deviceHandle ?? null;
  const hrefLocation = useMemo(() => {
    if (!deviceHandle) return null;
    const current = readWorkbenchLocation();
    return scopedWorkbenchLocation(workbench.addressScope, {
      deviceHandle,
      workspaceId: workbench.draft?.workspaceId ?? workbench.activeWorkspaceId,
      sessionId: workbench.draft ? NEW_SESSION_ID : workbench.activeSessionId,
      preview: workbench.previewFloat?.path ?? null,
      dialog: current?.dialog ?? readWorkbenchDialog(),
      tabs: workbench.tabs
        .map((tab) => encodeTabToken(tab))
        .filter((token): token is string => token !== null),
    });
  }, [
    deviceHandle,
    workbench.addressScope,
    workbench.activeSessionId,
    workbench.activeWorkspaceId,
    workbench.draft,
    workbench.previewFloat?.path,
    workbench.tabs,
  ]);
  useWorkbenchDocumentTitle(
    endpoint !== "loading" && endpoint !== null ? endpoint.label : null,
  );
  useWorkbenchHrefSync(
    host.kind === "browser" &&
      deviceHandle !== null &&
      workbench.connection === "ready",
    hrefLocation,
    true,
  );

  useEffect(() => {
    if (host.kind !== "browser") return;
    const loc = readWorkbenchLocation();
    setLandingIntent(
      loc
        ? {
            workspaceId: loc.workspaceId,
            localDraftId: window.history.state?.genehubPage?.draftLocalId,
            localDraftWorkspaceId: window.history.state?.genehubPage?.workspaceId,
            sessionId: loc.sessionId,
            previewPath: loc.preview,
            tabs: loc.tabs,
          }
        : null,
    );
  }, [host, target, endpoint]);

  useEffect(() => {
    if (host.kind !== "browser") return;
    let routeController: AbortController | null = null;
    const apply = () => {
      routeController?.abort();
      const saved = window.history.state?.genehubPage as { machineId?: string; sessionId?: string; workspaceId?: string } | undefined;
      const loc = readWorkbenchLocation();
      if (!loc) return;
      const state = useWorkbench.getState();
      const desiredDevice = saved?.machineId ?? loc.deviceHandle;
      if (state.client?.identity && !locatorsMatch(state.client.identity.machineId, desiredDevice) && host.targets && host.openTarget) {
        const controller = new AbortController(); routeController = controller;
        void connections.targets().then(async targets => {
          const machine = targets.find(target => locatorsMatch(target.deviceHandle ?? target.id, desiredDevice));
          if (!machine) throw new Error("此地址的机器不在已授权目录中。");
          const lease = await connections.acquire(machine, { signal: controller.signal });
          try {
            if (controller.signal.aborted) return;
            const cached = workbenchForClient(lease.client);
            pickTarget(machine, lease.endpoint);
            const wantedSession = saved?.sessionId ?? loc.sessionId;
            const wantedWorkspace = saved?.workspaceId ?? loc.workspaceId;
            if (wantedSession && wantedSession !== NEW_SESSION_ID) {
              const id = expandLocator(wantedSession, cached?.sessions.map(session => session.id) ?? []) ?? (wantedSession.startsWith("s_") ? wantedSession : null);
              if (id) { setPendingJumpFrom(state.client); setPendingJumpSession(id); }
            } else if (wantedWorkspace) {
              const id = expandLocator(wantedWorkspace, cached?.workspaces.map(workspace => workspace.id) ?? []) ?? (wantedWorkspace.startsWith("w_") ? wantedWorkspace : null);
              if (id) setPendingProject({ machineId: machine.deviceHandle ?? lease.client.identity!.machineId, workspaceId: id });
            }
          } finally { lease.release(); }
        }).catch((error: unknown) => {
          if (!controller.signal.aborted) useWorkbench.setState({ notice: error instanceof Error ? error.message : String(error) });
        });
        return;
      }
      if (saved) return;
      const workspaceId = loc.workspaceId
        ? expandLocator(
            loc.workspaceId,
            state.workspaces.map((workspace) => workspace.id),
          )
        : null;
      const sessionId =
        loc.sessionId === NEW_SESSION_ID
          ? NEW_SESSION_ID
          : loc.sessionId
            ? expandLocator(
                loc.sessionId,
                state.sessions.map((session) => session.id),
              )
            : null;
      if (loc.sessionId === NEW_SESSION_ID) {
        if (workspaceId) state.newSession(workspaceId, null, { addressScope: "workspace" });
        else if (loc.workspaceId) {
          useWorkbench.setState({ notice: "这个地址对不上。" });
        } else {
          const home = state.activeWorkspaceId ?? state.workspaces[0]?.id;
          if (home) state.newSession(home, null, { addressScope: "machine" });
        }
      } else if (loc.sessionId) {
        if (!sessionId) {
          useWorkbench.setState({ notice: "这个会话已经不在了。" });
        } else if (!locatorsMatch(sessionId, state.activeSessionId)) {
          void state.selectSession(sessionId).catch(() => {
            useWorkbench.setState({ notice: "这个会话已经不在了。" });
          });
        }
      } else if (loc.workspaceId && !workspaceId) {
        useWorkbench.setState({ notice: "这个地址对不上。" });
      } else if (workspaceId) {
        state.newSession(workspaceId, null, { addressScope: "workspace" });
      } else {
        const home = state.activeWorkspaceId ?? state.workspaces[0]?.id;
        if (home) state.newSession(home, null, { addressScope: "machine" });
      }
      if (loc.tabs?.length) state.restoreStrip(loc.tabs);
      if (loc.preview) {
        const device = state.client?.identity?.machineId ?? loc.deviceHandle;
        const workspace = workspaceId ?? state.activeWorkspaceId;
        const roots =
          state.workspaces
            .find((entry) => entry.id === workspace)
            ?.folders.map((folder) => folder.rootHandle) ?? [];
        const path = expandPreviewPath(loc.preview, roots) ?? loc.preview;
        if (device && workspace) {
          state.openPreviewFloat({
            deviceHandle: device,
            workspaceHandle: workspace,
            path,
            sessionId: sessionId === NEW_SESSION_ID ? null : sessionId,
          });
        }
      } else if (state.previewFloat) {
        state.closePreviewFloat();
      }
    };
    window.addEventListener("popstate", apply);
    return () => { routeController?.abort(); window.removeEventListener("popstate", apply); };
  }, [host, connections, pickTarget]);

  // The frame the compositor paints while a window is being resized is the
  // shell's, not the page's, so it has to be told which palette is in force —
  // otherwise a dark edge chases the pointer around a light workbench.
  useEffect(() => {
    host.window?.setBackground(theme === "dark");
  }, [host, theme]);

  useEffect(() => {
    setComposerMinimized(false);
  }, [workbench.activeSessionId, starting]);

  // Tabs stay warm while they are open, so the device limit is the memory and
  // connection budget. Keep that budget in one place and react when a window
  // crosses the phone/desktop breakpoint.
  useEffect(() => {
    if (typeof window.matchMedia !== "function") return;
    const media = window.matchMedia(`(min-width: ${WORKBENCH_SPLIT_WIDTH}px)`);
    const syncLimit = () => useWorkbench.getState().setTabLimit(media.matches ? 16 : 6);
    syncLimit();
    media.addEventListener?.("change", syncLimit);
    return () => media.removeEventListener?.("change", syncLimit);
  }, [workbench.client]);

  useEffect(() => {
    if (!pairing) return;
    const timer = setInterval(
      () => void useWorkbench.getState().refreshHub(),
      2000,
    );
    return () => clearInterval(timer);
  }, [pairing]);

  // Redeeming a pairing link happens before anything else and instead of
  // connecting: the invite is one-time, and the credential it returns is what
  // the connection will need a moment later.
  useEffect(() => {
    const invite = host.pendingPairing?.();
    if (!invite) return;
    let cancelled = false;
    void claim(invite.endpoint, invite.code, deviceName())
      .then((machine) => {
        if (cancelled) return;
        host.rememberPairing?.(machine);
        setClaiming("idle");
      })
      .catch((error: unknown) => {
        if (cancelled) return;
        setClaiming({
          error: error instanceof Error ? error.message : String(error),
        });
      });
    return () => {
      cancelled = true;
    };
  }, [host, claim]);

  // Read inside the listener below rather than closed over, because
  // unsubscribing from the shell is not instant — Tauri's `unlisten` arrives a
  // promise later — and an announcement already in flight would otherwise land
  // after the user has moved to another machine.
  const following = useRef(true);
  following.current = target === null;

  useEffect(() => {
    if (claiming !== "idle") return;
    // A restarted daemon comes back on a new port, and following that is only
    // right while we are on the machine it belongs to. Someone working on a
    // remote machine must not be yanked home because the local daemon bounced.
    if (target !== null) return;
    const look = () =>
      void host.endpoint().then((found) => {
        if (following.current) setEndpoint(found);
      });
    look();
    return host.onEndpointChange?.(look);
  }, [host, claiming, target]);

  useEffect(
    () =>
      host.onPairRequested?.(() => useWorkbench.getState().openTab("settings")),
    [host],
  );

  useEffect(
    () =>
      host.onClaimRequested?.(() => {
        // Minted first, shown second: the tray asks for this when someone has
        // lost their way in, and landing on settings with nothing new on it
        // would look like the menu item did nothing. A machine that was never
        // connected to a Hub has no identity to hand out, and saying that is the
        // difference between a menu item that failed and one that is broken.
        void useWorkbench
          .getState()
          .claimLink()
          .catch((error: unknown) =>
            useWorkbench.setState({
              notice: error instanceof Error ? error.message : String(error),
            }),
          );
        useWorkbench.getState().openTab("settings");
      }),
    [host],
  );

  useEffect(
    () =>
      host.onUpdateRequested?.(() => {
        // Asked first and shown second, for the same reason as the claim link
        // above: arriving on settings with nothing happening reads as a menu item
        // that did nothing. Every outcome, including 已是最新, lands in the
        // version section.
        void useWorkbench.getState().checkUpdates();
        useWorkbench.getState().openTab("settings");
      }),
    [host],
  );

  useEffect(() => {
    if (claiming !== "idle") return;
    if (endpoint === "loading" || endpoint === null) return;
    let cancelled = false;
    let lease: MachineLease | undefined;
    const machine = pickedMachine.current ?? { id: target ?? "default", label: endpoint.label,
      deviceHandle: endpoint.localServerProof?.machineId, fingerprint: endpoint.fingerprint,
      kind: target === null && host.kind === "desktop" ? "local" as const : "remote" as const };
    void connections.acquire(machine, { endpoint, foreground: true, redial: async () =>
      target !== null && host.openTarget ? dialOf(await host.openTarget(target, { remember: false }))
        : dialOf((await host.endpoint()) ?? endpoint),
    }).then(async opened => {
      if (cancelled) { opened.release(); return; }
      lease = opened;
      await useWorkbench.getState().attach(opened.client);
    }).catch((error: unknown) => {
      if (!cancelled) useWorkbench.setState({ connection: "closed", notice: error instanceof Error ? error.message : String(error) });
    });
    return () => {
      cancelled = true;
      if (lease) useWorkbench.getState().detach(lease.client);
      lease?.release();
    };
  }, [endpoint, connections, host, target, claiming]);

  useEffect(() => {
    if (
      !pendingJumpSession ||
      (pendingJumpFrom !== null && workbench.client === pendingJumpFrom) ||
      workbench.connection !== "ready"
    ) return;
    // The full session ID is already known. selectSession reads its metadata
    // and body directly; unrelated directory hydration must not block it.
    const sessionId = pendingJumpSession;
    setPendingJumpSession(null);
    setPendingJumpFrom(null);
    // The dial/hydration crossed event turns. Record the root navigation now,
    // with the destination's session, rather than an earlier source snapshot.
    rootNextPage();
    const selecting = useWorkbench.getState().selectSession(sessionId);
    setSection("sessions"); setSessionsOpen(false);
    void selecting.catch((error: unknown) => {
      useWorkbench.setState({
        notice: error instanceof Error ? error.message : String(error),
      });
    });
  }, [pendingJumpSession, pendingJumpFrom, workbench.client, workbench.connection, workbench.sessions, workbench.sessionsLoaded]);

  useEffect(() => {
    if (!pendingProject || workbench.client?.identity?.machineId !== pendingProject.machineId ||
        (!pendingProject.addProject && !workbench.sessionsLoaded)) return;
    const intent = pendingProject;
    setPendingProject(null);
    rootNextPage();
    if (intent.addProject) expertCreator.current?.open();
    else if (intent.newDraft || intent.workspaceId) useWorkbench.getState().newSession(intent.workspaceId ?? null, null, { addressScope: intent.newDraft ? "machine" : "workspace", localId:intent.localId });
    setSection("spaces"); setSessionsOpen(false);
  }, [pendingProject, workbench.client, workbench.sessionsLoaded]);

  const sourceMachineId = workbench.client?.identity?.machineId ?? "current";
  const sourceMachine = useMemo<ForkMachineOption>(
    () => ({
      id: sourceMachineId,
      routeId: target ?? sourceMachineId,
      label:
        endpoint !== "loading" && endpoint !== null ? endpoint.label : "当前机器",
      kind: target === null && host.kind === "desktop" ? "local" : "remote",
      online: workbench.connection === "ready",
    }),
    [endpoint, host.kind, sourceMachineId, target, workbench.connection],
  );
  const machineBroker = useMemo<MachineBroker | undefined>(() => {
    if (!host.targets || !host.openTarget) return undefined;
    const onMachine = <T,>(machine: ForkMachineOption, exchange: (client: Client) => Promise<T>): Promise<T> =>
      connections.use({ id: machine.routeId, deviceHandle: machine.id === "current" ? undefined : machine.id,
        label: machine.label, kind: machine.kind }, exchange);
    return {
      sourceMachine,
      async listMachines() {
        const listed = await connections.targets();
        const machines = listed.map((machine): ForkMachineOption => ({
          id: machine.deviceHandle ?? machine.id,
          routeId: machine.id,
          label: machine.label,
          kind: machine.kind,
          ...(machine.online === undefined ? {} : { online: machine.online }),
        }));
        const current = machines.find((machine) => machine.id === sourceMachine.id);
        if (current) {
          current.label = sourceMachine.label;
          current.online = true;
        } else {
          machines.unshift(sourceMachine);
        }
        return machines;
      },
      async loadCatalog(machine) {
        if (machine.id === sourceMachine.id) {
          const state = useWorkbench.getState();
          return {
            agents: state.agents,
            workspaces: state.workspaces,
            agentPreferences: state.settings?.agentPreferences,
          };
        }
        return onMachine(machine, async (client) => {
          const [agents, workspaces, settings] = await Promise.all([
            client.call({ type: "agent.list" }),
            client.call({ type: "workspace.list" }),
            client.call({ type: "settings.get" }),
          ]);
          if (
            agents?.type !== "agents" ||
            workspaces?.type !== "workspaces" ||
            settings?.type !== "settings"
          ) {
            throw new Error("目标机器没有返回标签配置、执行引擎和项目列表。");
          }
          return {
            agents: agents.data,
            workspaces: workspaces.data,
            agentPreferences: settings.data.agentPreferences,
          };
        });
      },
      async loadSessions(machine) {
        if (machine.id === sourceMachine.id) return useWorkbench.getState().sessions;
        return onMachine(machine, client => readRecentSessions(client));
      },
      async deliverForward(machine, target, capsule) {
        return onMachine(machine, async (client) => {
          let sessionId: string;
          if (target.kind === "session") {
            sessionId = target.sessionId;
          } else {
            const created = await client.call({
              type: "session.create",
              payload: {
                workspaceId: target.workspaceId,
                agentId: target.target.agentId,
                modelId: target.target.modelId ?? null,
                ...(target.target.effortId ? { effortId: target.target.effortId } : {}),
                modeId: target.target.modeId ?? null,
                runtimeValues: target.target.runtimeValues,
                title: null,
                cwd: null,
              },
            });
            if (created?.type !== "session") {
              throw new Error("目标机器没有创建会话。");
            }
            sessionId = created.data.id;
          }
          await client.call({
            type: "session.send",
            payload: {
              sessionId,
              text: capsule,
              attachments: [],
              artifactPreviewBaseUrl: null,
              continuesRound: null,
            },
          });
          return { sessionId };
        });
      },
      async createFork(machine, transfer, target) {
        const created = await onMachine(machine, (client) =>
          client.call({
            type: "session.forkImport",
            payload: { transfer, target },
          }),
        );
        if (created?.type !== "session") {
          throw new Error("目标机器没有创建 Fork 会话。");
        }
        return created.data;
      },
      jumpTo(machine, sessionId) {
        // The one navigation cross-machine flows still perform — deliberately
        // chosen from the completion banner, never a side effect of confirming.
        void connections.acquire({ id: machine.routeId, deviceHandle: machine.id, label: machine.label, kind: machine.kind }).then(lease => {
          const previous = useWorkbench.getState().client;
          pickTarget({ id: machine.routeId, deviceHandle: machine.id, label: machine.label, kind: machine.kind, online: true }, lease.endpoint);
          setPendingJumpFrom(previous?.identity?.machineId === machine.id ? null : previous);
          setPendingJumpSession(sessionId);
          lease.release();
        }).catch((error: unknown) => useWorkbench.setState({ notice: error instanceof Error ? error.message : String(error) }));
      },
    };
  }, [connections, host.openTarget, host.targets, pickTarget, sourceMachine]);


  const forkController = useMemo<ForkController | undefined>(() => {
    if (!machineBroker) return undefined;
    const broker = machineBroker;
    return {
      sourceMachine: broker.sourceMachine,
      listMachines: () => broker.listMachines(),
      loadCatalog: (machine) => broker.loadCatalog(machine),
      async fork(turnId, selection) {
        const state = useWorkbench.getState();
        const source = state.sessions.find((entry) => entry.id === state.activeSessionId);
        if (!source || !state.client) return false;
        if (selection.machine.id === broker.sourceMachine.id) {
          return state.forkSession(turnId, selection.target ?? undefined);
        }

        const exported = await state.client.call({
          type: "session.forkExport",
          payload: { sessionId: source.id, turnId },
        });
        if (exported?.type !== "forkTransfer") {
          throw new Error("源机器没有返回可迁移的 Fork 历史。");
        }
        if (!selection.target) throw new Error("跨机器 Fork 需要明确的 Agent 与模型");
        const created = await broker.createFork(selection.machine, exported.data, selection.target);
        // Stay where the user is. Being yanked onto another machine the moment
        // a Fork lands is what made cross-machine Fork feel broken; the jump
        // is offered on the completion banner, not forced.
        useWorkbench.getState().setCompletionNotice({
          text: `已在「${selection.machine.label}」创建 Fork 会话`,
          actionLabel: "前往查看",
          onAction: () => broker.jumpTo(selection.machine, created.id),
        });
        return true;
      },
    };
  }, [machineBroker]);

  const forwardController = useMemo<ForwardController | undefined>(() => {
    if (!machineBroker) return undefined;
    const broker = machineBroker;
    return {
      sourceMachine: broker.sourceMachine,
      listMachines: () => broker.listMachines(),
      loadCatalog: (machine) => broker.loadCatalog(machine),
      loadSessions: (machine) => broker.loadSessions(machine),
      deliver: (machine, target, capsule) => broker.deliverForward(machine, target, capsule),
      jumpTo: (machine, sessionId) => broker.jumpTo(machine, sessionId),
    };
  }, [machineBroker]);

  if (claiming === "working") return <Splash>正在和这台机器配对…</Splash>;
  if (claiming !== "idle") {
    return (
      <Splash>
        <p>配对没有完成。</p>
        <p className="text-muted">{claiming.error}</p>
        <p className="text-xs text-faint">
          配对链接只能用一次，请在那台机器上重新生成一个。
        </p>
      </Splash>
    );
  }
  if (endpoint === "loading") return <Splash>正在查找这台机器…</Splash>;
  if (!endpoint) {
    if (welcome) return <>{welcome()}</>;
    // Inside the desktop app there is nothing for the user to choose: this
    // machine is the machine, and its absence means the daemon did not start.
    // Telling someone to "点桌面端「连接」" while they are looking at the
    // desktop app is how a broken install reads as a missing step.
    if (host.kind === "desktop") return <DaemonTrouble host={host} />;
    return (
      <Splash>
        <p>没有可连接的机器。</p>
        <p className="text-muted">
          在桌面端点「连接」，或者从「我的机器」页面打开工作台。
        </p>
      </Splash>
    );
  }

  const showChat = !activeTab || activeTab.kind === "chat";
  const kind = activeTab?.kind ?? "chat";
  const workspace =
    workbench.workspaces.find((entry) => entry.id === workbench.activeWorkspaceId) ??
    workbench.workspaces[0];
  const entryWorkspace = session
    ? workbench.workspaces.find((entry) => entry.id === session.workspaceId) ?? workspace
    : workspace;
  const hasEntryStrip = Boolean(
    entryWorkspace?.previewEntries?.length && entryWorkspace.folders[0] && workbench.client,
  );

  const openOverview = (id: string, surface = "sessions", localId?: string) => {
    setDraftChooser(false);
    const state = useWorkbench.getState();
    const machine = state.client?.identity?.machineId ?? "";
    const existing = draftIdentities(machine).find(d => d.workspaceId === id && hasLocalDraftContent(`${machine}:${d.localId}`));
    const draftId = localId ?? (state.draft?.workspaceId === id ? state.draft.localId : existing?.localId);
    if (state.draft?.workspaceId !== id || state.activeSessionId || state.tabs.find(tab => tab.id === state.activeTabId)?.kind !== "chat" || (localId && localId !== state.draft?.localId)) state.newSession(id, null, { localId: draftId, addressScope: "workspace" });
    setSessionsOpen(false); setSection("spaces"); setOverviewSurface(surface, true);
  };
  const beginDraft = (machine?: Target, workspaceId?: string, keepDraft = false) => {
    const before = useWorkbench.getState();
    const oldId = keepDraft ? before.draft?.localId : undefined;
    const localId = oldId ?? crypto.randomUUID();
    const carry = oldId ? readLocalDraft(`${before.client?.identity?.machineId}:${oldId}`) : undefined;
    setDraftChooser(true); setOverviewSurface("sessions");
    if (!machine || machine.deviceHandle === useWorkbench.getState().client?.identity?.machineId) {
      workbench.newSession(workspaceId ?? null, null, {localId}); rootNextPage(); setSessionsOpen(false); setSection("spaces"); return;
    }
    void connections.acquire(machine).then(lease => {
      const destination = machine.deviceHandle ?? lease.client.identity!.machineId;
      if (carry) {
        const portable = carry.attachments.filter(a => Boolean(a.dataBase64)).map(a => ({...a,path:undefined}));
        const missing = carry.attachments.length - portable.length;
        saveLocalDraft(`${destination}:${localId}`, {...carry, attachments:portable, missingAttachments:carry.missingAttachments+missing,
          ...(missing ? {recoveryNotice:"原设备附件保留在原草稿，请在此设备重新添加。"} : {})});
      }
      pickTarget(machine, lease.endpoint);
      setPendingProject({ machineId: destination, workspaceId: workspaceId ?? null, newDraft: true, localId });
      lease.release();
    }).catch((error: unknown) => useWorkbench.setState({ notice: error instanceof Error ? error.message : String(error) }));
  };
  return (
    <MachineConnectionsContext.Provider value={connections}><AgentDetailsEnvironment.Provider value={{ host, endpoint, onCreateExpert: () => expertCreator.current?.open(), onOverview: (id, surface, child) => { if (sessionsOpen && section === "spaces") rootNextPage(); else if (useWorkbench.getState().draft && !useWorkbench.getState().activeSessionId && !child) replaceNextPage(); openOverview(id, surface); }, workspaceTools: (id) => <div className="mt-3 flex flex-wrap gap-2">{extraTabs.filter(tab => !tab.scope || tab.scope === "workspace").map(tab => <button type="button" key={tab.id} className="min-h-11 rounded-lg border border-line px-3 text-sm" onClick={() => { useWorkbench.setState({activeWorkspaceId: id}); workbench.openTab(`extra:${tab.id}`, tab.label); }}>{tab.label}</button>)}</div> }}>
    <div className="genehub-ui flex h-full min-h-0 max-w-full flex-col overflow-hidden bg-bg">
      <OpenProject ref={expertCreator} host={host} endpoint={endpoint} variant="none" driveUrl onOpened={() => { const id = useWorkbench.getState().draft?.workspaceId; if (id) openOverview(id); }} />
      <TitleBar
        host={host}
        endpoint={endpoint}
        sidebarHidden={sidebarHidden}
        onToggleSidebar={() => setSidebarHidden((hidden) => !hidden)}
      />

      <div className="flex min-h-0 min-w-0 flex-1 flex-col md:flex-row">
        <WorkbenchNavigation detail={(section === "sessions" && !sessionsOpen) || (section === "spaces" && !sessionsOpen)} section={section === "sessions" && !showChat ? "tools" : section} onChange={(next) => {
          rootNextPage();
          setSessionsOpen(next === "sessions" || next === "spaces");
          if (next === "sessions" && !showChat) {
            const chat = [...workbench.tabs].reverse().find((tab) => tab.kind === "chat");
            if (chat) workbench.activateTab(chat.id);
            else workbench.newSession(null, null);
          }
          setSection(next);
        }} />
        <MachineDirectoryLists connections={connections} directory={directory}
          endpoint={endpoint} section={section === "spaces" ? "projects" : "sessions"}
          open={sessionsOpen} hidden={sidebarHidden || !["sessions", "spaces"].includes(section) || section === "sessions" && !showChat}
          onOpen={async (machine, sessionId, workspaceId, signal) => {
            signal?.throwIfAborted();
            const lease = await connections.acquire(machine, {signal, foreground: true});
            try {
              signal?.throwIfAborted();
              if (workspaceId) setDraftChooser(false);
              const previous = useWorkbench.getState().client;
              // Align even a cached source with the latest intent: an older
              // remote attachment may still be pending when the user returns.
              pickTarget(machine, lease.endpoint);
              if (previous === lease.client) {
                if (sessionId) {
                  rootNextPage();
                  const selecting = useWorkbench.getState().selectSession(sessionId);
                  setSection("sessions"); setSessionsOpen(false);
                  await selecting;
                  return; // A late body reply cannot replace a newly opened page.
                } else if (workspaceId) openOverview(workspaceId);
              } else if (sessionId) { setPendingJumpFrom(previous); setPendingJumpSession(sessionId); }
              else if (workspaceId) setPendingProject({ machineId: lease.client.identity!.machineId, workspaceId });
              if (!signal?.aborted) { rootNextPage(); setSessionsOpen(false); setSection(sessionId ? "sessions" : "spaces"); }
            } finally { lease.release(); }
          }} onNewSession={beginDraft} onSources={setDraftSources}
          onAddProject={machine => {
            if (!machine || machine.deviceHandle === useWorkbench.getState().client?.identity?.machineId) { expertCreator.current?.open(); return; }
            void connections.acquire(machine).then(lease => {
              pickTarget(machine, lease.endpoint);
              setPendingProject({ machineId: machine.deviceHandle ?? lease.client.identity!.machineId, addProject: true });
              lease.release();
            }).catch((error: unknown) => useWorkbench.setState({ notice: error instanceof Error ? error.message : String(error) }));
          }} />
        {section === "discover" ? <section style={{ paddingTop: "calc(1.5rem + var(--safe-area-top))" }} className="min-h-0 min-w-0 flex-1 overflow-y-auto p-6" aria-label="发现"><div className="mx-auto max-w-2xl py-8"><p className="text-xs text-muted">{endpoint.label}</p><h1 className="mt-3 text-2xl font-medium">发现</h1><p className="mt-6 text-base leading-relaxed text-muted">来自各个项目的新想法，将在这里与你见面。</p><p className="mt-3 text-sm leading-relaxed text-faint">自动发现尚未启用。你现在可以进入任一项目，让它基于已有内容提出建议。</p><button type="button" className="mt-6 min-h-11 rounded-xl bg-accent px-4 text-sm text-white" onClick={() => { setSessionsOpen(true); setSection("spaces"); }}>浏览项目</button></div></section> : null}
        {section === "tools" ? <section className="flex min-h-0 min-w-0 flex-1 flex-col" aria-label="全局设置"><header style={{ paddingTop: "calc(1rem + var(--safe-area-top))" }} className="border-b border-line px-6 py-4"><p className="text-xs text-muted">{endpoint.label}</p><h1 className="mt-1 text-xl font-medium">设置</h1><p className="mt-2 text-xs text-muted">文件、变更和终端位于所属项目。</p></header><ToolsMenu scope="global" density="phone" extraTabs={extraTabs} onNavigate={() => setSection("sessions")}><div>{sidebarMenu}</div><div className="md:hidden">{mobileTools}</div><div className="hidden md:block">{desktopTools}</div></ToolsMenu></section> : null}

        {((section === "spaces" && (!starting || !showChat)) || (section === "sessions" && starting && showChat)) && <section aria-label="未选择内容" className="hidden min-w-0 flex-1 items-center justify-center bg-bg p-6 text-sm text-muted md:flex">{section === "spaces" ? "选择一个项目，查看会话与配置" : "选择会话，继续话题"}</section>}
        <main className={(section === "sessions" && (!starting || !showChat)) || (section === "spaces" && starting && showChat) ? `${sessionsOpen ? "hidden md:flex" : "flex"} min-h-0 min-w-0 flex-1 flex-col` : "hidden"}>
          {/* The phone's only permanent chrome. The edges are still the
              two 44px targets — the session list and the tools drawer.
              The title in the middle is where the open tabs live: one
              line while closed, a list when there is a choice to make. */}
          {!(showChat && starting) && <header
            className="relative flex shrink-0 items-center gap-1 border-b border-line bg-surface px-2"
            style={{ paddingTop: "env(safe-area-inset-top)" }}
          >
            <DetailBackButton label={nested ? "返回" : showChat ? "会话列表" : "返回"} listVisible={!nested && showChat && !sidebarHidden} onClick={backPage}/>
            {showChat && session ? <SessionHeading key={`${sourceMachineId}:${session.id}`} session={session} workspace={workbench.workspaces.find(entry => entry.id === session.workspaceId)} onOpenExpert={openOverview} onReportSession={onReportSession} machineName={endpoint.label} /> : <div className="min-w-0 flex-1 px-2 py-2"><h1 className="truncate text-lg font-semibold">{activeTab?.title}</h1><p className="truncate text-xs text-muted">{endpoint.label}</p></div>}
            {/* Only when it is not what it should be. A green tick on every
                screen is one more thing to read past, and this bar has room
                for exactly three things — but a phone that has quietly lost
                the machine must say so, because nothing else here would. */}
            {workbench.connection === "ready" ? null : (
              <span
                role="status"
                className={`shrink-0 text-[11px] ${
                  workbench.connection === "closed" ? "text-danger" : "text-accent-bright"
                }`}
                title={endpoint.label}
              >
                {workbench.connection === "closed" ? "已断开" : "连接中…"}
              </span>
            )}
            <BackgroundBadge />
          </header>}
          {!(showChat && starting) && <PreviewEntryStrip workspace={entryWorkspace} session={showChat && !starting ? session : undefined} />}
          {!hasEntryStrip && showChat && !starting && session && <SessionCoordination key={`${sourceMachineId}:${session.id}`} session={session} />}

          {workbench.completionNotice ? (
            <p
              role="status"
              className="flex shrink-0 items-center gap-2 border-b border-line bg-raised px-3 py-1.5 text-xs text-fg"
            >
              <span className="min-w-0 flex-1">{workbench.completionNotice.text}</span>
              {workbench.completionNotice.actionLabel &&
              workbench.completionNotice.onAction ? (
                <button
                  type="button"
                  className="shrink-0 text-accent underline decoration-dotted hover:text-fg"
                  onClick={() => {
                    const notice = workbench.completionNotice;
                    useWorkbench.setState({ completionNotice: null });
                    notice?.onAction?.();
                  }}
                >
                  {workbench.completionNotice.actionLabel}
                </button>
              ) : null}
              <button
                type="button"
                aria-label="关闭提示"
                className="shrink-0 text-faint hover:text-fg"
                onClick={() => useWorkbench.setState({ completionNotice: null })}
              >
                ×
              </button>
            </p>
          ) : null}
          {session?.imported ? (
            <div className="shrink-0 border-b border-line bg-raised px-3 py-1.5 text-xs text-muted">
              <span>
                已从 {session.imported.agentId} 导入 · {session.imported.continuation === "native" ? "可继续对话" : "只读历史"}
              </span>
              {session.imported.warnings.map((warning) => (
                <span key={warning} className="ml-2 text-faint">
                  {warning}
                </span>
              ))}
              {session.imported.coverage ? (
                <span className="ml-2 text-faint">
                  {importCoverageLabel(session.imported.coverage)}
                </span>
              ) : null}
            </div>
          ) : null}
          {session?.historyOnly ? (
            <div className="shrink-0 border-b border-line bg-raised px-3 py-1.5 text-xs text-muted">
              历史会话 · 原执行机制已退役，可 fork 后继续
            </div>
          ) : null}

          <div className="flex min-h-0 flex-1">
            <section className="relative flex min-w-0 flex-1 flex-col">
              {showChat ? (
                composing ? (
                  <>
                    <div className="min-h-0 flex-1 overflow-hidden">
                      {/* A draft has no transcript to show, and the room it
                          leaves is where the two decisions a new conversation
                          still needs — which workspace, which Agent — are least
                          hidden. */}
                      {starting ? (
                        <NewSessionPanel onOpenProject={(machine,id) => {
                          void connections.acquire(machine,{foreground:true}).then(lease => {
                            try { setDraftChooser(false); pickTarget(machine,lease.endpoint); setPendingProject({machineId:lease.client.identity!.machineId,workspaceId:id}); rootNextPage(); setSection("spaces"); setSessionsOpen(false); }
                            finally { lease.release(); }
                          }).catch(error => useWorkbench.setState({notice:error instanceof Error ? error.message : String(error)}));
                        }} draftPicker={draftChooser} sources={draftSources} onPickDraftProject={(machine,id) => beginDraft(machine,id,true)} host={host} endpoint={endpoint} surface={overviewSurface} onSurface={setOverviewSurface} onBack={backPage} nested={nested} />
                      ) : (
                        // Anchors the transcript's own furniture — the fade at
                        // its cut edge, the way back to the newest message — to
                        // the gap above the composer rather than to the window.
                        <div className="relative h-full">
                          <TimelineView
                            key={`${deviceHandle ?? endpoint.label}:${session?.id ?? "empty"}`}
                            readingKey={`${deviceHandle ?? endpoint.label}:${session?.id ?? "empty"}`}
                            visible={section === "sessions" && (!sessionsOpen || window.innerWidth >= WORKBENCH_SPLIT_WIDTH)}
                            state={workbench.timeline}
                            {...(forkController ? { forkController } : {})}
                            {...(forwardController ? { forwardController } : {})}
                            onForwardToNewSession={() => {
                              const workspaceId = useWorkbench.getState().draft?.workspaceId;
                              if (!workspaceId) return;
                              rootNextPage();
                              openOverview(workspaceId);
                            }}
                            bottomInset={
                              workbench.timeline.pendingPermission || workbench.timeline.permissionProgress ? 0 : composerHeight
                            }
                            onScrollBack={() => setComposerMinimized(true)}
                            onReturnToBottom={() => setComposerMinimized(false)}
                          />
                        </div>
                      )}
                    </div>
                    {workbench.timeline.pendingPermission && historyOnly ? (
                      <div className="z-20 shrink-0 px-4 pb-4 pt-2">
                        <div
                          role="status"
                          className="mx-auto max-w-chat rounded-xl border border-line bg-raised px-3 py-2 text-xs text-muted"
                        >
                          工作节点有待处理问题，由上级 Agent 跟进；此会话只读。
                          {interactionController && interactionController.id !== session?.id && <button type="button"
                            className="ml-2 min-h-9 text-accent" onClick={() => void workbench.selectSession(interactionController.id)}>前往可交互会话</button>}
                        </div>
                      </div>
                    ) : workbench.timeline.pendingPermission ? (
                      <div className="z-20 min-h-0 shrink overflow-y-auto px-4 pb-4 pt-2">
                        <div className="mx-auto max-w-chat">
                          {workbench.timeline.pendingPermission.kind === "providerConfiguration" && session ? (
                            <ProviderConfigurationCard key={`${session.id}:${workbench.timeline.pendingPermission.id}`}
                              request={workbench.timeline.pendingPermission} sessionId={session.id} />
                          ) : <PermissionCard
                            request={workbench.timeline.pendingPermission}
                            submitting={
                              workbench.timeline.permissionProgress?.requestId ===
                                workbench.timeline.pendingPermission.id &&
                              workbench.timeline.permissionProgress.stage === "submitting"
                            }
                            onAnswer={(outcome) =>
                              void workbench.answerPermission(outcome)
                            }
                          />}
                        </div>
                      </div>
                    ) : null}
                    {!workbench.timeline.pendingPermission &&
                    workbench.timeline.permissionProgress ? (
                      <div className="z-20 shrink-0 px-4 pb-2 pt-2">
                        <div
                          role="status"
                          className="mx-auto max-w-chat rounded-xl border border-accent/40 bg-raised px-3 py-2 text-sm text-fg"
                        >
                          {workbench.timeline.permissionProgress.message}
                        </div>
                      </div>
                    ) : null}
                    {session && durableInput ? <InputDelivery session={session} /> : null}
                    {session && durableInput && workbench.timeline.pendingPermission ? (
                      <p className="shrink-0 px-4 pb-1 text-xs leading-5 text-muted" role="status">
                        输入框里发出去的是追问，不算回答；要回答请用上面的卡片。
                      </p>
                    ) : null}
                    {(!workbench.timeline.pendingPermission || durableInput) && (!starting || overviewSurface === "sessions") ? (
                      <Composer
                        layout={starting || workbench.timeline.pendingPermission || workbench.timeline.permissionProgress ? "inline" : "overlay"}
                        key={`${workbench.client?.identity?.machineId ?? endpoint.label}:${session?.id ?? draft?.localId ?? "empty"}`}
                        persistenceKey={`${workbench.client?.identity?.machineId ?? endpoint.label}:${session?.id ?? draft?.localId ?? "empty"}`}
                        phase={phase}
                        durableInput={durableInput}
                        fileUploadAllowed={Boolean(workbench.client?.identity?.features?.includes("session.file-upload.v1"))}
                        lastActivityAtMs={session?.lastActivityAtMs ?? null}
                        disabled={sessionReadOnly}
                        disabledReason={
                          historyOnly
                            ? "原执行机制已退役；请 fork 为普通会话后继续。"
                            : importedReadOnly
                            ? "这是只读导入历史：原项目没有提供可恢复会话。"
                            : undefined
                        }
                        agents={workbench.agents}
                        preferences={agentPreferences}
                        tags={selectedTags}
                        mediaTags={automaticMediaTags}
                        agentId={agentId}
                        modelId={workbench.timeline.modelId ?? session?.modelId ?? draft?.modelId ?? null}
                        modeId={workbench.timeline.modeId ?? draft?.modeId ?? null}
                        effortId={
                          workbench.timeline.effortId ?? session?.effortId ?? draft?.effortId ?? null
                        }
                        fast={
                          workbench.timeline.fast ?? draft?.fast ?? false
                        }
                        runtimeValues={
                          workbench.activeSessionId
                            ? workbench.timeline.runtimeValues
                            : (draft?.runtimeValues ?? {})
                        }
                        canScheduleAgentTarget={workbench.client?.identity?.features?.includes("session.next-agent-target.v1")}
                        pendingAgentTarget={session?.pendingAgentTarget}
                        commands={currentAgent?.catalog.commands}
                        restoreDraft={workbench.restoreDraft}
                        insertDraft={
                          workbench.composerDraftInserts.find(
                            (insert) => insert.sessionId === workbench.activeSessionId,
                          ) ?? null
                        }
                        forwardDraft={
                          workbench.forwardDraft?.sessionId === workbench.activeSessionId
                            ? workbench.forwardDraft
                            : null
                        }
                        drafts={workbench.sessionDrafts}
                        previewReview={workbench.previewReview}
                        onClearForwardDraft={() => void workbench.setForwardDraft(null)}
                        onSaveDraft={workbench.saveComposerDraft}
                        onReplaceDrafts={workbench.replaceSessionDrafts}
                        onConsumePreviewReview={workbench.consumePreviewAnnotations}
                        onUpdateDraft={workbench.updateSessionDraft}
                        speech={
                          workbench.client &&
                          workbench.activeWorkspaceId &&
                          workbench.client.identity?.features?.includes("speech.transcribe.v2")
                            ? {
                                client: workbench.client,
                                workspaceId: workbench.activeWorkspaceId,
                                ...(workbench.activeSessionId
                                  ? { sessionId: workbench.activeSessionId }
                                  : {}),
                                onOpenSettings: () => workbench.openTab("settings"),
                                onOpenLogs: () => workbench.openTab("logs"),
                                ...(onReportSpeechProblem
                                  ? { onReportProblem: onReportSpeechProblem }
                                  : {}),
                              }
                            : undefined
                        }
                        onRestoreDraft={workbench.restoredDraft}
                        onInsertDraft={workbench.consumedComposerDraftInsert}
                        onHeightChange={setComposerHeight}
                        minimized={composerMinimized}
                        onExpand={() => setComposerMinimized(false)}
                        onSend={async (text, attachments, videoFiles, files) => {
                          if (!await workbench.send(text, attachments, videoFiles, files)) throw new Error("消息尚未发送");
                        }}
                        onInterrupt={() => void workbench.interrupt()}
                        onPickTarget={(target, tags) =>
                          workbench.setAgentTarget(target, tags)
                        }
                      />
                    ) : null}
                  </>
                ) : (
                  <FirstRun
                    host={host}
                    endpoint={endpoint}
                    onOpenAgentConfig={() => workbench.openAgentConfig()}
                  />
                )
              ) : null}

              {kind === "files" ? (
                <div className="min-h-0 flex-1">
                  <FilesPanel />
                </div>
              ) : null}
              {kind === "terminal" ? (
                <div className="min-h-0 flex-1">
                  <TerminalPanel />
                </div>
              ) : null}
              {kind === "settings" ? (
                <div className="min-h-0 flex-1 overflow-y-auto">
                  <SettingsPanel host={host} endpoint={endpoint} />
                </div>
              ) : null}
              {kind === "logs" ? (
                <div className="flex min-h-0 flex-1 flex-col">
                  <LogsPanel onOpenDirectory={host.openLogs} />
                </div>
              ) : null}
              {kind === "devices" ? (
                <div className="min-h-0 flex-1 overflow-y-auto">
                  <DevicesPanel host={host} />
                </div>
              ) : null}
              {kind === "processes" ? (
                <div className="min-h-0 flex-1">
                  <ProcessesPanel />
                </div>
              ) : null}
              {extraTabs.map((tab) =>
                kind === `extra:${tab.id}` ? (
                  <div key={tab.id} className="min-h-0 flex-1 overflow-y-auto">
                    {tab.render()}
                  </div>
                ) : null,
              )}
            </section>

            {workbench.rightPanel ? (
              <aside className="hidden w-[22rem] shrink-0 flex-col border-l border-line bg-surface md:flex lg:w-[26rem]">
                <div className="flex h-9 items-center justify-between gap-2 border-b border-line px-3">
                  <span className="min-w-0 truncate text-xs text-muted">
                    {workbench.rightPanel === "changes" ? "变更" : "文件"}
                  </span>
                  {workspace ? <WorkspaceAffordance workspace={workspace} /> : null}
                  <button
                    type="button"
                    aria-label="关闭侧栏"
                    className="rounded px-1.5 text-faint hover:bg-raised hover:text-fg"
                    onClick={() => workbench.setRightPanel(null)}
                  >
                    ×
                  </button>
                </div>
                <div className="min-h-0 flex-1">
                  {workbench.rightPanel === "changes" ? (
                    <ChangesPanel />
                  ) : (
                    <FilesPanel />
                  )}
                </div>
              </aside>
            ) : null}
          </div>
        </main>
      </div>

      {/* Outside every tab, because a finished download is not about whichever
          panel happens to be open. */}
      <UpdateToast host={host} />
      {/* An Agent-level request is for whoever is at this window, whatever tab. */}
      <AgentConfigDialog />
      <AgentRequestDialog />
      {workbench.previewFloat ? (
        <PreviewFloat
          source={workbench.previewFloat}
          host={host}
          onClose={workbench.closePreviewFloat}
        />
      ) : null}
    </div>
    </AgentDetailsEnvironment.Provider></MachineConnectionsContext.Provider>
  );
}

function importCoverageLabel(coverage: HistoryCoverage): string {
  if (coverage.omittedItemCount === 0) {
    return `历史完整（${coverage.retainedItemCount} 条）`;
  }
  const source = coverage.sourceItemCount ?? coverage.retainedItemCount + coverage.omittedItemCount;
  const recovery = {
    genehub: "可在 GeneHub 继续检索",
    external: "需从原项目继续检索",
    nativeOnly: "仅原项目原生会话可找回",
    unavailable: "省略部分不可找回",
  }[coverage.retrieval];
  return `保留 ${coverage.retainedItemCount}/${source} 条，省略 ${coverage.omittedItemCount} 条 · ${recovery}`;
}

/**
 * What a new install shows instead of a workbench with everything greyed out.
 */
function FirstRun({
  host,
  endpoint,
  onOpenAgentConfig,
}: {
  host: Host;
  endpoint: Endpoint;
  onOpenAgentConfig(): void;
}) {
  const {
    workspaces,
    activeWorkspaceId,
    agents,
    settings,
    newSession,
    connection,
    client,
    notice,
  } = useWorkbench();
  const workspace =
    workspaces.find((entry) => entry.id === activeWorkspaceId) ?? workspaces[0];
  const preferences = normalizeAgentPreferences(settings?.agentPreferences, agents);
  const route = resolveTagRoute(preferences, preferences.selectedTags ?? ["Flash"], agents);
  const hasUsableAgent = agents.some(canStartAgent);

  // An empty catalog while the socket is still coming up (or already dead) is
  // not "no workspace" — saying that sends people hunting for a folder when the
  // real problem is they never reached the machine.
  if (connection !== "ready") {
    // A refused handshake carries its own reason, and it is never "check the
    // port": the credential was revoked, or the two sides are different
    // versions. Showing the generic advice then sends people to fix the one
    // thing that is already working.
    const refused = connection === "closed" ? client?.failure ?? (notice ? { code: /身份验证|重新配对/.test(notice) ? "unauthorized" : "", message: notice } : null) : null;
    return (
      <Splash>
        <p className="text-sm">
          {connection === "closed" ? "连不上这台机器。" : "正在连这台机器…"}
        </p>
        <p className="mb-3 text-xs text-muted">
          {refused
            ? refused.message
            : connection === "closed"
              ? "确认地址里的端口能从你这边通到 daemon，或者改用和页面同一个端口的代理地址。"
              : "连上之后会直接进到一个会话。"}
        </p>
        {refused?.code === "unauthorized" ? (
          <p className="text-xs text-faint">
            这台机器可能已经把这个设备撤销了。到「设备」页把它忘掉，再重新配对一次。
          </p>
        ) : null}
      </Splash>
    );
  }

  if (!workspace) {
    return (
      <Splash>
        <p className="text-sm">先打开一个项目。</p>
        <p className="mb-3 text-xs text-muted">
          为项目选择一个文件夹或 .code-workspace，执行引擎将在这些目录中工作。
        </p>
        <OpenProject host={host} endpoint={endpoint} />
      </Splash>
    );
  }

  if (!hasUsableAgent) {
    return (
      <Splash>
        <p className="text-sm">还没有可用的模型。</p>
        <p className="mb-3 text-xs text-muted">
          添加一个模型 provider，或者登录一个 Agent；密钥和账号只保存在这台机器上。
        </p>
        <button
          type="button"
          className="rounded-md bg-accent px-3 py-1.5 text-xs text-white"
          onClick={onOpenAgentConfig}
        >
          去配置
        </button>
      </Splash>
    );
  }

  return (
    <Splash>
      <p className="flex items-center gap-1.5 text-sm">
        <WorkspaceIcon workspace={workspace} />
        <span>{workspace.name} 已就绪。</span>
      </p>
      <p className="mb-3 text-xs text-muted">
        {route ? "开一个会话，直接说你想做什么。" : "当前标签没有匹配项；进入会话后可编辑这台机器的模型与 Agent。"}
      </p>
      <button
        type="button"
        className="min-h-11 rounded-xl bg-accent px-4 text-sm text-white md:min-h-0 md:rounded-md md:px-3 md:py-1.5 md:text-xs"
        onClick={() => newSession(workspace.id, null, { tags: preferences.selectedTags ?? ["Flash"] })}
      >
        {route ? "新建会话" : "配置 Agent 并新建会话"}
      </button>
    </Splash>
  );
}

function Splash({ children }: { children: React.ReactNode }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-1 p-6 text-center">
      {children}
    </div>
  );
}

/**
 * The desktop app when its daemon is not there.
 *
 * Everything this app does runs through that process, so this screen is the
 * whole product being down. It says what went wrong in the shell's own words —
 * a path, a port, a permission — because the person reading it is the only one
 * who can see that machine.
 */
function DaemonTrouble({ host }: { host: Host }) {
  const [why, setWhy] = useState<string | null>(null);
  const [retrying, setRetrying] = useState(false);

  useEffect(() => {
    void host.problem?.().then(setWhy);
  }, [host]);

  return (
    <Splash>
      <p>本机的 daemon 没有起来。</p>
      {why ? (
        <p className="max-w-lg text-xs text-muted [overflow-wrap:anywhere]">{why}</p>
      ) : null}
      <div className="mt-2 flex gap-2">
        {host.retry ? (
          <button
            type="button"
            disabled={retrying}
            onClick={() => {
              setRetrying(true);
              void host
                .retry?.()
                .then(() => host.problem?.().then(setWhy))
                .finally(() => setRetrying(false));
            }}
            className="rounded-md border border-line px-3 py-1.5 text-xs text-fg hover:border-accent disabled:opacity-50"
          >
            {retrying ? "正在重启…" : "重试"}
          </button>
        ) : null}
        {/* The one screen where the workbench cannot fetch a log for you: there
            is no daemon to ask. Opening the directory is the only way left, and
            this is the screen where someone most needs it. */}
        {host.openLogs ? (
          <button
            type="button"
            onClick={() => host.openLogs?.()}
            className="rounded-md border border-line px-3 py-1.5 text-xs text-fg hover:border-accent"
          >
            打开日志目录
          </button>
        ) : null}
      </div>
      <p className="pt-2 text-xs text-faint">
        重启这个 App 也可以。一直是这样的话，日志目录里的 shell.log 与 daemon.log 说得出原因。
      </p>
    </Splash>
  );
}
