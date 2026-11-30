import { act, forkSession } from "../../framework/drivers/client.ts";
import { readFileSync } from "node:fs";
import { readTrunk, daemonEndpoint, defineSpecialty, registerScriptedCodex } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.agent.fork-load",
  title: "Long fork history reads stay bounded and leave subscriptions responsive",
  oracle: "50 warm detail reads do not reread 50 copies of ancestor narrative; concurrent title changes arrive on the subscribed client",
  catches: ["ancestor history reparsed per trunk request", "history traffic blocks state updates", "reconnect loses fork process access"],
  tags: ["core", "session", "fork-load"],
  expectedDurationMs: 30_000, timeoutMs: 120_000,
  resources: { environments: 1, cpu: 1, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
  surfaces: ["daemon", "workbench-client"],
  productInterfaces: ["@genehub/workbench/client", "codex-app-server-v2", "agent-serve-protocol-1"],
}, async (t) => {
  const count = 25;
  registerScriptedCodex(t.env, Array.from({ length: count }, (_, n) => [
    { method: "item/completed", params: { threadId: "$THREAD", turnId: "$TURN", item: {
      id: `answer-${n}`, type: "agentMessage", text: `history-${n} ` + "narrative ".repeat(4096),
    } } },
  ]));
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let reader = await t.flows.main.openSecondClient(opened);
  let stopSummary = () => {};
  try {
    await t.flows.branches.waitForAgent(opened.client, "codex", t.flows.branches.agentReady, { timeoutMs: 60_000, what: "ready on the app-server double" });
    const created = await act(opened.client, "session.create", {
      workspaceId: opened.workspaceId, agentId: "codex", modelId: "scripted", modeId: null, title: null, cwd: null,
    });
    if (!created?.id) throw new Error("missing source");
    const source = created.id;
    for (let i = 0; i < count; i++) {
      await t.flows.main.sendPrompt(opened.client, source, `request ${i}`);
      await t.tools.waitUntil(async () => {
        const r = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: source });
        return Boolean(r?.summary?.id) && r.summary.status === "idle";
      }, 10_000);
    }
    const history = await opened.client.readScope<import("@genehub/proto").SessionNarrativePage>("session.history", { layer: "narrative", sessionId: source, itemId: null, cursor: null, limit: 100, throughRoundId: null });
    if (!Array.isArray(history?.items)) throw new Error("missing narrative");
    const last = history.items.filter((item) => item.type === "turnSummary").at(-1);
    if (last?.type !== "turnSummary") throw new Error("missing fork boundary");
    const fork = await forkSession(opened.client, source, last.stats.turnId, { target: { agentId: "codex", modelId: "scripted" } });
    if (!fork?.id) throw new Error("missing fork");
    const sessionId = fork.id;
    const rounds = await reader.readScope<import("@genehub/proto").SessionRoundPage>("session.history", { layer: "rounds", sessionId, limit: 100, cursor: null, throughRoundId: null });
    if (!Array.isArray(rounds?.rounds) || rounds.rounds.length !== count) throw new Error("incomplete inherited rounds");
    let observedTitle: string | null | undefined;
    const summary = reader.watchScope("session.summary", { query: { sessionId } });
    stopSummary = summary.subscribe(row => { observedTitle = row?.title; });
    await summary.ready();
    const pid = daemonEndpoint(opened.daemon).localServerProof.pid;
    const readChars = () => process.platform === "linux"
      ? Number(/^rchar:\s*(\d+)/m.exec(readFileSync(`/proc/${pid}/io`, "utf8"))?.[1] ?? NaN) : null;
    const before = readChars();
    const started = Date.now();
    for (let n = 0; n < 50; n++) {
      const roundId = rounds.rounds[n % count]!.roundId;
      const [detail] = await Promise.all([
        readTrunk(reader, sessionId, roundId, 0),
        act(opened.client, "session.updateMeta", { sessionId, title: `responsive-${n}` }),
      ]);
      t.assertions.assert(Array.isArray(detail?.batches), "detail read failed under load");
    }
    const elapsed = Date.now() - started;
    const after = readChars();
    // Each detail is about 40 KiB. Twelve MiB permits transport, details and
    // metadata overhead, but not 50 full reads of the 1 MiB ancestor narrative.
    if (before !== null && after !== null) t.assertions.assert(after - before < 12 * 1024 * 1024,
      `warm history reads amplified disk input: ${after - before} bytes`);
    t.assertions.assert(elapsed < 15_000, `history traffic took ${elapsed}ms`);
    await t.tools.waitUntil(() => observedTitle === "responsive-49", 2000);
    t.assertions.assert(reader.connectionState === "ready" && opened.client.connectionState === "ready", "load disrupted connection");
    reader.close(); reader = await t.flows.main.openSecondClient(opened, "reconnected-history");
    const again = await readTrunk(reader, sessionId, rounds.rounds[0]!.roundId, 0);
    t.assertions.assert(Array.isArray(again?.batches), "reconnected reader lost process access");
    t.note(`25 inherited rounds, 50 detail reads and title updates: ${elapsed}ms; input bytes=${before !== null && after !== null ? after - before : "OS counter unavailable"}; subscribed final title observed; reconnect passed`);
  } finally {
    stopSummary();
    reader.close(); opened.client.close(); opened.daemon.stop(); await opened.mock.stop();
  }
});
