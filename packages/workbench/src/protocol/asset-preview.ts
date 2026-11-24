import type { AssetPreviewError, AssetPreviewMetadata, AssetPreviewRepresentation } from "@genehub/proto";

import { DataPlaneError } from "../dataplane/endpoint";
import { collectBodyExact } from "../dataplane/exchange";
import { DataReset } from "../dataplane/frame";
import {
  asRecord, ClientRequestTimeoutError, diagnosticId, errorName, withTimeout,
  type Client, type StreamObservation,
} from "./client";

const MAX_PREVIEW_BYTES = 64 * 1024 * 1024;
const PREVIEW_TIMEOUT_MS = 60_000;

export interface AssetPreviewResult {
  metadata: AssetPreviewMetadata;
  bytes: Uint8Array;
  transfer: AssetPreviewTransferStats;
}

export type AssetPreviewTransport = "websocket" | "fabric" | "rtc";

/** User-facing measurements for the entry file of one Preview request. */
export interface AssetPreviewTransferStats {
  transport: AssetPreviewTransport;
  responseBytes: number;
  /** Request start through exact body completion: the user's total wait. */
  elapsedMs: number;
  /** Request start through the first non-empty DATA chunk; null for an empty body. */
  firstByteMs: number | null;
  /** Response-head acceptance through exact body completion. */
  transferMs: number;
  /** Body bytes divided by transferMs; null when the clock cannot resolve it. */
  averageBytesPerSecond: number | null;
  chunkCount: number;
  largestChunkBytes: number;
}

export class AssetPreviewError_ extends Error {
  constructor(
    public readonly detail: AssetPreviewError,
    public readonly status: number,
    public readonly sourceBytes?: number,
  ) {
    super(previewErrorMessage(detail, sourceBytes));
    this.name = "AssetPreviewError";
  }
}

/** Read one exact, bounded Preview body from the authenticated source. */
export async function fetchPreview(
  client: Client, workspaceHandle: string, path: string,
  representation: AssetPreviewRepresentation = "original", signal?: AbortSignal,
): Promise<AssetPreviewResult> {
  const cancelled = () => new DOMException("Preview cancelled", "AbortError");
  if (signal?.aborted) throw cancelled();
  const supports = (feature: string) => client.identity?.features?.includes(feature);
  if (representation !== "original" && !supports("asset.preview.image.v1")) {
    throw new DataPlaneError("当前设备不支持图片缩略图预览");
  }
  const absolute = isMachinePath(path);
  if (absolute && !supports("asset.preview.machine-file.v1")) {
    throw new DataPlaneError("当前设备尚不支持机器绝对路径预览，请更新源设备或使用原项目链接");
  }
  await client.prepareDataChannel();
  const requestId = diagnosticId("preview");
  let observation!: StreamObservation;
  const stream = client.stream({
    method: "asset.preview",
    metadata: {
      source: absolute ? { kind: "machineFile", absolutePath: path } : { kind: "workspaceFile", workspaceHandle, path },
      ...(representation !== "original" ? { representation } : {}),
      diagnosticId: requestId,
    },
    bodyLength: 0,
  }, "bulk", source => { observation = source; });
  const { now, transport, report } = observation;
  const started = now(), context = { operation: "asset.preview", requestId, transport, path };
  report({ ...context, phase: "start" });
  const cancel = () => stream.reset(DataReset.Cancelled);
  signal?.addEventListener("abort", cancel, { once: true });
  if (signal?.aborted) cancel();

  try {
    const head = await withTimeout(stream.finish().then(() => stream.responseHead), PREVIEW_TIMEOUT_MS,
      "asset preview response head timed out", () => stream.reset(DataReset.Timeout));
    if (head.status !== 200) {
      const metadata = asRecord(head.metadata);
      throw new AssetPreviewError_(previewError(metadata.error), head.status,
        typeof metadata.sourceBytes === "number" ? metadata.sourceBytes : undefined);
    }
    const length = head.bodyLength;
    if (typeof length !== "number" || !Number.isSafeInteger(length) || length < 0 || length > MAX_PREVIEW_BYTES) {
      stream.reset(DataReset.TooLarge);
      throw new AssetPreviewError_("tooLarge", 413, length);
    }
    const metadata = previewMetadata(head.metadata);
    if (representation !== "original" &&
        (metadata.kind !== "image" || metadata.representation !== representation ||
         !metadata.width || !metadata.height ||
         Math.max(metadata.width, metadata.height) > (representation === "image-128" ? 128 : 1024) ||
         length > 12 * 1024 * 1024)) {
      stream.reset(DataReset.ProtocolViolation);
      throw new DataPlaneError("the daemon did not return the requested image representation");
    }
    const bodyStarted = now();
    let firstByteMs: number | null = null, chunkCount = 0, largestChunkBytes = 0;
    const measuredBody = (async function* () {
      for await (const chunk of stream.body()) {
        if (chunk.byteLength > 0) firstByteMs ??= Math.max(0, now() - started);
        chunkCount++;
        largestChunkBytes = Math.max(largestChunkBytes, chunk.byteLength);
        yield chunk;
      }
    })();
    const bytes = await collectBodyExact(measuredBody, length, MAX_PREVIEW_BYTES, {
      stallTimeoutMs: PREVIEW_TIMEOUT_MS,
      onStall: () => stream.reset(DataReset.Timeout),
      stallError: () => new ClientRequestTimeoutError("asset preview stalled"),
    });
    if (representation === "original" && metadata.sourceBytes !== bytes.byteLength) {
      throw new DataPlaneError("the preview body does not match its exact metadata");
    }
    const elapsedMs = Math.max(0, now() - started), transferMs = Math.max(0, now() - bodyStarted);
    const averageBytesPerSecond = bytes.byteLength > 0 && transferMs > 0 ? (bytes.byteLength * 1000) / transferMs : null;
    const responseBytes = bytes.byteLength;
    report({
      ...context, phase: "finish", outcome: "ok", durationMs: Math.round(elapsedMs), responseBytes, firstByteMs,
      transferMs: Math.round(transferMs),
      averageBytesPerSecond: averageBytesPerSecond === null ? null : Math.round(averageBytesPerSecond),
      chunks: chunkCount, largestChunkBytes,
    });
    return {
      metadata, bytes,
      transfer: { transport, responseBytes, elapsedMs, firstByteMs, transferMs, averageBytesPerSecond, chunkCount, largestChunkBytes },
    };
  } catch (error) {
    const failure = signal?.aborted ? cancelled() : error;
    const outcome = failure instanceof AssetPreviewError_ ? `preview.${failure.detail}` : errorName(failure);
    report({ ...context, phase: "finish", outcome, durationMs: Math.round(now() - started) });
    throw failure;
  } finally {
    signal?.removeEventListener("abort", cancel);
  }
}

