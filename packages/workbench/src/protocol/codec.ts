import type { Reply, Request, ServerFrame } from "@genehub/proto";

export const WEB_PROTOCOL_VERSION = 5;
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
    encodeRequest: request => encoder.encode(JSON.stringify(request)),
    decodeReply: bytes => JSON.parse(decoder.decode(bytes)) as Reply,
    decodeServerFrame: bytes => JSON.parse(decoder.decode(bytes)) as ServerFrame,
  };
}
