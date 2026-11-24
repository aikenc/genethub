import type { Call, NativeAction, Reply, Request } from "@genehub/proto";
import routes from "@genehub/proto/sync-registry" with { type: "json" };

export const WEB_PROTOCOL_VERSION = routes.webProtocol;
export const CALL_METHOD = "call";
export type CallRequest = Request | NativeAction;
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

export class UnsupportedBusinessProtocolError extends Error {
  constructor(public readonly requested: number, public readonly latest: number) {
    super(`当前网页使用业务协议 v${latest}，daemon 使用 v${requested}。请将网页与 daemon 更新到相同版本。`);
    this.name = "UnsupportedBusinessProtocolError";
  }
}

export function requireProtocolVersion(requested: number): void {
  if (requested !== WEB_PROTOCOL_VERSION) {
    throw new UnsupportedBusinessProtocolError(requested, WEB_PROTOCOL_VERSION);
  }
}

export function encodeCall(request: CallRequest): Uint8Array {
  return encoder.encode(JSON.stringify(actionCall(request.type, "payload" in request ? request.payload : undefined)));
}

export type CallReply = Reply | { type: "action"; data: unknown };

export function decodeReply(bytes: Uint8Array): CallReply {
  return JSON.parse(decoder.decode(bytes)) as CallReply;
}

const { subjects, guards, receipts } = routes.call;
const conditional = new Set(guards);

function idField(name: string): string | undefined {
  return Object.hasOwn(receipts, name) ? (receipts as Record<string, string>)[name] : undefined;
}

function objectArgs(args: unknown): args is Record<string, unknown> {
  return typeof args === "object" && args !== null && !Array.isArray(args);
}

export function actionCall(name: string, input: unknown): Call {
  const call: Call = { key: "machine", name, args: input };
  if (!objectArgs(input)) return call;
  const subject = subjects.find(([field]) => field !== undefined && typeof input[field] === "string");
  if (subject) call.key = JSON.stringify([subject[1], input[subject[0]!]]);
  const guard = conditional.has(name);
  const id = idField(name);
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
export function callRequest(call: Call): CallRequest {
  const args = call.args;
  if (objectArgs(args)) {
    const guard = conditional.has(call.name) && call.ifToken !== undefined ? { expectedRevision: call.ifToken } : {};
    const id = idField(call.name);
    return { type: call.name, payload: { ...args, ...guard, ...(id && call.opId !== undefined ? { [id]: call.opId } : {}) } } as CallRequest;
  }
  return { type: call.name, ...(args !== undefined ? { payload: args } : {}) } as CallRequest;
}
