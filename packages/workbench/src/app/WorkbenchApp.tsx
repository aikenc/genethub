import { DetailBackButton } from "../ui/ListLayout";
import { WORKBENCH_SPLIT_WIDTH } from "../ui/breakpoints";
import "../ui/entity-lists.css";
import { usePageNavigation } from "./usePageNavigation";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import type { HistoryCoverage, Settings } from "@genehub/proto";

import { ChangesPanel } from "../changes/ChangesPanel";
import { claimMachine, deviceName } from "../devices/claim";
import { emitClientDiagnostic } from "../diagnostics";
import { MachineConnections, dialOf, followAbort, type MachineLease } from "../protocol/machine-connections";
import { MachineConnectionsContext } from "../protocol/machine-connection-context";
import { readRecentSessions, usePageVisible, useScope } from "../protocol/scopes";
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
import { Client, exportFork, type ProtocolDial } from "../protocol/client";
import { SettingsPanel } from "../settings/SettingsPanel";
import { readRtcEnabled } from "../settings/rtc";
import { Composer, resolveComposerPhase } from "../session/Composer";
import { NewSessionPanel } from "../session/NewSessionPanel";
import { PermissionCard } from "../session/Permission";
import { ProviderConfigurationCard } from "../settings/ProviderConfigurationCard";
import { TimelineView } from "../session/TimelineView";
import { InputDelivery } from "../session/InputDelivery";
import { canHandleInteraction } from "../session/attention";
import { sessionCreateArgs } from "../session/timeline";
import type { ForkController, ForwardController } from "../session/TimelineView";
import type { ForkMachineOption } from "../session/ForkDialog";
import { useSessionSummary, readSessions, catalogLoaded, readWorkspaces, useTimeline, useAgentPreferences, useAgents, useCatalog, useWorkbench, useWorkspaces, workbenchForClient } from "../session/store";
import {
  mediaTagsForTimeline, normalizeTags, normalizeAgentPreferences, resolveTagRoute,
} from "../session/capability-preferences";
import { catalogSession, MachineSummaryDirectory } from "../workspace/directory";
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
import { AgentConfigDialog } from "../agents/AgentConfigDialog";
import { AgentRequestDialog } from "../agents/AgentRequestDialog";
import { OpenProject, type OpenWorkspaceHandle } from "../workspace/OpenProject";
import { WorkspaceAffordance } from "../workspace/WorkspaceAffordance";
import { WorkspaceIcon } from "../workspace/WorkspaceIcon";
import { PreviewEntryStrip } from "../workspace/PreviewEntryStrip";
import type { SpeechInputProblem } from "../speech/useSpeechInput";
import { canStartAgent } from "../presentation/catalog/resolve";

// Keep the default connection factory stable across renders.
const openConnection = (endpoint: Endpoint, redial: () => Promise<string | ProtocolDial>) => new Client({
  ...dialOf(endpoint), redial, credential: endpoint.credential,
  rtcEnabled: readRtcEnabled(), onDiagnostic: emitClientDiagnostic,
});

type MachineBroker = ForkController & ForwardController;
type PendingNavigation =
  | { machineId: string; sessionId: string; from: Client | null }
  | { machineId: string; workspaceId?: string | null; addProject?: boolean; newDraft?: boolean; localId?: string };

const errorMessage = (error: unknown) => error instanceof Error ? error.message : String(error);
function navigationProblem(error: unknown) {
  if (error instanceof DOMException && error.name === "AbortError") return;
  useWorkbench.setState({ notice: errorMessage(error) });
}