function previewError(value: unknown): AssetPreviewError {
  return value === "notFound" ||
    value === "forbidden" ||
    value === "unsupported" ||
    value === "tooLarge" ||
    value === "sourceChanged" ||
    value === "busy"
    ? value
    : "sourceChanged";
}

function previewMetadata(value: unknown): AssetPreviewMetadata {
  const metadata = asRecord(value);
  if (
    (metadata.kind !== "image" &&
      metadata.kind !== "markdown" &&
      metadata.kind !== "text" &&
      metadata.kind !== "html" &&
      metadata.kind !== "video" &&
      metadata.kind !== "wasm" &&
      metadata.kind !== "binary") ||
    typeof metadata.mediaType !== "string" ||
    typeof metadata.sourceBytes !== "number" ||
    !Number.isSafeInteger(metadata.sourceBytes) ||
    metadata.sourceBytes < 0 ||
    metadata.sourceBytes > MAX_PREVIEW_BYTES ||
    typeof metadata.version !== "string" ||
    !/^[0-9a-f]{32}$/.test(metadata.version) ||
    !previewMediaMatches(metadata.kind, metadata.mediaType)
  ) {
    throw new DataPlaneError("the daemon returned invalid preview metadata");
  }
  return metadata as unknown as AssetPreviewMetadata;
}

function previewMediaMatches(kind: unknown, mediaType: unknown): boolean {
  if (typeof mediaType !== "string") return false;
  switch (kind) {
    case "image":
      return ["image/png", "image/jpeg", "image/gif", "image/webp"].includes(mediaType);
    case "markdown":
      return mediaType === "text/markdown";
    case "text":
      return mediaType === "text/plain";
    case "html":
      return mediaType === "text/html";
    case "video":
      return mediaType === "video/mp4" || mediaType === "video/webm";
    case "wasm":
      return mediaType === "application/wasm";
    case "binary":
      return mediaType === "application/octet-stream";
    default:
      return false;
  }
}

function previewErrorMessage(error: AssetPreviewError, sourceBytes?: number): string {
  switch (error) {
    case "notFound":
      return "找不到这个文件";
    case "forbidden":
      return "当前连接的可访问目录或分享授权不包含这个文件";
    case "unsupported":
      return "这种文件暂不支持预览";
    case "tooLarge":
      return `文件超过 64 MiB，暂不支持预览${sourceBytes ? `（${sourceBytes} bytes）` : ""}`;
    case "sourceChanged":
      return "读取时文件发生了变化，请重试";
    case "busy":
      return "图片处理繁忙，请稍后重试";
  }
}

function isMachinePath(path: string): boolean { return path.startsWith("/") || /^[A-Za-z]:[\\/]/.test(path); }
