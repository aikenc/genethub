import type { Call, Reply, Request, ServerFrame } from "@genehub/proto";

export const WEB_PROTOCOL_VERSION = 6;
export const CALL_METHOD = "call";
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

export interface ProtocolCodec {
  readonly version: number;
  encodeRequest(request: Request): Uint8Array;
  decodeReply(bytes: Uint8Array): Reply;
  decodeServerFrame(bytes: Uint8Array): ServerFrame;
}

export class UnsupportedBusinessProtocolError extends Error {
  constructor(public readonly requested: number, public readonly latest: number) {
    super(`当前网页使用业务协议 v${latest}，daemon 使用 v${requested}。请将网页与 daemon 更新到相同版本。`);
    this.name = "UnsupportedBusinessProtocolError";
  }
}

export function protocolCodec(requested: number): ProtocolCodec {
  if (requested !== WEB_PROTOCOL_VERSION) {
    throw new UnsupportedBusinessProtocolError(requested, WEB_PROTOCOL_VERSION);
  }
  return {
    version: requested,
    encodeRequest: request => encoder.encode(JSON.stringify(requestCall(request))),
    decodeReply: bytes => JSON.parse(decoder.decode(bytes)) as Reply,
    decodeServerFrame: bytes => JSON.parse(decoder.decode(bytes)) as ServerFrame,
  };
}

const subjects = [
  ["sessionId", "session"], ["workspaceId", "workspace"], ["agentId", "agent"],
  ["deviceId", "device"], ["ptyId", "pty"],
] as const;

const conditional = new Set<string>([
  "agentSpace.configure", "agentSpace.changePlan", "fileAccess.configure",
  "session.previewAnnotations.upsert", "session.previewAnnotations.remove",
]);

function idField(name: string): string | undefined {
  if (name === "session.send") return "messageId";
  if (name === "agentSpace.configure") return "actionId";
  return undefined;
}

function objectArgs(args: unknown): args is Record<string, unknown> {
  return typeof args === "object" && args !== null && !Array.isArray(args);
}

function requestCall(request: Request): Call {
  const input: unknown = "payload" in request ? request.payload : undefined;
  const subject = objectArgs(input) ? subjects.find(([field]) => typeof input[field] === "string") : undefined;
  const call: Call = {
    key: subject && objectArgs(input) ? JSON.stringify([subject[1], input[subject[0]]]) : "machine",
    name: request.type,
    args: input,
  };
  if (!objectArgs(input)) return call;
  const guard = conditional.has(request.type);
  const id = idField(request.type);
  if (!guard && !id) return call;

  const args = { ...input };
  if (guard) {
    call.ifToken = args.expectedRevision;
    delete args.expectedRevision;
  }
  if (id) {
    call.opId = args[id] as string | undefined;
    delete args[id];
  }
  call.args = args;
  return call;
}

/** Decodes the same bounded operation fields in the in-memory test endpoint. */
export function callRequest(call: Call): Request {
  const args = call.args;
  if (objectArgs(args)) {
    const guard = conditional.has(call.name) && call.ifToken !== undefined ? { expectedRevision: call.ifToken } : {};
    const id = idField(call.name);
    return { type: call.name, payload: { ...args, ...guard, ...(id && call.opId !== undefined ? { [id]: call.opId } : {}) } } as Request;
  }
  return { type: call.name, ...(args !== undefined ? { payload: args } : {}) } as Request;
}
