import {
  defineE2e as defineE2eBase,
  defineJourney as defineJourneyBase,
  defineSpecialty as defineSpecialtyBase,
  type DefineInput,
} from "../infrastructure/public.ts";
import type { CaseContext } from "./context.ts";

export {
  genetEnv,
  locateGenet,
  locateWasm,
  parseJson,
  runGenet,
  runGenetAsync,
  tryLocateAgent,
  tryLocateAgentComponent,
  tryLocateDaemonComponent,
  tryLocateGuestProbe,
  tryLocateHost,
  tryLocateWasm,
  procCmdline,
  procEnviron,
  processesMatching,
  agentHostProcesses,
} from "./drivers/cli.ts";

export { cliEnvelope, localGenetCli, type CliEnvelope, type GenetCliResult } from "./drivers/genet-cli.ts";
export {
  CURSOR_INSTALL_URL,
  cursorInstall,
  cursorScriptState,
  installCursorAsUser,
  isolateFromHostCursor,
  type CursorInstall,
} from "./builders/cursor-cli.ts";
export type { CaseContext } from "./context.ts";
export { openBrowser, openWorkbenchPage } from "./drivers/browser.ts";
export { assertions } from "./assertions/index.ts";
export { BUILTIN_AGENT_ATTEMPTS, startMockLlm } from "../infrastructure/public.ts";
export { act, configureRelay, fetchPreview, openTerminal, connectProductClient, exportFork, forkSession, readAllSessions, readBlob, readTrunk, unsafeFileWrite, writeArtifactChunk, writeWorkspaceFile } from "./drivers/client.ts";
export { openWorkspacePeer } from "./drivers/workspace-peer.ts";
export type { ClientDiagnosticEvent } from "@genehub/workbench/client";
export { createLatencyInjector, type LatencyInjector, type LatencyStats } from "./drivers/latency.ts";
export {
  measureTcpTransfer,
  startShapedTcpProxy,
  startTcpPayloadServer,
  type NetworkLinkProfile,
  type ShapedTcpProxy,
  type ShapedTcpProxyStats,
  type TcpPayloadServer,
  type TcpTransferSample,
} from "./drivers/network-link.ts";
export { daemonEndpoint, waitForDaemonEndpoint, type DaemonEndpoint, type DaemonHandle } from "./drivers/daemon.ts";
export { observeFileOpens } from "./drivers/file-opens.ts";
export { startRelay, type RelayHandle } from "./drivers/relay.ts";
export { startHub, enrollCatalogSource, type HubBrowser, type HubHandle } from "./drivers/hub.ts";
export { data } from "./builders/index.ts";
export { compareQueueTails } from "./queue.ts";
export { qualificationReasons } from "../policies/gates.ts";
export { BlockedError, UnstableError, parseSummaryLanguage, renderRunSummary } from "../infrastructure/public.ts";
export { createLease, releaseLease } from "../infrastructure/public.ts";
export type { RunManifest, UnitResult } from "../infrastructure/public.ts";

function callerFile(): string {
  const stack = new Error().stack ?? "";
  const lines = stack.split("\n").slice(2);
  for (const line of lines) {
    const match = line.match(/at (?:file:\/\/)?(\/[^:]+)/) ?? line.match(/\((\/[^:]+)/);
    const file = match?.[1];
    if (file && !file.includes("/framework/public.ts")) return file;
  }
  return "unknown";
}

export function defineJourney(input: DefineInput, run: (ctx: CaseContext) => Promise<void>): void {
  defineJourneyBase(input, (ctx) => run(ctx as CaseContext), callerFile());
}

export function defineSpecialty(input: DefineInput, run: (ctx: CaseContext) => Promise<void>): void {
  defineSpecialtyBase(input, (ctx) => run(ctx as CaseContext), callerFile());
}

export function defineE2e(input: DefineInput, run: (ctx: CaseContext) => Promise<void>): void {
  defineE2eBase(input, (ctx) => run(ctx as CaseContext), callerFile());
}

export { CODEX_NPM_PACKAGE, codexNpmPrefix, pointCodexAtMockLlm, registerScriptedCodex } from "./builders/codex.ts";
export {
  hostNode,
  installNodeLikeNvm,
  leaseProcesses,
  NODE_CLIS,
  requireHttpsReachable,
  requireNpmPackage,
  withoutNodeOrAgentClis,
  type HostNode,
  type LeaseProcess,
} from "./builders/agent-cli-install.ts";

export { allocatePort } from "../infrastructure/public.ts";
export { openPreviewBrowser } from './drivers/preview-browser.ts';
export { startFaultLink } from "./drivers/fault-link.ts";
export { collectShellResult } from "./flows/main/index.ts";
export { startSharedBottleneck } from "./drivers/shared-bottleneck.ts";
export { runBoundRemoteCli } from "./drivers/remote-shell.ts";
export { openMultichannelBrowser } from "./drivers/multichannel-browser.ts";

export { repoIdentity } from "../infrastructure/public.ts";
export { trackResources } from "../infrastructure/public.ts";
export { redactText, redactValue, watchInputs } from "../infrastructure/public.ts";

export { waitForExit, collectOutput } from "../infrastructure/public.ts";

export { runNodeUnit } from "../infrastructure/public.ts";
export {
  breakScriptAgentManifest,
  cachedScriptAgentRuntime,
  HOST_AGENT_CLIS,
  hideHostAgentClis,
  installScriptAgent,
  keepScriptAgentRuntimeUnseeded,
  pathWithout,
  pinnedScriptAgentRuntime,
  readControlledAgentJournal,
  readScriptAgentJournal,
  registerControlledAgent,
  scriptAgentRuntimeIdentity,
  seedScriptAgentRuntime,
  writeScriptAgentControl,
  type PinnedScriptAgentRuntime,
  type ScriptAgentControl,
  type ScriptAgentHandle,
  type ScriptAgentJournalEntry,
  type SeededScriptAgentRuntime,
} from "./builders/script-agent.ts";

export { createScheduler, defaultBudget, claimNext, completeUnit, hasClaimable } from "../infrastructure/public.ts";

export { selectForGate } from "../policies/gates.ts";

export { recoverAbandonedLeases, registerLeaseWorker } from "../infrastructure/public.ts";

export { openProviderSession } from "./flows/branches/provider.ts";
export { openTeam } from "./flows/branches/team.ts";

export { openCapturePreview, captureSocket } from "./drivers/capture.ts";
