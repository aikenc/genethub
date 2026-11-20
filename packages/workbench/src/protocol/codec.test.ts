import { describe, expect, it } from "vitest";

import { WEB_PROTOCOL_VERSION, UnsupportedBusinessProtocolError, protocolCodec } from "./codec";

describe("WebProtocol", () => {
  it("encodes and decodes the current protocol", () => {
    const codec = protocolCodec(WEB_PROTOCOL_VERSION);
    expect(new TextDecoder().decode(codec.encodeRequest({ type: "connection.identity" })))
      .toBe('{"key":"machine","name":"connection.identity"}');
    expect(codec.decodeReply(new TextEncoder().encode('{"type":"ack"}'))).toEqual({ type: "ack" });
  });

  it("moves conditional tokens and durable send IDs into the call envelope", () => {
    const codec = protocolCodec(WEB_PROTOCOL_VERSION);
    const call = (request: Parameters<typeof codec.encodeRequest>[0]) =>
      JSON.parse(new TextDecoder().decode(codec.encodeRequest(request)));

    expect(call({
      type: "fileAccess.configure",
      payload: { expectedRevision: "r1", additionalDirectories: ["/data"] },
    })).toEqual({
      key: "machine", name: "fileAccess.configure", ifToken: "r1", args: { additionalDirectories: ["/data"] },
    });
    expect(call({
      type: "session.send",
      payload: { sessionId: "s_1", messageId: "m_1", text: "hello", attachments: [], artifactPreviewBaseUrl: null, continuesRound: null },
    })).toEqual({
      key: '["session","s_1"]', name: "session.send", opId: "m_1", args: { sessionId: "s_1", text: "hello", attachments: [], artifactPreviewBaseUrl: null, continuesRound: null },
    });
  });

  it("uses the same durable identifier field for both forms of Session creation", () => {
    const codec = protocolCodec(WEB_PROTOCOL_VERSION);
    for (const request of [
      { type: "session.create" as const, payload: { creationId: "once", workspaceId: "w", agentId: "a", modelId: null, modeId: null, title: null, cwd: null } },
      { type: "session.createRouted" as const, payload: { creationId: "once", workspaceId: "w", tags: ["code"], mediaTags: [], title: null, cwd: null } },
    ]) {
      const call = JSON.parse(new TextDecoder().decode(codec.encodeRequest(request)));
      expect(call).toMatchObject({ key: '["workspace","w"]', name: request.type, opId: "once" });
      expect(call.args).not.toHaveProperty("creationId");
    }
  });

  it("requires the same protocol generation", () => {
    expect(() => protocolCodec(WEB_PROTOCOL_VERSION - 1)).toThrow(UnsupportedBusinessProtocolError);
    expect(() => protocolCodec(WEB_PROTOCOL_VERSION + 1)).toThrow(UnsupportedBusinessProtocolError);
  });
});
