import { act } from "../../framework/drivers/client.ts";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.thinking-effort",
    title: "Switching the thinking level takes effect on the built-in agent",
    oracle: "session.setEffort stores effortId and does not write it as modeId",
    catches: ["thinking rides on mode"],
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
      opened.mock.script({ text: "ok" });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const events = await t.flows.main.attachEventLog(opened.client, sessionId);
      await t.flows.main.sendPrompt(opened.client, sessionId, "hello");
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnCompleted"), 45_000);
      await act(opened.client, "session.configure", { sessionId, effortId: "low" });
      const got = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId });
      t.assertions.assert(Boolean(got?.summary?.id), `session.get returned ${typeof got}`);
      t.assertions.assert(
        Boolean(got?.summary?.id) && got.summary.effortId === "low",
        `effortId is ${Boolean(got?.summary?.id) ? got.summary.effortId : "?"}`,
      );
      t.assertions.assert(
        Boolean(got?.summary?.id) && (got.summary.modeId == null || got.summary.modeId === ""),
        "thinking was stored as a mode",
      );
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
