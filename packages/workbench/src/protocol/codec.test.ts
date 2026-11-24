import { describe, expect, it } from "vitest";

import { WEB_PROTOCOL_VERSION, UnsupportedBusinessProtocolError, decodeReply, encodeCall, requireProtocolVersion } from "./codec";

describe("WebProtocol", () => {
  it("encodes and decodes the current protocol", () => {
    expect(new TextDecoder().decode(encodeCall({ type: "agent.refresh", payload: null })))
      .toBe('{"key":"machine","name":"agent.refresh","args":null}');
    expect(decodeReply(new TextEncoder().encode('{"type":"action","data":null}'))).toEqual({ type: "action", data: null });
  });

  it("moves conditional tokens and durable send IDs into the call envelope", () => {
    const call = (request: Parameters<typeof encodeCall>[0]) =>
      JSON.parse(new TextDecoder().decode(encodeCall(request)));

    expect(call({
      type: "fileAccess.configure",
      payload: { expectedRevision: "r1", additionalDirectories: ["/data"] },
    })).toEqual({
      key: "machine", name: "fileAccess.configure", ifToken: "r1", args: { additionalDirectories: ["/data"] },
    });
    expect(call({
      type: "session.send",
      payload: { sessionId: "s_1", messageId: "m_1", text: "hello", attachments: [] },
    })).toEqual({
      key: '["session","s_1"]', name: "session.send", opId: "m_1", args: { sessionId: "s_1", text: "hello", attachments: [] },
    });
  });

  it("uses the same durable identifier field for both forms of Session creation", () => {
    for (const request of [
      { type: "session.create" as const, payload: { creationId: "once", workspaceId: "w", agentId: "a", modelId: null, modeId: null, title: null, cwd: null } },
      { type: "session.create" as const, payload: { creationId: "once", workspaceId: "w", tags: ["code"], mediaTags: [], title: null, cwd: null } },
    ]) {
      const call = JSON.parse(new TextDecoder().decode(encodeCall(request)));
      expect(call).toMatchObject({ key: '["workspace","w"]', name: request.type, opId: "once" });
      expect(call.args).not.toHaveProperty("creationId");
    }
  });

  it("requires the same protocol generation", () => {
    expect(() => requireProtocolVersion(WEB_PROTOCOL_VERSION)).not.toThrow();
    expect(() => requireProtocolVersion(WEB_PROTOCOL_VERSION - 1)).toThrow(UnsupportedBusinessProtocolError);
    expect(() => requireProtocolVersion(WEB_PROTOCOL_VERSION + 1)).toThrow(UnsupportedBusinessProtocolError);
  });
});
