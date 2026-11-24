/**
 * Canonical product Client entry for browsers, Desktop, and Node.
 *
 * This subpath must not load workbench UI, React, or theme bootstrap.
 * Workbench code and testctl both consume this same implementation.
 */
export {
  AssetPreviewError_,
  Client,
  ClientQueueFullError,
  ClientRequestTimeoutError,
  ClientRequestTooLargeError,
  ConnectionOutcomeUnknownError,
  MAX_RPC_BODY_BYTES,
  WEB_PROTOCOL_VERSION,
  ProtocolError_,
} from "./protocol/client";
export type {
  AssetPreviewResult,
  AssetPreviewTransferStats,
  AssetPreviewTransport,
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
  WebSocketLike,
} from "./protocol/client";
export type { DataStream } from "./dataplane";

export { ServicePreviewClient } from "./preview/serviceClient";

export { MachineSummaryDirectory } from "./protocol/summary-directory";
export type { DirectoryBatch } from "./protocol/sync-views";
export type { SummarySource, SummaryState, MachineSummary, SummaryDirectory } from "./protocol/summary-directory";

export type { Endpoint, Target } from "./protocol/target";

export { MachineConnections, machineRefs } from "./protocol/machine-connections";
export type { MachineRef, MachineLease, MachineSource, MachineConnectionOptions } from "./protocol/machine-connections";

export { readActivitySessions } from "./protocol/session-pages";

export { clearDirectoryCaches } from "./protocol/summary-directory-cache";

export { fileTreeFromSync, gitStatusFromSync } from "./protocol/sync-views";
