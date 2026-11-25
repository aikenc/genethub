import { act } from "../../framework/drivers/client.ts";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.title-from-prompt",
    title: "A session title comes from the first thing the user says",
    oracle: "the synced summary, live notification and saved title match the prompt",
    catches: ["daemon invented placeholder title"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 25_000,
    timeoutMs: 75_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      opened.mock.script({ text: "ok", delayMs: 1_500 });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const before = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId });
      const beforeTitle = before.summary.title;
      t.assertions.assert(!beforeTitle, `untitled session already named ${beforeTitle}`);
      const summary = opened.client.watchScope("session.summary", { query: { sessionId } });
      const stop = summary.subscribe(() => {});
      try {
        await summary.ready();
        const events = await t.flows.main.attachEventLog(opened.client, sessionId);
        await t.flows.main.sendPrompt(opened.client, sessionId, "Fix the login redirect");
        await t.tools.waitUntil(() => summary.snapshot()?.title === "Fix the login redirect", 20_000);
        await t.tools.waitUntil(() => events.some((item) => item.type === "titleChanged"), 20_000);
      } finally {
        stop();
      }
      await act(opened.client, "session.interrupt", { sessionId });
      const after = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId });
      const title = after.summary.title;
      t.assertions.assert(title === "Fix the login redirect", `got ${title}`);
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
