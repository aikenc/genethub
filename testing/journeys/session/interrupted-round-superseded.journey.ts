import { act } from "../../framework/drivers/client.ts";
import type { SessionRoundPage } from "@genehub/proto";

import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.interrupted-round-superseded",
    title: "An interrupted round left dangling is ledgered as superseded once a new one starts",
    oracle: "the public round list has superseded then completed after interrupt and new send",
    catches: ["dangling round dropped"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 35_000,
    timeoutMs: 100_000,
    surfaces: ["daemon", "agent", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      opened.mock.script(
        { text: "A slow reply, so the interrupt lands mid-turn.", delayMs: 800 },
        { text: "Unrelated new task." },
        { text: "A fresh answer." },
      );
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const events = await t.flows.main.attachEventLog(opened.client, sessionId);
      await t.flows.main.sendPrompt(opened.client, sessionId, "count to 500");
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnStarted"), 20_000);
      await act(opened.client, "session.interrupt", { sessionId });
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnCanceled"), 30_000);
      await t.flows.main.sendPrompt(opened.client, sessionId, "something else entirely");
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnCompleted"), 45_000);
      const { rounds } = await opened.client.readScope<SessionRoundPage>("session.history", { sessionId, layer: "rounds", limit: 10 });
      t.assertions.assert(rounds.length === 2, `expected two rounds, got ${rounds.length}`);
      t.assertions.assert(rounds[0]?.outcome === "superseded", `first outcome ${String(rounds[0]?.outcome)}`);
      t.assertions.assert(rounds[1]?.outcome === "completed", `second outcome ${String(rounds[1]?.outcome)}`);
      const completed = rounds[1]!;
      await t.flows.main.sendPrompt(opened.client, sessionId, "third task", completed.roundId);
      await t.tools.waitUntil(() => events.filter((item) => item.type === "turnCompleted").length === 2, 45_000);
      const { rounds: after } = await opened.client.readScope<SessionRoundPage>("session.history", { sessionId, layer: "rounds", limit: 10 });
      t.assertions.assert(after.length === 3, "a completed round cannot be resumed");
      t.assertions.assert(after[1]?.roundId === completed.roundId && after[1]?.outcome === "completed", "the previous completed round should retain its outcome");
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
