import { act } from "../../framework/drivers/client.ts";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.choice-before-prompt",
    title: "A choice made before the first prompt is announced and not only stored",
    oracle: "a choice reaches the watched summary and confirmed history before the first send; unknown levels are refused",
    catches: ["picker springs back", "unknown effort stored"],
    tags: ["core", "session", "parity"],
    expectedDurationMs: 20_000,
    timeoutMs: 60_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const summary = opened.client.watchScope("session.summary", { query: { sessionId } });
      const stop = summary.subscribe(() => {});
      try {
        await summary.ready();
        await act(opened.client, "session.configure", { sessionId, effortId: "high" });
        await t.tools.waitUntil(() => summary.snapshot()?.effortId === "high", 10_000);
        const got = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId });
        t.assertions.assert(got.summary.id === sessionId && got.summary.effortId === "high", "the choice was not stored");
      } finally {
        stop();
      }
      await t.assertions.expectProtocolCode(
        () =>
          act(opened.client, "session.configure", { sessionId, effortId: "as-hard-as-you-can" }),
        "badRequest",
      );
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
