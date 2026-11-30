import type { SessionRoundPage } from "@genehub/proto";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.gap-older-than-window",
    title: "Reconnection can page settled rounds older than the latest round",
    oracle: "two one-round reads recover the original two distinct rounds across the continuation boundary",
    catches: ["recovery skips older rounds", "a round is repeated across adjacent pages"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 35_000,
    timeoutMs: 100_000,
    surfaces: ["daemon", "agent", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    let returning: typeof opened.client | undefined;
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      opened.mock.script({ text: "the older answer" }, { text: "the latest answer" });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const events = await t.flows.main.attachEventLog(opened.client, sessionId);
      const total = () => events.filter((item) => item.type === "turnCompleted").length;
      await t.flows.main.sendPrompt(opened.client, sessionId, "First.");
      await t.tools.waitUntil(() => total() === 1, 45_000);
      await t.flows.main.sendPrompt(opened.client, sessionId, "Second.");
      await t.tools.waitUntil(() => total() === 2, 45_000);
      const both = await opened.client.readScope<SessionRoundPage>("session.history", { layer: "rounds", sessionId, limit: 2 });
      t.assertions.assert(both.rounds.length === 2, "two settled rounds are required");

      returning = await t.flows.main.openSecondClient(opened, "after-old-gap");
      const recent = await returning.readScope<SessionRoundPage>("session.history", { layer: "rounds", sessionId, limit: 1 });
      t.assertions.assert(recent.rounds.length === 1 && !!recent.nextCursor, "latest page must offer an older continuation");
      const earlier = await returning.readScope<SessionRoundPage>("session.history", { layer: "rounds", sessionId, limit: 1, cursor: recent.nextCursor });
      t.assertions.assert(earlier.rounds.length === 1 && !earlier.nextCursor, "older page must exhaust the known history");
      t.assertions.assert(earlier.rounds[0]?.roundId === both.rounds[0]?.roundId, "older round was skipped or duplicated");
      t.assertions.assert(recent.rounds[0]?.roundId === both.rounds[1]?.roundId, "latest round changed across connections");
    } finally {
      returning?.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
