import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.round-ledger-on-disk",
    title: "A completed round is recorded in the round ledger on disk",
    oracle: "the completed round and its trunk timing are available through the public session API, and a malformed legacy index row does not hide other confirmed trunks",
    catches: ["ledger only in memory", "built-in LLM round progress missing from process summaries",
      "a damaged legacy index line hides the body of a still-visible trunk"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 25_000,
    timeoutMs: 75_000,
    surfaces: ["daemon", "agent", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
      const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      const longReasoning = "thinking about hello in detail so the trunk reasoning overview retains up to one hundred twenty characters for rg";
      opened.mock.script({ reasoning: longReasoning, text: "ok" });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const chat = path.join(opened.workspaceRoot, ".genethub", "sessions", sessionId, "chat.jsonl");
      t.assertions.assert(!existsSync(chat) || !readFileSync(chat, "utf8").includes('"t":"round"'), "ledgered before any prompt");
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
      await t.tools.waitUntil(() => existsSync(chat), 10_000);
      const rounds = foldRounds(readFileSync(chat, "utf8"));
      t.assertions.assert(rounds.length === 1, `expected one round, got ${rounds.length}`);
      t.assertions.assert(rounds[0]?.outcome === "completed", `outcome ${String(rounds[0]?.outcome)}`);
      t.assertions.assert(rounds[0]?.userPreview === "hello", `userPreview ${String(rounds[0]?.userPreview)}`);
      const roundId = rounds[0]?.roundId;
      t.assertions.assert(Boolean(roundId), "the completed round has no id");
      const rgignore = path.join(opened.workspaceRoot, ".genethub", ".rgignore");
      t.assertions.assert(existsSync(rgignore) && readFileSync(rgignore, "utf8").includes("!sessions/**") && readFileSync(rgignore, "utf8").includes("sessions/*/blobs/"), ".genethub/.rgignore missing or incomplete");
      const indexFile = path.join(opened.workspaceRoot, ".genethub", "sessions", sessionId, "rounds", "r-000", "index.jsonl");
      t.assertions.assert(!existsSync(indexFile), "new-format trunk unexpectedly wrote a separate summary index");
      const trunkFile = path.join(opened.workspaceRoot, ".genethub", "sessions", sessionId, "rounds", "r-000", "t-0000.jsonl");
      const trunkRaw = existsSync(trunkFile) ? readFileSync(trunkFile, "utf8") : "";
      const header = trunkRaw.split("\n", 1)[0] ?? "";
      const trunkHeader = header ? JSON.parse(header) as { t?: string; round_id?: string } : null;
      t.assertions.assert(trunkHeader?.t === "header" && trunkHeader.round_id === roundId, "t-0000.jsonl summary header lacks its round_id");
      t.assertions.assert(trunkRaw.includes(`"round_id":"${roundId}"`), "t-0000.jsonl body rows lack round_id");
      t.assertions.assert(trunkRaw.includes("hundred twenty characters for rg"), "t-0000.jsonl reasoning overview was truncated at 24 chars instead of 120 chars");
      const layer = await opened.client.readScope<import("@genehub/proto").RoundLayer>("round.trunk.list", { sessionId, roundId: roundId!, cursor: null, limit: 20 });
      t.assertions.assert(Array.isArray(layer?.trunks), "the completed round has no process layer");
      if (!Array.isArray(layer?.trunks)) return;
      const trunk = layer.trunks[0];
      const batch = trunk?.batches[0];
      t.assertions.assert(trunk?.llmRounds === 1, `built-in trunk rounds: ${String(trunk?.llmRounds)}`);
      t.assertions.assert(batch?.llmRounds === 1, `built-in batch rounds: ${String(batch?.llmRounds)}`);
      t.assertions.assert(trunk?.startedAtMs != null && trunk?.durationMs != null, "built-in trunk timing is missing");
      t.assertions.assert(batch?.startedAtMs != null && batch?.durationMs != null, "built-in batch timing is missing");

      // Model a legacy trunk with one unreadable index line next to a confirmed row.
      writeFileSync(trunkFile, trunkRaw.slice(header.length + 1));
      writeFileSync(indexFile, Buffer.concat([Buffer.from(JSON.stringify(trunk) + "\n"), Buffer.from([0xff, 0x0a])]));
      const legacy = await opened.client.readScope<import("@genehub/proto").RoundLayer>("round.trunk.list",
        { sessionId, roundId: roundId!, limit: 20 });
      t.assertions.assert(legacy.trunks.some(row => row.index === trunk!.index), "the still-readable legacy trunk disappeared from the list");
      const bodies = await opened.client.readScope<import("@genehub/proto").RoundTrunk[]>("round.trunk.read",
        { sessionId, refs: [{ roundId: roundId!, trunkIndex: trunk!.index }] });
      t.assertions.assert(bodies.length === 1 && bodies[0]?.batches[0]?.summary.llmRounds === 1,
        "the still-visible legacy trunk lost its process body");
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);

function foldRounds(contents: string): Array<{ roundId?: string; outcome?: string; userPreview?: string }> {
  const rounds: Array<{ roundId?: string; outcome?: string; userPreview?: string }> = [];
  for (const line of contents.split("\n").filter((item) => item.trim())) {
    let row: { t?: string; round?: { roundId?: string; outcome?: string; userPreview?: string } };
    try {
      row = JSON.parse(line) as { t?: string; round?: { roundId?: string; outcome?: string; userPreview?: string } };
    } catch {
      continue;
    }
    if (row.t !== "round" || !row.round) continue;
    const existing = rounds.find((item) => item.roundId === row.round?.roundId);
    if (existing) Object.assign(existing, row.round);
    else rounds.push({ ...row.round });
  }
  return rounds;
}
