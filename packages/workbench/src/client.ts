/**
 * Canonical product Client entry for browsers, Desktop, and Node.
 *
 * This subpath must not load workbench UI, React, or theme bootstrap.
 * Workbench code and testctl both consume this same implementation.
 */
export {
  Client,
  ClientQueueFullError,
  ClientRequestTimeoutError,
  ClientRequestTooLargeError,
  ConnectionOutcomeUnknownError,
  MAX_RPC_BODY_BYTES,
  WEB_PROTOCOL_VERSION,
  ProtocolError_,
  readBlobs,
  waitForReady,
  exportFork,
} from "./protocol/client";
export type {
  ActionArgs,
  ClientDiagnosticDetail,
  ClientDiagnosticEvent,
  ClientDiagnosticKind,
  ClientOptions,
  CloseReason,
  ConnectionState,
  HostedChannelCredential,
  InviteChannelCredential,
  LocalServerProof,
  ProtocolDial,
  RtcState,
  TimelineStreamRequest,
  TimelineUpdate,
  WebSocketLike,
} from "./protocol/client";
export type { DataStream } from "./dataplane";

export { ServicePreviewClient } from "./preview/serviceClient";

export { MachineSummaryDirectory, readWorkspaceHistory } from "./workspace/directory";
export type { SummarySource, SummaryState, MachineSummary, SummaryDirectory } from "./workspace/directory";

export type { Endpoint, Target } from "./protocol/target";

export { MachineConnections, machineRefs } from "./protocol/machine-connections";
export type { MachineRef, MachineLease, MachineSource, MachineConnectionOptions } from "./protocol/machine-connections";

export { clearDirectoryCaches } from "./protocol/scope-cache";
export { applySyncPart, confirmSyncBase, decodeSyncBatch, readPages } from "./protocol/sync";

export { fileTreeFromSync, gitStatusFromSync } from "./protocol/sync";

export { openTerminal } from "./terminal/stream";

export { AssetPreviewError_, fetchPreview } from "./protocol/asset-preview";
export type { AssetPreviewResult, AssetPreviewTransferStats, AssetPreviewTransport } from "./protocol/asset-preview";
