import type { SessionArtifactBundle, SessionArtifactChunk, SessionArtifactFile, SessionArtifactUpload } from "@genehub/proto";

import { ConnectionOutcomeUnknownError, type Client } from "../protocol/client";
import type { RuntimeArtifactSubmission } from "./PreviewRuntimeControls";

export type ArtifactUploadProgress = {
  uploadedBytes: number;
  totalBytes: number;
  fileName: string;
};

type UploadChunk = Omit<SessionArtifactChunk, "sessionId">;
type ArtifactDestination<Bytes> = {
  begin(files: SessionArtifactFile[], metadata: RuntimeArtifactSubmission["metadata"]): Promise<SessionArtifactUpload>;
  encode(chunk: Blob): Promise<Bytes>;
  append(chunk: UploadChunk, bytes: Bytes): Promise<unknown>;
  finish(uploadId: string): Promise<SessionArtifactBundle>;
  abort(uploadId: string): Promise<unknown>;
};

/** The shared upload lifecycle, with transport-specific chunk encoding. */
export async function uploadArtifact<Bytes>(
  artifact: RuntimeArtifactSubmission,
  destination: ArtifactDestination<Bytes>,
  onProgress?: (progress: ArtifactUploadProgress) => void,
): Promise<SessionArtifactBundle> {
  const declared = artifact.files.map(({ name, mime, blob }) => ({ name, mime, bytes: blob.size }));
  const totalBytes = declared.reduce((total, file) => total + file.bytes, 0);
  const { uploadId, maxChunkBytes } = await destination.begin(declared, artifact.metadata);
  const chunkBytes = Math.min(maxChunkBytes, 512 * 1024);
  let uploadedBytes = 0;
  try {
    if (!Number.isSafeInteger(chunkBytes) || chunkBytes <= 0) throw new Error("设备返回无效分块大小");
    for (const [fileIndex, { name, blob }] of artifact.files.entries()) {
      for (let offset = 0; offset < blob.size; offset += chunkBytes) {
        const chunk = blob.slice(offset, offset + chunkBytes);
        const bytes = await destination.encode(chunk);
        await retryUnknownOutcome(() => destination.append({ uploadId, fileIndex, offset }, bytes));
        uploadedBytes += chunk.size;
        onProgress?.({ uploadedBytes, totalBytes, fileName: name });
      }
    }
    return await retryUnknownOutcome(() => destination.finish(uploadId));
  } catch (error) {
    await destination.abort(uploadId).catch(() => {});
    throw error;
  }
}

/** Stream binary chunks directly to the session's daemon. */
export function uploadSessionArtifact(
  client: Client, sessionId: string, artifact: RuntimeArtifactSubmission,
  onProgress?: (progress: ArtifactUploadProgress) => void,
): Promise<SessionArtifactBundle> {
  return uploadArtifact(artifact, {
    async begin(files, metadata) {
      const upload = await client.act("session.artifact.begin", { sessionId, files, metadata });
      if (!upload?.uploadId) throw new Error("daemon 未返回运行产物上传凭据");
      return { ...upload, maxChunkBytes: Math.max(1, upload.maxChunkBytes) };
    },
    encode: readChunk,
    append: (chunk, body) => client.stream({
      method: "session.artifact.chunk", metadata: { sessionId, ...chunk }, body,
    }),
    async finish(uploadId) {
      const saved = await client.act("session.artifact.finish", { sessionId, uploadId });
      if (!saved?.workspacePath) throw new Error("daemon 未确认运行产物已落盘");
      return saved;
    },
    abort: uploadId => client.act("session.artifact.abort", { sessionId, uploadId }),
  }, onProgress);
}

async function retryUnknownOutcome<T>(operation: () => Promise<T>): Promise<T> {
  try {
    return await operation();
  } catch (error) {
    if (!(error instanceof ConnectionOutcomeUnknownError)) throw error;
    return operation();
  }
}

/** One concise draft line. It is appended to the composer and never auto-sent. */
export function runtimeArtifactDraftLine(workspacePath: string): string {
  return `运行产物Bundle：\`${workspacePath}\``;
}

function readChunk(blob: Blob): Promise<Uint8Array> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(new Uint8Array(reader.result as ArrayBuffer));
    reader.onerror = () => reject(reader.error ?? new Error("读取运行产物分块失败"));
    reader.readAsArrayBuffer(blob);
  });
}
