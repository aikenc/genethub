import { act } from "../../framework/drivers/client.ts";
import { readFileSync } from "node:fs";
import { readTrunk, readBlob, defineSpecialty, forkSession, registerScriptedCodex, runGenetAsync } from "../../framework/public.ts";

const frame = (method: string, body: Record<string, unknown>) => ({ method, params: { threadId: "$THREAD", turnId: "$TURN", ...body } });
const message = (id: string) => [
  frame("item/started", { item: { id, type: "agentMessage", text: "" } }),
  frame("item/agentMessage/delta", { itemId: id, delta: id }),
  frame("item/completed", { item: { id, type: "agentMessage", text: id } }),
];
const usage = (n: number) => frame("thread/tokenUsage/updated", { tokenUsage: {
  total: { inputTokens: n * 100, cachedInputTokens: n * 80, outputTokens: n * 10 },
  last: { inputTokens: 100, cachedInputTokens: 80, outputTokens: 10 },
} });
const tool = (id: string) => frame("item/completed", { item: {
  id, type: "commandExecution", command: `echo ${id}`, status: "completed", aggregatedOutput: id, exitCode: 0,
} });

defineSpecialty({
  id: "specialty.agent.process-history",
  title: "Codex turn usage, compaction history and fork process boundaries survive public reads",
  oracle: "scripted public app-server frames yield turn-local usage, all tool blobs on both sides of compaction, and identical inherited history after restart",
  catches: ["thread totals shown as turn usage", "duplicate usage inflates rounds", "started and completed compaction split twice", "thread and item compaction split twice", "compaction closing marker strands later tools", "compaction marker loses a pending model round", "terminal usage absent from trunks", "fork loses process access", "fork can read later parent blobs"],
  tags: ["core", "session", "process-history"],
  llm: { default: "none" },
  expectedDurationMs: 30_000, timeoutMs: 120_000,
  resources: { environments: 1, cpu: 1, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
  surfaces: ["daemon", "agent-adapter", "workbench-client"],
  productInterfaces: ["@genehub/workbench/client", "codex-app-server-v2", "agent-serve-protocol-1"],
}, async (t) => {
  const journal = registerScriptedCodex(t.env, [
    [...message("before"), usage(1), tool("before-tool"), usage(2),
      frame("item/started", { item: { id: "compact-item", type: "contextCompaction" } }),
      frame("item/completed", { item: { id: "compact-item", type: "contextCompaction" } }),
      ...message("middle"), usage(3), tool("middle-tool"),
      frame("item/started", { item: { id: "compact-thread-first", type: "contextCompaction" } }),
      frame("thread/compacted", {}),
      frame("item/completed", { item: { id: "compact-thread-first", type: "contextCompaction" } }),
      ...message("after"), usage(4), usage(4), tool("after-tool"), ...message("final"), usage(5)],
    [...message("second-final"), usage(6)],
    [...message("later"), usage(7), tool("later-tool"),
      frame("item/started", { item: { id: "compact-item-first", type: "contextCompaction" } }),
      frame("item/completed", { item: { id: "compact-item-first", type: "contextCompaction" } }),
      frame("thread/compacted", {}), ...message("later-final"), usage(8)],
  ]);
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let client = opened.client;
  let restarted: typeof opened | undefined;
  try {
    await t.flows.branches.waitForAgent(client, "codex", t.flows.branches.agentReady, { timeoutMs: 60_000, what: "ready on the app-server double" });
    const created = await act(client, "session.create", {
      workspaceId: opened.workspaceId, agentId: "codex", modelId: "scripted", modeId: null, title: null, cwd: null,
    });
    if (!created?.id) throw new Error("Codex session was not created");
    const sessionId = created.id;
    const send = async (prompt: string) => {
      await t.flows.main.sendPrompt(client, sessionId, prompt);
      await t.tools.waitUntil(async () => {
        const state = await client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId });
        return Boolean(state?.summary?.id) && state.summary.status === "idle";
      }, 30_000);
      const history = await client.readScope<import("@genehub/proto").SessionNarrativePage>("session.history", { layer: "narrative", itemId: null, sessionId, limit: 100, throughRoundId: null, cursor: null });
      if (!Array.isArray(history?.items)) throw new Error("missing narrative");
      const summary = history.items.filter((item) => item.type === "turnSummary").at(-1);
      if (summary?.type !== "turnSummary") throw new Error("missing completed turn");
      return summary.stats;
    };
    const first = await send("First request");
    t.assertions.assert(first.usage.inputTokens === 500 && first.usage.llmRounds === 5 && first.usage.compactionCount === 2,
      `first usage or duplicate counting: ${JSON.stringify(first.usage)}`);
    const rounds = await client.readScope<import("@genehub/proto").SessionRoundPage>("session.history", { layer: "rounds", sessionId, limit: 100, throughRoundId: null, cursor: null });
    if (!Array.isArray(rounds?.rounds) || !rounds.rounds[0]) throw new Error("missing first round");
    const roundId = rounds.rounds[0].roundId;
    const readProcess = async (id: string) => {
      const layer = await client.readScope<import("@genehub/proto").RoundLayer>("round.trunk.list", { sessionId: id, roundId, limit: 100, cursor: null });
      if (!Array.isArray(layer?.trunks)) throw new Error("missing process layer");
      const rows = [];
      for (const summary of layer.trunks) {
        const trunk = await readTrunk(client, id, roundId, summary.index);
        if (!Array.isArray(trunk?.batches)) throw new Error("missing trunk");
        rows.push(...trunk.batches.flatMap((batch) => batch.blobs));
      }
      t.assertions.assert(layer.trunks.length === 3, `two compactions did not close exactly two trunks: ${JSON.stringify(layer.trunks)}`);
      t.assertions.assert(layer.trunks.reduce((sum, trunk) => sum + (trunk.llmRounds ?? 0), 0) === 5,
        "trunk request counts do not reconcile with turn usage");
      t.assertions.assert(rows.length === 3 && rows.some((row) => row.itemId === "before-tool") && rows.some((row) => row.itemId === "middle-tool") && rows.some((row) => row.itemId === "after-tool"),
        "lost tool before or after compaction");
      for (const row of rows) {
        if (!row.blob) throw new Error("tool has no blob reference");
        const payload = await readBlob(client, id, row.blob);
        t.assertions.assert(JSON.stringify(payload.value).includes(row.itemId), "tool source is unreadable");
      }
      return rows;
    };
    const [firstTool] = await readProcess(sessionId);
    if (!firstTool?.blob) throw new Error("tool reference missing");
    const opaque = Buffer.from(JSON.stringify(firstTool.blob)).toString("base64url");
    const cli = await runGenetAsync(opened.daemon.genet, ["session", "blob", sessionId, "--ref", opaque], opened.daemon.env);
    const envelope = JSON.parse(cli.stdout);
    const payload = await readBlob(client, sessionId, firstTool.blob);
    t.assertions.assert(cli.code === 0 && envelope.schema === "genet.cli/v1" && envelope.type === "session.blob" &&
      JSON.stringify(envelope.data.blob) === JSON.stringify(payload), "CLI blob envelope or payload changed");
    const second = await send("Second request");
    t.assertions.assert(second.usage.inputTokens === 100 && second.usage.outputTokens === 10 && second.usage.llmRounds === 1 && second.usage.compactionCount === 0 && second.toolCalls === 0,
      `second turn inherited history: ${JSON.stringify(second)}`);
    const forked = await forkSession(client, sessionId, second.turnId, { target: { agentId: "codex", modelId: "scripted" } });
    if (!forked?.id) throw new Error("fork failed");
    const forkId = forked.id;
    await readProcess(forkId);
    await send("Parent work after fork");
    const laterRounds = await client.readScope<import("@genehub/proto").SessionRoundPage>("session.history", { layer: "rounds", sessionId, limit: 100, throughRoundId: null, cursor: null });
    if (!Array.isArray(laterRounds?.rounds)) throw new Error("missing later rounds");
    const laterId = laterRounds.rounds.at(-1)!.roundId;
    let rejected = false;
    try { await client.readScope<import("@genehub/proto").RoundLayer>("round.trunk.list", { sessionId: forkId, roundId: laterId, limit: 100, cursor: null }); }
    catch { rejected = true; }
    t.assertions.assert(rejected, "fork exposed a later parent round");
    const laterTrunk = await readTrunk(client, sessionId, laterId, 0);
    if (!Array.isArray(laterTrunk?.batches)) throw new Error("missing later trunk");
    const laterLayer = await client.readScope<import("@genehub/proto").RoundLayer>("round.trunk.list", { sessionId, roundId: laterId, limit: 100, cursor: null });
    t.assertions.assert(Array.isArray(laterLayer?.trunks) && laterLayer.trunks.length === 2,
      "item-first compaction notification created a duplicate trunk");
    const laterBlob = laterTrunk.batches.flatMap((batch) => batch.blobs)[0]?.blob;
    if (!laterBlob) throw new Error("missing later tool blob");
    rejected = false;
    try { await readBlob(client, forkId, laterBlob); }
    catch { rejected = true; }
    t.assertions.assert(rejected, "fork exposed a later parent blob");
    t.assertions.assert(readFileSync(journal, "utf8").trim().split("\n").length === 3, "fixture path did not execute three requests");
    client.close(); opened.daemon.stop();
    restarted = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    client = restarted.client;
    await readProcess(forkId);
  } finally {
    client.close(); opened.daemon.stop(); await opened.mock.stop();
    if (restarted) { restarted.daemon.stop(); await restarted.mock.stop(); }
  }
});
