import type { SessionSnapshot } from "@genehub/proto";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.reconnect-replays-gap",
    title: "Reconnect reads the conversation completed while the client was away",
    oracle: "a new connection recovers each settled message once and follows the next live execution",
    catches: ["lost messages while disconnected", "duplicated history", "new live execution lost after recovery"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 35_000,
    timeoutMs: 100_000,
    surfaces: ["daemon", "agent", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const leaving = await t.flows.main.openSecondClient(opened, "before-gap");
    let returning: typeof leaving | undefined;
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      opened.mock.script({ text: "hello there" }, { text: "following live again" });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const events = await t.flows.main.attachEventLog(opened.client, sessionId);
      await t.flows.main.attachEventLog(leaving, sessionId);
      leaving.close();
      await t.flows.main.sendPrompt(opened.client, sessionId, "Say hello.");
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnCompleted"), 45_000);

      returning = await t.flows.main.openSecondClient(opened, "after-gap");
      const history = await returning.readScope<SessionSnapshot>("session.history", { sessionId });
      const user = history.items.filter((item) => item.type === "userMessage" && item.text === "Say hello.");
      const assistant = history.items.filter((item) => item.type === "assistantMessage" && item.text === "hello there");
      t.assertions.assert(user.length === 1 && assistant.length === 1, "the settled exchange was lost or repeated");

      const live = await t.flows.main.attachEventLog(returning, sessionId);
      await t.flows.main.sendPrompt(opened.client, sessionId, "Continue.");
      await t.tools.waitUntil(() => live.some((item) => item.type === "turnCompleted"), 45_000);
      const settled = await returning.readScope<SessionSnapshot>("session.history", { sessionId });
      for (const item of [...user, ...assistant]) {
        t.assertions.assert(settled.items.filter((row) => row.id === item.id).length === 1, "recovery changed a settled item's identity");
      }
      t.assertions.assert(settled.items.some((item) => item.type === "assistantMessage" && item.text === "following live again"), "new execution did not settle");
    } finally {
      leaving.close();
      returning?.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
