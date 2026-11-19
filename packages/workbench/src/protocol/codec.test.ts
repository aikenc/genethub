import { describe, expect, it } from "vitest";

import { WEB_PROTOCOL_VERSION, UnsupportedBusinessProtocolError, protocolCodec } from "./codec";

describe("WebProtocol", () => {
  it("encodes and decodes the current protocol", () => {
    const codec = protocolCodec(WEB_PROTOCOL_VERSION);
    expect(new TextDecoder().decode(codec.encodeRequest({ type: "connection.identity" })))
      .toBe('{"type":"connection.identity"}');
    expect(codec.decodeReply(new TextEncoder().encode('{"type":"ack"}'))).toEqual({ type: "ack" });
  });

  it("requires the same protocol generation", () => {
    expect(() => protocolCodec(WEB_PROTOCOL_VERSION - 1)).toThrow(UnsupportedBusinessProtocolError);
    expect(() => protocolCodec(WEB_PROTOCOL_VERSION + 1)).toThrow(UnsupportedBusinessProtocolError);
  });
});