export function App({
  host = detectHost(), connect = openConnection, extraTabs = [], claim = claimMachine,
  welcome, mobileTools, desktopTools, sidebarMenu, onReportSpeechProblem, onReportSession,
}: {
  host?: Host;
  /** Each retry can obtain a fresh address and one-use forwarding ticket. */
  connect?: (endpoint: Endpoint, redial: () => Promise<string | ProtocolDial>) => Client;
  extraTabs?: ExtraTab[];
  claim?: typeof claimMachine;
  /** Embedders can supply onboarding when no machine is available. */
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
  const [endpoint, setEndpoint] = useState<Endpoint | null | "loading">("loading");
  // Null follows the shell's current default endpoint.
  const [target, setTarget] = useState<string | null>(null);
  // Pairing must suppress the first endpoint connection until it has credentials.
  const [claiming, setClaiming] = useState<"idle" | "working" | { error: string }>(() =>
    host.pendingPairing?.() ? "working" : "idle");
  const { sessionsOpen, setSessionsOpen, section, setSection, back: backPage, replaceNextPage,
    rootNextPage, nested, overviewSurface, setOverviewSurface } = usePageNavigation();
  const expertCreator = useRef<OpenWorkspaceHandle>(null);
  const [composerHeight, setComposerHeight] = useState(128);
  const [composerMinimized, setComposerMinimized] = useState(false);
  // The phone drawer starts closed and the desktop sidebar starts visible.
  const [sidebarHidden, setSidebarHidden] = useState(false);
  const pickedMachine = useRef<Target | null>(null);
  const connections = useMemo(() => new MachineConnections({
    watchTargets: host.watchTargets,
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
  const directory = useMemo(() => new MachineSummaryDirectory(connections, {cacheScope:host.cacheScope, includeArchived:true}), [connections,host]);
  const closeConnections = useRef(new Map<MachineConnections, ReturnType<typeof setTimeout>>());
  useEffect(() => {
    const pending = closeConnections.current;
    const timer = pending.get(connections);
    if (timer) clearTimeout(timer);
    pending.delete(connections);
    return () => { pending.set(connections, setTimeout(() => { directory.close(); connections.close(); pending.delete(connections); }, 0)); };
  }, [connections]);
  const directoryView = useSyncExternalStore(directory.subscribe, directory.snapshot, directory.snapshot);
  const [draftChooser, setDraftChooser] = useState(false);
  const [pendingNavigation, setPendingNavigation] = useState<PendingNavigation>();
  const navigationRequest = useRef<AbortController>();
  const clearNavigation = useCallback(() => {
    navigationRequest.current?.abort();
    setPendingNavigation(undefined);
  }, []);
  useEffect(() => () => navigationRequest.current?.abort(), [connections]);
  const navigate = useCallback(async (
    destination: Target | ((signal: AbortSignal) => Promise<Target>),
    apply: (target: Target, lease: MachineLease, signal: AbortSignal) => void | Promise<void>,
    options: { signal?: AbortSignal; foreground?: boolean } = {},
  ) => {
    options.signal?.throwIfAborted();
    clearNavigation();
    const controller = navigationRequest.current = new AbortController();
    const unbind = followAbort(options.signal, controller);
    const { signal } = controller;
    try {
      const machine = typeof destination === "function" ? await destination(signal) : destination;
      const lease = await connections.acquire(machine, { signal, foreground: options.foreground });
      try {
        signal.throwIfAborted();
        await apply(machine, lease, signal);
      } finally { lease.release(); }
    } catch (error) {
      if (!signal.aborted) throw error;
    } finally {
      unbind();
      if (navigationRequest.current === controller) navigationRequest.current = undefined;
    }
  }, [connections, clearNavigation]);
  const pickTarget = useCallback((picked: Target, next: Endpoint, intent?: PendingNavigation) => {
    setPendingNavigation(intent);
    pickedMachine.current = picked;
    // The local machine goes back to following the shell, which is the only
    // thing that knows where its daemon moved to.
    setTarget(picked.kind === "local" ? null : picked.id);
    // Reuse an unchanged endpoint to keep its connection.
    setEndpoint((current) => current !== "loading" && current?.url === next.url ? current : next, );
  }, []);

  useEffect(() => host.onTargetRequested?.((picked, next) => {
    clearNavigation();
    pickTarget(picked, next);
  }), [host, pickTarget, clearNavigation]);
  const reveal = (section: "sessions" | "spaces") => {
    setSection(section);
    setSessionsOpen(false);
  };
  const workbench = useWorkbench();
  const timeline = useTimeline(workbench);
  const sessionsLoaded = catalogLoaded(useCatalog());
  const workspaces = useWorkspaces();
  const agents = useAgents();
  const visiblePage = usePageVisible();
  const { activeSessionId: sessionId, activeTabId, draft, client, connection } = workbench;
  const chatSource = sessionId && visiblePage && section === "sessions" && activeTabId === `chat:${sessionId}`
    ? workbench.client : null;
  const sessionQuery = sessionId ? { sessionId } : undefined;
  const previewReview = useScope(chatSource, "session.previewAnnotations.get", sessionQuery);
  const drafts = useScope(chatSource, "session.drafts", sessionQuery);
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
  useLayoutEffect(() => {
    const state = useWorkbench.getState();
    if (!state.client || state.client !== workbench.client ||
        state.activeSessionId !== sessionId || state.activeTabId !== activeTabId) return;
    if (chatSource === state.client) state.resumeSessionBody();
    else state.pauseSessionBody();
  }, [workbench.client, chatSource, sessionId, activeTabId, workbench.connection, sessionsLoaded]);
  // Keep Space browsing stable during background hydration. Reveal explicit session or tool jumps.
  const previousSession = useRef(sessionId);
  const firstSessionSeen = useRef(false);
  const previousDraft = useRef(draft?.localId);
  useEffect(() => {
    const tab = workbench.tabs.find((item) => item.id === activeTabId);
    if (sessionId && !firstSessionSeen.current) {
      firstSessionSeen.current = true;
      if (!previousDraft.current && !readWorkbenchLocation()?.sessionId) { previousSession.current = sessionId; return; }
    }
    if ((sessionId && sessionId !== previousSession.current) || (tab && tab.kind !== "chat")) {
      reveal("sessions");
    }
    previousSession.current = sessionId;
    previousDraft.current = draft?.localId;
  }, [activeTabId, sessionId, draft?.localId]);
  const theme = useTheme((state) => state.resolved);
  const activeTab = workbench.tabs.find(tab => tab.id === activeTabId);
  const session = useSessionSummary(sessionId);
  const interactionController = session && canHandleInteraction(session) ? session : undefined;
  // A reconnect restores durable running status even before live events supply a turn ID.
  const durableInput = !!workbench.client?.identity && !session?.historyOnly;
  const phase = resolveComposerPhase({
    pending: timeline.pending, timelineStatus: timeline.status, activeTurn: timeline.activeTurn, sessionStatus: session?.status,
  });
  const agentId = session?.agentId ?? draft?.agentId ?? null;
  const currentAgent = agents.find((agent) => agent.id === agentId);
  const agentPreferences = normalizeAgentPreferences( useAgentPreferences(), agents, );
  const selectedTags = normalizeTags(
    session?.routingTags?.length
      ? session.routingTags
      : draft?.tags?.length ? draft.tags : agentPreferences.selectedTags ?? ["Flash"],
  );
  const automaticMediaTags = normalizeTags([
    ...(session?.mediaTags ?? []),
    ...mediaTagsForTimeline(timeline.items),
  ]);
  const importedReadOnly = session?.imported?.continuation === "readOnly";
  const historyOnly = session?.historyOnly === true;
  const sessionReadOnly = importedReadOnly || historyOnly;
  const composing = Boolean(sessionId || draft);
  const starting = Boolean(draft && !sessionId);
  const deviceHandle = client?.identity?.machineId ?? readWorkbenchLocation()?.deviceHandle ?? null;
  const hrefLocation = useMemo(() => {
    if (!deviceHandle) return null;
    const current = readWorkbenchLocation();
    return scopedWorkbenchLocation(workbench.addressScope, {
      deviceHandle,
      workspaceId: workbench.draft?.workspaceId ?? workbench.activeWorkspaceId,
      sessionId: workbench.draft ? NEW_SESSION_ID : workbench.activeSessionId,
      preview: workbench.previewFloat?.path ?? null,
      dialog: current?.dialog ?? readWorkbenchDialog(),
      tabs: workbench.tabs .map((tab) => encodeTabToken(tab))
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
  useWorkbenchDocumentTitle( endpoint !== "loading" && endpoint !== null ? endpoint.label : null, );
  useWorkbenchHrefSync(host.kind === "browser" && deviceHandle !== null && connection === "ready", hrefLocation, true);

  useEffect(() => {
    if (host.kind !== "browser") return;
    const loc = readWorkbenchLocation(), saved = window.history.state?.genehubPage;
    setLandingIntent(loc ? {
      workspaceId: loc.workspaceId, sessionId: loc.sessionId, previewPath: loc.preview, tabs: loc.tabs,
      localDraftId: saved?.draftLocalId, localDraftWorkspaceId: saved?.workspaceId,
    } : null);
  }, [host, target, endpoint]);

  useEffect(() => {
    if (host.kind !== "browser") return;
    const apply = () => {
      clearNavigation();
      const saved = window.history.state?.genehubPage as { machineId?: string; sessionId?: string; workspaceId?: string } | undefined;
      const loc = readWorkbenchLocation();
      if (!loc) return;
      const state = useWorkbench.getState();
      const desiredDevice = saved?.machineId ?? loc.deviceHandle;
      if (state.client?.identity && !locatorsMatch(state.client.identity.machineId, desiredDevice) && host.targets && host.openTarget) {
        void navigate(async signal => {
          const targets = await connections.targets(signal);
          const machine = targets.find(target => locatorsMatch(target.deviceHandle ?? target.id, desiredDevice));
          if (!machine) throw new Error("此地址的机器不在已授权目录中。");
          return machine;
        }, (machine, lease) => {
          const cached = workbenchForClient(lease.client);
          const machineId = lease.client.identity!.machineId;
          let intent: PendingNavigation | undefined;
          const wantedSession = saved?.sessionId ?? loc.sessionId;
          const wantedWorkspace = saved?.workspaceId ?? loc.workspaceId;
          if (wantedSession && wantedSession !== NEW_SESSION_ID) {
            const id = expandLocator(wantedSession, cached ? readSessions(cached).map(session => session.id) : []) ?? (wantedSession.startsWith("s_") ? wantedSession : null);
            if (id) intent = { machineId, sessionId: id, from: state.client };
          } else if (wantedWorkspace) {
            const id = expandLocator(wantedWorkspace, readWorkspaces(lease.client).map(workspace => workspace.id)) ?? (wantedWorkspace.startsWith("w_") ? wantedWorkspace : null);
            if (id) intent = { machineId, workspaceId: id };
          }
          pickTarget(machine, lease.endpoint, intent);
        }).catch(navigationProblem);
        return;
      }
      if (saved) return;
      const workspaces = readWorkspaces(state.client);
      const workspaceId = loc.workspaceId ? expandLocator(loc.workspaceId, workspaces.map(workspace => workspace.id)) : null;
      const namedSession = loc.sessionId && loc.sessionId !== NEW_SESSION_ID;
      const sessionId = namedSession ? expandLocator(loc.sessionId!, readSessions(state).map(session => session.id)) : null;
      if (namedSession) {
        const missing = () => useWorkbench.setState({ notice: "这个会话已经不在了。" });
        if (!sessionId) missing();
        else if (!locatorsMatch(sessionId, state.activeSessionId)) void state.selectSession(sessionId).catch(missing);
      } else if (loc.workspaceId && !workspaceId) {
        useWorkbench.setState({ notice: "这个地址对不上。" });
      } else {
        const home = workspaceId ?? state.activeWorkspaceId ?? workspaces[0]?.id;
        if (home) state.newSession(home, null, { addressScope: workspaceId ? "workspace" : "machine" });
      }
      if (loc.tabs?.length) state.restoreStrip(loc.tabs);
      if (loc.preview) {
        const device = state.client?.identity?.machineId ?? loc.deviceHandle;
        const workspace = workspaceId ?? state.activeWorkspaceId;
        const roots = workspaces.find(entry => entry.id === workspace)?.folders.map(folder => folder.rootHandle) ?? [];
        const path = expandPreviewPath(loc.preview, roots) ?? loc.preview;
        if (device && workspace) state.openPreviewFloat({ deviceHandle: device, workspaceHandle: workspace, path, sessionId });
      } else if (state.previewFloat) state.closePreviewFloat();
    };
    window.addEventListener("popstate", apply);
    return () => window.removeEventListener("popstate", apply);
  }, [host, connections, pickTarget, navigate, clearNavigation]);

  // The native window needs the current palette during resize.
  useEffect(() => { host.window?.setBackground(theme === "dark"); }, [host, theme]);

  useEffect(() => setComposerMinimized(false), [workbench.activeSessionId, starting]);

  useEffect(() => {
    const media = window.matchMedia?.("(min-width: " + WORKBENCH_SPLIT_WIDTH + "px)");
    const resize = () => {
      connections.setLimit(media?.matches === false ? 4 : 8);
      if (media) useWorkbench.getState().setTabLimit(media.matches ? 16 : 6);
    };
    resize();
    media?.addEventListener?.("change", resize);
    return () => media?.removeEventListener?.("change", resize);
  }, [connections, workbench.client]);

  // Redeem the one-use invite before resolving the normal endpoint.
  useEffect(() => {
    const invite = host.pendingPairing?.();
    if (!invite) return;
    let cancelled = false;
    void claim(invite.endpoint, invite.code, deviceName()).then(machine => {
      if (cancelled) return;
      host.rememberPairing?.(machine);
      setClaiming("idle");
    }).catch(error => { if (!cancelled) setClaiming({ error: errorMessage(error) }); });
    return () => { cancelled = true; };
  }, [host, claim]);

  // Native listeners can fire before asynchronous unsubscription finishes.
  const following = useRef(true);
  following.current = target === null;

  useEffect(() => {
    if (claiming !== "idle") return;
    // Only follow local port changes while using the default endpoint.
    if (target !== null) return;
    const look = () =>
      void host.endpoint().then((found) => {
        if (following.current) setEndpoint(found);
      });
    look();
    return host.onEndpointChange?.(look);
  }, [host, claiming, target]);

  useEffect(() => {
    const open = (action?: "claimLink" | "checkUpdates") => () => {
      const state = useWorkbench.getState();
      if (action) void state[action]().catch(error => {
        useWorkbench.setState({ notice: errorMessage(error) });
      });
      state.openTab("settings");
    };
    const stops = [
      host.onPairRequested?.(open()),
      host.onClaimRequested?.(open("claimLink")),
      host.onUpdateRequested?.(open("checkUpdates")),
    ];
    return () => stops.forEach(stop => stop?.());
  }, [host]);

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
      if (!cancelled) useWorkbench.setState({ connection: "closed", notice: errorMessage(error) });
    });
    return () => {
      cancelled = true;
      if (lease) {
        useWorkbench.getState().detach(lease.client);
        lease.release();
      }
    };
  }, [endpoint, connections, host, target, claiming]);

  useEffect(() => {
    const intent = pendingNavigation;
    if (!intent || workbench.client?.identity?.machineId !== intent.machineId) return;
    const session = "sessionId" in intent;
    // Direct session selection can start before the directory is hydrated.
    if (session ? workbench.connection !== "ready" || workbench.client === intent.from
      : !intent.addProject && !sessionsLoaded) return;
    setPendingNavigation(undefined);
    rootNextPage();
    if (session) {
      void useWorkbench.getState().selectSession(intent.sessionId)
        .catch(error => useWorkbench.setState({ notice: errorMessage(error) }));
    } else if (intent.addProject) expertCreator.current?.open();
    else if (intent.newDraft || intent.workspaceId) useWorkbench.getState().newSession(intent.workspaceId ?? null, null, { addressScope: intent.newDraft ? "machine" : "workspace", localId:intent.localId });
    reveal(session ? "sessions" : "spaces");
  }, [pendingNavigation, workbench.client, workbench.connection, sessionsLoaded]);

  const sourceMachineId = workbench.client?.identity?.machineId ?? "current";
  const sourceMachine = useMemo<ForkMachineOption>(() => ({
    id: sourceMachineId, routeId: target ?? sourceMachineId,
    label: endpoint && endpoint !== "loading" ? endpoint.label : "当前机器",
    kind: target === null && host.kind === "desktop" ? "local" : "remote", online: connection === "ready",
  }), [endpoint, host.kind, sourceMachineId, target, connection]);
  const machineBroker = useMemo<MachineBroker | undefined>(() => {
    if (!host.targets || !host.openTarget) return undefined;
    const onMachine = <T,>(machine: ForkMachineOption, exchange: (client: Client) => Promise<T>, signal?: AbortSignal): Promise<T> =>
      connections.use({ id: machine.routeId, deviceHandle: machine.id === "current" ? undefined : machine.id,
        label: machine.label, kind: machine.kind }, exchange, signal);
    const jumpTo: MachineBroker["jumpTo"] = (machine, sessionId) => {
      // Cross-machine navigation is an explicit action on the completion banner.
      const destination: Target = { id: machine.routeId, deviceHandle: machine.id, label: machine.label, kind: machine.kind, online: true };
      void navigate(destination, (target, lease) => {
        const previous = useWorkbench.getState().client;
        const machineId = lease.client.identity!.machineId;
        pickTarget(target, lease.endpoint,
          { machineId, sessionId, from: previous?.identity?.machineId === machineId ? null : previous });
      }).catch(navigationProblem);
    };
    return {
      sourceMachine,
      async listMachines(signal) {
        return (await connections.targets(signal)).map((machine): ForkMachineOption => ({
          id: machine.deviceHandle ?? machine.id,
          routeId: machine.id,
          label: machine.label,
          kind: machine.kind,
          ...(machine.online === undefined ? {} : { online: machine.online }),
        }));
      },
      async loadCatalog(machine, signal) {
        return onMachine(machine, async (client) => {
          const [agents, workspaces, settings] = await Promise.all([
            client.readScope<import("@genehub/proto").AgentInfo[]>("agents"),
            client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list"),
            client.readScope<Settings>("settings"),
          ]);
          return { agents, workspaces, agentPreferences: settings.agentPreferences, };
        }, signal);
      },
      loadSessions: (machine, signal) => onMachine(machine, client => readRecentSessions(client, { signal }), signal),
      async deliver(machine, target, capsule) {
        return onMachine(machine, async (client) => {
          const sessionId = target.kind === "session" ? target.sessionId
            : (await client.act("session.create", sessionCreateArgs(target.workspaceId, target.target))).id;
          await client.act("session.send", { sessionId, text: capsule, attachments: [] });
          return { sessionId };
        });
      },
      async fork(turnId, selection) {
        const state = useWorkbench.getState();
        const source = catalogSession(state.client, state.activeSessionId);
        if (!source || !state.client) return false;
        if (selection.machine.id === sourceMachine.id) {
          return state.forkSession(turnId, { target: selection.target ?? undefined });
        }

        const { target, machine } = selection;
        if (!target) throw new Error("跨机器 Fork 需要明确的 Agent 与模型");
        const transfer = await exportFork(state.client, { sessionId: source.id, turnId });
        const created = await onMachine(machine, client => client.act("session.fork", {
          source: { kind: "transfer", data: transfer }, destination: { target },
        }));
        useWorkbench.getState().setCompletionNotice({
          text: `已在「${selection.machine.label}」创建 Fork 会话`,
          actionLabel: "前往查看",
          onAction: () => jumpTo(machine, created.id),
        });
        return true;
      },
      jumpTo,
    };
  }, [connections, host.openTarget, host.targets, pickTarget, navigate, sourceMachine]);

  if (claiming === "working") return <Splash>正在和这台机器配对…</Splash>;
  if (claiming !== "idle") return (
    <Splash>
      <p>配对没有完成。</p>
      <p className="text-muted">{claiming.error}</p>
      <p className="text-xs text-faint">配对链接只能用一次，请在那台机器上重新生成一个。</p>
    </Splash>
  );
  if (endpoint === "loading") return <Splash>正在查找这台机器…</Splash>;
  if (!endpoint) {
    if (welcome) return <>{welcome()}</>;
    if (host.kind === "desktop") return <DaemonTrouble host={host} />;
    return <Splash>
      <p>没有可连接的机器。</p>
      <p className="text-muted">在桌面端点「连接」，或者从「我的机器」页面打开工作台。</p>
    </Splash>;
  }

  const showChat = !activeTab || activeTab.kind === "chat";
  const kind = activeTab?.kind ?? "chat";
  const workspace = workspaces.find(entry => entry.id === workbench.activeWorkspaceId) ?? workspaces[0];
  const entryWorkspace = (session && workspaces.find(entry => entry.id === session.workspaceId)) ?? workspace;
  const hasEntryStrip = Boolean(entryWorkspace?.previewEntries?.length && entryWorkspace.folders[0] && client);

  const openOverview = (id: string, surface = "sessions", localId?: string) => {
    setDraftChooser(false);
    const state = useWorkbench.getState();
    const machine = state.client?.identity?.machineId ?? "";
    const existing = draftIdentities(machine).find(d => d.workspaceId === id && hasLocalDraftContent(`${machine}:${d.localId}`));
    const draftId = localId ?? (state.draft?.workspaceId === id ? state.draft.localId : existing?.localId);
    if (state.draft?.workspaceId !== id || state.activeSessionId || state.tabs.find(tab => tab.id === state.activeTabId)?.kind !== "chat" || (localId && localId !== state.draft?.localId)) state.newSession(id, null, { localId: draftId, addressScope: "workspace" });
    setOverviewSurface(surface, true);
    reveal("spaces");
  };
  const beginDraft = (machine?: Target, workspaceId?: string, keepDraft = false) => {
    const before = useWorkbench.getState();
    const oldId = keepDraft ? before.draft?.localId : undefined;
    const localId = oldId ?? crypto.randomUUID();
    const carry = oldId ? readLocalDraft(`${before.client?.identity?.machineId}:${oldId}`) : undefined;
    setDraftChooser(true); setOverviewSurface("sessions");
    if (!machine || machine.deviceHandle === useWorkbench.getState().client?.identity?.machineId) {
      clearNavigation();
      workbench.newSession(workspaceId ?? null, null, { localId });
      rootNextPage();
      reveal("spaces");
      return;
    }
    void navigate(machine, (machine, lease) => {
      const destination = machine.deviceHandle ?? lease.client.identity!.machineId;
      if (carry) {
        const portable = carry.attachments.filter(a => Boolean(a.dataBase64)).map(a => ({...a,path:undefined}));
        const missing = carry.attachments.length - portable.length;
        saveLocalDraft(`${destination}:${localId}`, {...carry, attachments:portable, missingAttachments:carry.missingAttachments+missing,
          ...(missing ? {recoveryNotice:"原设备附件保留在原草稿，请在此设备重新添加。"} : {})});
      }
      pickTarget(machine, lease.endpoint, { machineId: lease.client.identity!.machineId, workspaceId: workspaceId ?? null, newDraft: true, localId });
    }).catch(navigationProblem);
  };
  const toolPanels: Partial<Record<typeof kind, React.ReactNode>> = {
    files: <FilesPanel />,
    terminal: <TerminalPanel />,
    settings: <SettingsPanel host={host} endpoint={endpoint} />,
    logs: <LogsPanel onOpenDirectory={host.openLogs} />,
    devices: <DevicesPanel host={host} />,
    processes: <ProcessesPanel />,
  };
  const panel = toolPanels[kind];
  const panelClass = kind === "logs" ? "flex min-h-0 flex-1 flex-col"
    : kind === "settings" || kind === "devices" ? "min-h-0 flex-1 overflow-y-auto" : "min-h-0 flex-1";
  const chatDraft = showChat && starting;
  const directorySection = section === "spaces" || section === "sessions";
  const detailVisible = section === (chatDraft ? "spaces" : "sessions");
  const { completionNotice, rightPanel } = workbench;
  const { pendingPermission: permission, permissionProgress } = timeline;
  const { imported } = session ?? {};
  const headingKey = sourceMachineId + ":" + session?.id;
  const timelineKey = (deviceHandle ?? endpoint.label) + ":" + (session?.id ?? "empty");
  const composerKey = (workbench.client?.identity?.machineId ?? endpoint.label) + ":" +
    (session?.id ?? draft?.localId ?? "empty");
  const clearCompletion = () => workbench.setCompletionNotice(null);
  const runCompletion = () => {
    clearCompletion();
    completionNotice?.onAction?.();
  };

  const { activeWorkspaceId } = workbench;
  const speech = client && activeWorkspaceId && client.identity?.features?.includes("speech.transcribe.v2") ? {
    client, workspaceId: activeWorkspaceId,
    ...(sessionId ? { sessionId } : {}),
    onOpenSettings: () => workbench.openTab("settings"),
    onOpenLogs: () => workbench.openTab("logs"),
    ...(onReportSpeechProblem ? { onReportProblem: onReportSpeechProblem } : {}),
  } : undefined;

  return (
    <MachineConnectionsContext.Provider value={connections}><AgentDetailsEnvironment.Provider value={{ host, endpoint, onCreateExpert: () => expertCreator.current?.open(), onOverview: (id, surface, child) => { if (sessionsOpen && section === "spaces") rootNextPage(); else if (useWorkbench.getState().draft && !useWorkbench.getState().activeSessionId && !child) replaceNextPage(); openOverview(id, surface); }, workspaceTools: (id) => <div className="mt-3 flex flex-wrap gap-2">{extraTabs.filter(tab => !tab.scope || tab.scope === "workspace").map(tab => <button type="button" key={tab.id} className="min-h-11 rounded-lg border border-line px-3 text-sm" onClick={() => { useWorkbench.setState({activeWorkspaceId: id}); workbench.openTab(`extra:${tab.id}`, tab.label); }}>{tab.label}</button>)}</div> }}>
    <div className="genehub-ui flex h-full min-h-0 max-w-full flex-col overflow-hidden bg-bg">
      <OpenProject ref={expertCreator} host={host} endpoint={endpoint} variant="none" driveUrl onOpened={() => { const id = useWorkbench.getState().draft?.workspaceId; if (id) openOverview(id); }} />
      <TitleBar host={host} endpoint={endpoint} sidebarHidden={sidebarHidden}
        openProject={picker => expertCreator.current?.open(picker)} onToggleSidebar={() => setSidebarHidden(hidden => !hidden)} />

      <div className="flex min-h-0 min-w-0 flex-1 flex-col md:flex-row">
        <WorkbenchNavigation detail={directorySection && !sessionsOpen} section={section === "sessions" && !showChat ? "tools" : section} onChange={(next) => {
          rootNextPage();
          setSessionsOpen(next === "sessions" || next === "spaces");
          if (next === "sessions" && !showChat) {
            const chat = [...workbench.tabs].reverse().find((tab) => tab.kind === "chat");
            if (chat) workbench.activateTab(chat.id);
            else workbench.newSession(null, null);
          }
          setSection(next);
        }} />
        <MachineDirectoryLists connections={connections} directory={directory} view={directoryView}
          endpoint={endpoint} section={section === "spaces" ? "projects" : "sessions"}
          open={sessionsOpen} hidden={sidebarHidden || !directorySection || section === "sessions" && !showChat}
          onOpen={(machine, sessionId, workspaceId, signal) =>
            navigate(machine, async (machine, lease, current) => {
              if (workspaceId) setDraftChooser(false);
              const previous = useWorkbench.getState().client;
              // A previous remote attachment may still be pending when the user returns.
              const machineId = lease.client.identity!.machineId;
              const same = previous === lease.client;
              const intent = same ? undefined : sessionId ? { machineId, sessionId, from: previous }
                : workspaceId ? { machineId, workspaceId } : undefined;
              pickTarget(machine, lease.endpoint, intent);
              if (same && sessionId) {
                rootNextPage();
                const selecting = useWorkbench.getState().selectSession(sessionId);
                reveal("sessions");
                return selecting;
              }
              if (same && workspaceId) openOverview(workspaceId);
              if (!current.aborted) {
                rootNextPage();
                reveal(sessionId ? "sessions" : "spaces");
              }
            }, { signal, foreground: true })
          } onNewSession={beginDraft}
          onAddProject={machine => {
            if (!machine || machine.deviceHandle === useWorkbench.getState().client?.identity?.machineId) {
              clearNavigation();
              expertCreator.current?.open();
              return;
            }
            void navigate(machine, (machine, lease) => {
              pickTarget(machine, lease.endpoint, { machineId: lease.client.identity!.machineId, addProject: true });
            }).catch(navigationProblem);
          }} />
        {section === "discover" ? <section style={{ paddingTop: "calc(1.5rem + var(--safe-area-top))" }} className="min-h-0 min-w-0 flex-1 overflow-y-auto p-6" aria-label="发现"><div className="mx-auto max-w-2xl py-8"><p className="text-xs text-muted">{endpoint.label}</p><h1 className="mt-3 text-2xl font-medium">发现</h1><p className="mt-6 text-base leading-relaxed text-muted">来自各个项目的新想法，将在这里与你见面。</p><p className="mt-3 text-sm leading-relaxed text-faint">自动发现尚未启用。你现在可以进入任一项目，让它基于已有内容提出建议。</p><button type="button" className="mt-6 min-h-11 rounded-xl bg-accent px-4 text-sm text-white" onClick={() => { setSessionsOpen(true); setSection("spaces"); }}>浏览项目</button></div></section> : null}
        {section === "tools" ? <section className="flex min-h-0 min-w-0 flex-1 flex-col" aria-label="全局设置"><header style={{ paddingTop: "calc(1rem + var(--safe-area-top))" }} className="border-b border-line px-6 py-4"><p className="text-xs text-muted">{endpoint.label}</p><h1 className="mt-1 text-xl font-medium">设置</h1><p className="mt-2 text-xs text-muted">文件、变更和终端位于所属项目。</p></header><ToolsMenu scope="global" density="phone" extraTabs={extraTabs} onNavigate={() => setSection("sessions")}><div>{sidebarMenu}</div><div className="md:hidden">{mobileTools}</div><div className="hidden md:block">{desktopTools}</div></ToolsMenu></section> : null}

        {directorySection && !detailVisible && <section aria-label="未选择内容" className="hidden min-w-0 flex-1 items-center justify-center bg-bg p-6 text-sm text-muted md:flex">{section === "spaces" ? "选择一个项目，查看会话与配置" : "选择会话，继续话题"}</section>}
        <main className={detailVisible ? `${sessionsOpen ? "hidden md:flex" : "flex"} min-h-0 min-w-0 flex-1 flex-col` : "hidden"}>
          {!chatDraft && <header
            className="relative flex shrink-0 items-center gap-1 border-b border-line bg-surface px-2"
            style={{ paddingTop: "env(safe-area-inset-top)" }} >
            <DetailBackButton label={nested ? "返回" : showChat ? "会话列表" : "返回"} listVisible={!nested && showChat && !sidebarHidden} onClick={backPage}/>
            {showChat && session ? <SessionHeading key={headingKey} session={session} workspace={workspaces.find(entry => entry.id === session.workspaceId)} onOpenExpert={openOverview} onReportSession={onReportSession} machineName={endpoint.label} /> : <div className="min-w-0 flex-1 px-2 py-2"><h1 className="truncate text-lg font-semibold">{activeTab?.title}</h1><p className="truncate text-xs text-muted">{endpoint.label}</p></div>}
            {connection !== "ready" && <span role="status" title={endpoint.label}
              className={"shrink-0 text-[11px] " + (connection === "closed" ? "text-danger" : "text-accent-bright")}>
              {connection === "closed" ? "已断开" : "连接中…"}
            </span>}
            <BackgroundBadge enabled={section === "sessions" && showChat} />
          </header>}
          {!chatDraft && <PreviewEntryStrip workspace={entryWorkspace} session={showChat && !starting ? session : undefined} />}
          {!hasEntryStrip && showChat && !starting && session && <SessionCoordination key={headingKey} session={session} />}

          {completionNotice && (
            <p role="status" className="flex shrink-0 items-center gap-2 border-b border-line bg-raised px-3 py-1.5 text-xs text-fg">
              <span className="min-w-0 flex-1">{completionNotice.text}</span>
              {completionNotice.actionLabel && completionNotice.onAction && (
                <button type="button" className="shrink-0 text-accent underline decoration-dotted hover:text-fg"
                  onClick={runCompletion}>{completionNotice.actionLabel}</button>
              )}
              <button type="button" aria-label="关闭提示" className="shrink-0 text-faint hover:text-fg"
                onClick={clearCompletion}>×</button>
            </p>
          )}
          {imported && (
            <div className={historyNoticeClass}>
              <span>已从 {imported.agentId} 导入 · {imported.continuation === "native" ? "可继续对话" : "只读历史"}</span>
              {imported.warnings.map(warning => <span key={warning} className="ml-2 text-faint">{warning}</span>)}
              {imported.coverage && <span className="ml-2 text-faint">{importCoverageLabel(imported.coverage)}</span>}
            </div>
          )}
          {historyOnly && <div className={historyNoticeClass}>历史会话 · 原执行机制已退役，可 fork 后继续</div>}

          <div className="flex min-h-0 flex-1">
            <section className="relative flex min-w-0 flex-1 flex-col">
              {showChat && !composing &&
                <FirstRun host={host} endpoint={endpoint} onOpenAgentConfig={() => workbench.openAgentConfig()} />}
              {showChat && composing && <>
                    <div className="min-h-0 flex-1 overflow-hidden">
                      {starting ? (
                        <NewSessionPanel onOpenProject={(machine,id) => {
                          void navigate(machine, (machine, lease) => {
                            setDraftChooser(false);
                            pickTarget(machine, lease.endpoint, { machineId: lease.client.identity!.machineId, workspaceId: id });
                            rootNextPage();
                            reveal("spaces");
                          }, { foreground: true }).catch(navigationProblem);
                        }} draftPicker={draftChooser} sources={directoryView.sources} onPickDraftProject={(machine,id) => beginDraft(machine,id,true)} host={host} endpoint={endpoint} surface={overviewSurface} onSurface={setOverviewSurface} onBack={backPage} nested={nested} />
                      ) : (
                        <div className="relative h-full">
                          <TimelineView
                            key={timelineKey} readingKey={timelineKey}
                            visible={section === "sessions" && (!sessionsOpen || window.innerWidth >= WORKBENCH_SPLIT_WIDTH)}
                            state={timeline}
                            {...(machineBroker ? { forkController: machineBroker, forwardController: machineBroker } : {})}
                            onForwardToNewSession={() => {
                              const workspaceId = useWorkbench.getState().draft?.workspaceId;
                              if (!workspaceId) return;
                              rootNextPage();
                              openOverview(workspaceId);
                            }}
                            bottomInset={permission || permissionProgress ? 0 : composerHeight}
                            onScrollBack={() => setComposerMinimized(true)}
                            onReturnToBottom={() => setComposerMinimized(false)} />
                        </div>
                      )}
                    </div>
                    {(permission || permissionProgress) && (
                      <div className={permission && !historyOnly ? "z-20 min-h-0 shrink overflow-y-auto px-4 pb-4 pt-2"
                        : "z-20 shrink-0 px-4 pt-2 " + (permission ? "pb-4" : "pb-2")}>
                        {!permission ? (
                          <div role="status" className="mx-auto max-w-chat rounded-xl border border-accent/40 bg-raised px-3 py-2 text-sm text-fg">
                            {permissionProgress?.message}
                          </div>
                        ) : historyOnly ? (
                          <div role="status" className="mx-auto max-w-chat rounded-xl border border-line bg-raised px-3 py-2 text-xs text-muted">
                            工作节点有待处理问题，由上级 Agent 跟进；此会话只读。
                            {interactionController && interactionController.id !== session?.id &&
                              <button type="button" className="ml-2 min-h-9 text-accent"
                                onClick={() => void workbench.selectSession(interactionController.id)}>前往可交互会话</button>}
                          </div>
                        ) : (
                          <div className="mx-auto max-w-chat">
                            {permission.kind === "providerConfiguration" && session ?
                              <ProviderConfigurationCard key={session.id + ":" + permission.id}
                                request={permission} sessionId={session.id} /> :
                              <PermissionCard request={permission}
                                submitting={permissionProgress?.requestId === permission.id && permissionProgress.stage === "submitting"}
                                onAnswer={workbench.answerPermission} />}
                          </div>
                        )}
                      </div>
                    )}
                    {session && durableInput && <>
                      <InputDelivery session={session} />
                      {permission && <p className="shrink-0 px-4 pb-1 text-xs leading-5 text-muted" role="status">
                        输入框里发出去的是追问，不算回答；要回答请用上面的卡片。
                      </p>}
                    </>}
                    {(!permission || durableInput) && (!starting || overviewSurface === "sessions") ? (
                      <Composer
                        layout={starting || permission || permissionProgress ? "inline" : "overlay"}
                        key={composerKey} persistenceKey={composerKey}
                        phase={phase} durableInput={durableInput}
                        fileUploadAllowed={Boolean(workbench.client?.identity?.features?.includes("session.file-upload.v1"))}
                        lastActivityAtMs={session?.lastActivityAtMs ?? null} disabled={sessionReadOnly}
                        disabledReason={historyOnly ? "原执行机制已退役；请 fork 为普通会话后继续。"
                          : importedReadOnly ? "这是只读导入历史：原项目没有提供可恢复会话。" : undefined}
                        agents={agents} preferences={agentPreferences} tags={selectedTags}
                        mediaTags={automaticMediaTags} agentId={agentId}
                        modelId={timeline.modelId ?? session?.modelId ?? draft?.modelId ?? null}
                        modeId={timeline.modeId ?? draft?.modeId ?? null}
                        effortId={ timeline.effortId ?? session?.effortId ?? draft?.effortId ?? null }
                        fast={timeline.fast ?? draft?.fast ?? false}
                        runtimeValues={sessionId ? timeline.runtimeValues : draft?.runtimeValues ?? {}}
                        canScheduleAgentTarget={workbench.client?.identity?.features?.includes("session.next-agent-target.v1")}
                        pendingAgentTarget={session?.pendingAgentTarget}
                        commands={currentAgent?.catalog.commands} restoreDraft={workbench.restoreDraft}
                        insertDraft={workbench.composerDraftInserts.find(insert => insert.sessionId === sessionId) ?? null}
                        forwardDraft={workbench.forwardDraft?.sessionId === sessionId ? workbench.forwardDraft : null}
                        drafts={drafts} previewReview={previewReview}
                        onClearForwardDraft={() => void workbench.setForwardDraft(null)}
                        onSaveDraft={workbench.saveComposerDraft} onRemoveDrafts={workbench.removeSessionDrafts}
                        onConsumePreviewReview={workbench.consumePreviewAnnotations}
                        onUpdateDraft={workbench.updateSessionDraft}
                        speech={speech}
                        onRestoreDraft={workbench.restoredDraft}
                        onInsertDraft={workbench.consumedComposerDraftInsert} onHeightChange={setComposerHeight}
                        minimized={composerMinimized}
                        onExpand={() => setComposerMinimized(false)}
                        onSend={async (text, attachments, videoFiles, files) => {
                          if (!await workbench.send(text, attachments, videoFiles, files)) throw new Error("消息尚未发送");
                        }}
                        onInterrupt={() => void workbench.interrupt()}
                        onPickTarget={workbench.setAgentTarget} />
                    ) : null}
              </>}

              {panel && <div key={kind} className={panelClass}>{panel}</div>}
              {extraTabs.filter(tab => kind === "extra:" + tab.id).map(tab => (
                <div key={tab.id} className="min-h-0 flex-1 overflow-y-auto">{tab.render()}</div>
              ))}
            </section>

            {rightPanel && (
              <aside className="hidden w-[22rem] shrink-0 flex-col border-l border-line bg-surface md:flex lg:w-[26rem]">
                <div className="flex h-9 items-center justify-between gap-2 border-b border-line px-3">
                  <span className="min-w-0 truncate text-xs text-muted">{rightPanel === "changes" ? "变更" : "文件"}</span>
                  {workspace && <WorkspaceAffordance workspace={workspace} />}
                  <button type="button" aria-label="关闭侧栏" className="rounded px-1.5 text-faint hover:bg-raised hover:text-fg"
                    onClick={() => workbench.setRightPanel(null)}>×</button>
                </div>
                <div className="min-h-0 flex-1">{rightPanel === "changes" ? <ChangesPanel /> : <FilesPanel />}</div>
              </aside>
            )}
          </div>
        </main>
      </div>

      <AgentConfigDialog />
      <AgentRequestDialog />
      {workbench.previewFloat &&
        <PreviewFloat source={workbench.previewFloat} host={host} onClose={workbench.closePreviewFloat} />}
    </div>
    </AgentDetailsEnvironment.Provider></MachineConnectionsContext.Provider>
  );
}

const historyNoticeClass = "shrink-0 border-b border-line bg-raised px-3 py-1.5 text-xs text-muted";

function importCoverageLabel(coverage: HistoryCoverage): string {
  if (!coverage.omittedItemCount) return `历史完整（${coverage.retainedItemCount} 条）`;
  const source = coverage.sourceItemCount ?? coverage.retainedItemCount + coverage.omittedItemCount;
  const recovery = {
    genehub: "可在 GeneHub 继续检索",
    external: "需从原项目继续检索",
    nativeOnly: "仅原项目原生会话可找回",
    unavailable: "省略部分不可找回",
  }[coverage.retrieval];
  return `保留 ${coverage.retainedItemCount}/${source} 条，省略 ${coverage.omittedItemCount} 条 · ${recovery}`;
}

function FirstRun({ host, endpoint, onOpenAgentConfig }: { host: Host; endpoint: Endpoint; onOpenAgentConfig(): void }) {
  const { activeWorkspaceId, newSession, connection, client, notice } = useWorkbench();
  const workspaces = useWorkspaces();
  const agents = useAgents();
  const workspace = workspaces.find(entry => entry.id === activeWorkspaceId) ?? workspaces[0];
  const preferences = normalizeAgentPreferences(useAgentPreferences(), agents);
  const tags = preferences.selectedTags ?? ["Flash"];
  const route = resolveTagRoute(preferences, tags, agents);

  // Wait for transport before showing a missing-workspace prompt.
  if (connection !== "ready") {
    // Surface authentication and compatibility errors from the handshake.
    const refused = connection === "closed" ? client?.failure ?? (notice ? { code: /身份验证|重新配对/.test(notice) ? "unauthorized" : "", message: notice } : null) : null;
    const closed = connection === "closed";
    const detail = refused?.message ?? (closed
      ? "确认地址里的端口能从你这边通到 daemon，或者改用和页面同一个端口的代理地址。"
      : "连上之后会直接进到一个会话。");
    return (
      <Splash title={closed ? "连不上这台机器。" : "正在连这台机器…"} detail={detail}>
        {refused?.code === "unauthorized" &&
          <p className="text-xs text-faint">这台机器可能已经把这个设备撤销了。到「设备」页把它忘掉，再重新配对一次。</p>}
      </Splash>
    );
  }

  if (!workspace) return (
    <Splash title="先打开一个项目。" detail="为项目选择一个文件夹或 .code-workspace，执行引擎将在这些目录中工作。">
      <OpenProject host={host} endpoint={endpoint} />
    </Splash>
  );
  if (!agents.some(canStartAgent)) return (
    <Splash title="还没有可用的模型。" detail="添加一个模型 provider，或者登录一个 Agent；密钥和账号只保存在这台机器上。">
      <button type="button" className="rounded-md bg-accent px-3 py-1.5 text-xs text-white"
        onClick={onOpenAgentConfig}>去配置</button>
    </Splash>
  );

  return (
    <Splash>
      <p className="flex items-center gap-1.5 text-sm">
        <WorkspaceIcon workspace={workspace} />
        <span>{workspace.name} 已就绪。</span>
      </p>
      <p className="mb-3 text-xs text-muted">{route ? "开一个会话，直接说你想做什么。" : "当前标签没有匹配项；进入会话后可编辑这台机器的模型与 Agent。"}</p>
      <button
        type="button"
        className="min-h-11 rounded-xl bg-accent px-4 text-sm text-white md:min-h-0 md:rounded-md md:px-3 md:py-1.5 md:text-xs"
        onClick={() => newSession(workspace.id, null, { tags })} >
        {route ? "新建会话" : "配置 Agent 并新建会话"}
      </button>
    </Splash>
  );
}

function Splash({ children, title, detail }: { children: React.ReactNode; title?: string; detail?: string }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-1 p-6 text-center">
      {title && <p className="text-sm">{title}</p>}
      {detail && <p className="mb-3 text-xs text-muted">{detail}</p>}
      {children}
    </div>
  );
}

function DaemonTrouble({ host }: { host: Host }) {
  const [why, setWhy] = useState<string | null>(null);
  const [retrying, setRetrying] = useState(false);

  useEffect(() => { void host.problem?.().then(setWhy); }, [host]);

  const actionClass = "rounded-md border border-line px-3 py-1.5 text-xs text-fg hover:border-accent";
  const retry = () => {
    setRetrying(true);
    void host.retry?.().then(() => host.problem?.().then(setWhy)).finally(() => setRetrying(false));
  };
  return (
    <Splash>
      <p>本机的 daemon 没有起来。</p>
      {why && <p className="max-w-lg text-xs text-muted [overflow-wrap:anywhere]">{why}</p>}
      <div className="mt-2 flex gap-2">
        {host.retry && <button type="button" disabled={retrying} className={actionClass + " disabled:opacity-50"}
          onClick={retry}>{retrying ? "正在重启…" : "重试"}</button>}
        {host.openLogs &&
          <button type="button" onClick={() => host.openLogs?.()} className={actionClass}>打开日志目录</button>}
      </div>
      <p className="pt-2 text-xs text-faint">重启这个 App 也可以。一直是这样的话，日志目录里的 shell.log 与 daemon.log 说得出原因。</p>
    </Splash>
  );
}
