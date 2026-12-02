import type { RoundLayer, RoundTrunk, SessionRoundPage, SessionSnapshot } from "@genehub/proto";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";

import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.round-ledger-on-disk",
    title: "A completed round is recorded in the round ledger on disk",
    oracle: "completed round, dialogue and trunk timing survive a real daemon restart and new writes do not create old history files",
    catches: ["ledger only in memory", "built-in LLM round progress missing from process summaries",
      "an old split ledger still receives writes"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 25_000,
    timeoutMs: 75_000,
    surfaces: ["daemon", "agent", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    let opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      const longReasoning = "thinking about hello in detail so the trunk reasoning overview retains up to one hundred twenty characters for rg";
      opened.mock.script({ reasoning: longReasoning, text: "ok" });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const readRounds = () => opened.client.readScope<SessionRoundPage>("session.history", { sessionId, layer: "rounds", limit: 10 });
      t.assertions.assert((await readRounds()).rounds.length === 0, "ledgered before any prompt");
      const events = await t.flows.main.attachEventLog(opened.client, sessionId);
      await t.flows.main.sendPrompt(opened.client, sessionId, "hello");
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnCompleted"), 45_000);
      const progress = events.findIndex((event) => {
        const inner = t.flows.main.sessionEventOf(event);
        return inner?.type === "turnProgress" &&
          (inner.usage as { llmRounds?: number } | undefined)?.llmRounds === 1;
      });
      const firstAssistant = events.findIndex((event) => {
        const inner = t.flows.main.sessionEventOf(event);
        return inner?.type === "item" &&
          (inner.item as { type?: string } | undefined)?.type === "assistantMessage";
      });
      t.assertions.assert(progress >= 0 && firstAssistant > progress, "built-in LLM round was not reported before its first process item");
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
      const { rounds } = await readRounds();
      t.assertions.assert(rounds.length === 1 && rounds[0]?.outcome === "completed", "the completed round did not survive restart");
      const round = rounds[0]!;
      const snapshot = await opened.client.readScope<SessionSnapshot>("session.history", { sessionId });
      t.assertions.assert(snapshot.items.some(item => item.id === round.userItemId && item.type === "userMessage" && item.text === "hello"), "the round lost its prompt");
      t.assertions.assert(snapshot.items.some(item => item.type === "assistantMessage" && item.text.length > 0), "the round lost its reply");
      const directory = path.join(opened.workspaceRoot, ".genethub", "sessions", sessionId);
      t.assertions.assert(!existsSync(path.join(directory, "chat.jsonl")) && !existsSync(path.join(directory, "rounds")), "new history wrote the legacy files");
      const history = path.join(directory, "history");
      const archived = readdirSync(history).filter(name => /^n-\d+\.jsonl$/.test(name)).map(name =>
        readFileSync(path.join(history, name), "utf8").trim().split("\n").map(line => JSON.parse(line)),
      ).find(rows => rows.some(row => row.t === "round" && row.round.roundId === round.roundId && row.round.outcome === "completed"));
      t.assertions.assert(archived?.some(row => row.t === "item" && row.item.id === round.userItemId && row.item.text === "hello")
        && archived.some(row => row.t === "item" && row.item.type === "assistantMessage" && row.item.text === "ok"),
      "the committed round segment did not contain both sides of the conversation");
      const layer = await opened.client.readScope<RoundLayer>("round.trunk.list", { sessionId, roundId: round.roundId, cursor: null, limit: 20 });
      t.assertions.assert(Array.isArray(layer?.trunks), "the completed round has no process layer");
      if (!Array.isArray(layer?.trunks)) return;
      const trunk = layer.trunks[0];
      const batch = trunk?.batches[0];
      t.assertions.assert(trunk?.llmRounds === 1, `built-in trunk rounds: ${String(trunk?.llmRounds)}`);
      t.assertions.assert(batch?.llmRounds === 1, `built-in batch rounds: ${String(batch?.llmRounds)}`);
      t.assertions.assert(trunk?.startedAtMs != null && trunk?.durationMs != null, "built-in trunk timing is missing");
      t.assertions.assert(batch?.startedAtMs != null && batch?.durationMs != null, "built-in batch timing is missing");

      const bodies = await opened.client.readScope<RoundTrunk[]>("round.trunk.read", {
        sessionId, refs: [{ roundId: round.roundId, trunkIndex: trunk!.index }],
      });
      const batches = bodies.flatMap(body => body.batches);
      const reasoning = batches.flatMap(batch => batch.blobs).find(blob => blob.kind === "reasoning");
      const reply = snapshot.items.find(item => item.type === "assistantMessage" && item.text.length > 0);
      t.assertions.assert(reply?.type === "assistantMessage" && batches.some(batch => batch.monologue === reply.text),
        "reopened process omitted dialogue from the referenced message");
      t.assertions.assert(reasoning?.overview.includes("hundred twenty characters for rg"), "reopened work lost its reasoning overview");
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
