import { existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { ProtocolError_ } from "@genehub/workbench/client";
import type { ErrorCode, SessionInputReceipts, TurnOutcome } from "@genehub/proto";
import {
  cliEnvelope, createLease, defineSpecialty, localGenetCli, registerControlledAgent, releaseLease, runGenetAsync, startRelay,
  type RelayHandle,
} from "../../framework/public.ts";

const artifacts = ["genet", "genehub-host-local", "genehub_guest.wasm"];

defineSpecialty({
  id: "specialty.daemon.session-input-receipts-live",
  title: "A stable input receipt distinguishes a linked turn from a queued notice",
  oracle: "A real CLI send starts one controlled Agent turn; a later system notice stays queued during an explicit pause. The CLI and RPC report ordered facts without exposing the prompt or starting another turn.",
  catches: ["receipt order differs from request order", "a system receipt starts an Agent", "receipt lookup treats a linked turn as completed", "duplicate inputs or invalid batch IDs are accepted"],
  tags: ["core", "session-read", "genet-cli"], llm: { default: "none" },
  requiredArtifacts: artifacts,
  productInterfaces: ["genet-cli", "session.inputReceipts", "session.send", "session.interrupt"],
  surfaces: ["daemon", "filesystem", "script-agent"],
  expectedDurationMs: 15_000, timeoutMs: 90_000,
}, async t => {
  const session = await t.flows.branches.openControlledAgentSession({
    openRoot: t.openRoot, lease: t.env, agent: { profile: "accept-then-silent" },
  });
  const cli = localGenetCli(t.openRoot, t.env);
  const id = session.sessionId;
  const send = (messageId: string, text: string, system: boolean) =>
    cli(["session", "send", id, text, "--message-id", messageId, "--no-wait", ...(system ? ["--system"] : [])]);
  try {
    const prompt = "Receipt fixture: long work";
    t.assertions.assert(send("work.1", prompt, false).code === 0, "could not deliver the original input");
    await t.tools.waitUntil(() => session.journal().some(entry => entry.event === "went-silent"), 15_000);
    const running = await session.client.call({
      type: "session.inputReceipts", payload: { sessionId: id, messageIds: ["work.1"] },
    });
    const linked = running?.type === "sessionInputReceipts" ? running.data.items[0] : undefined;
    t.assertions.assert(linked?.lookup === "found" && linked.delivery === "sent"
      && linked.turnId !== null && linked.executionEvidence === "linked" && linked.turnOutcome === null,
    "an open turn must yield a link, with its outcome still unknown");

    await session.client.call({ type: "session.interrupt", payload: { sessionId: id } });
    await t.tools.waitUntil(async () => (await session.daemonStatus()) === "idle", 15_000);
    const notice = "Receipt fixture: pending alert";
    t.assertions.assert(send("notice.1", notice, true).code === 0 && send("notice.1", notice, true).code === 0,
      "identical delivery should return the existing receipt");
    t.assertions.assert(send("notice.1", "changed alert", true).code !== 0, "changed content reused an existing receipt");
    const messageIds = ["missing.1", "notice.1", "work.1"];
    const call = cli(["session", "input-receipts", id, ...messageIds]);
    const data = call.envelope?.data as unknown as SessionInputReceipts | undefined;
    t.assertions.assert(call.code === 0 && call.envelope?.type === "session.input-receipts" && data?.sessionId === id,
      `CLI receipt read failed: ${call.stderr}`);
    const waiting = data?.items[1];
    t.assertions.assert(data?.paused === true && data.items.map(item => item.messageId).join(",") === messageIds.join(",")
      && data.items[0]?.lookup === "notFound" && waiting?.lookup === "found" && waiting.source === "system"
      && waiting.delivery === "queued" && waiting.turnId === null,
    "receipt batch lost order, the pause, or the queued system notice");
    t.assertions.assert(!call.stdout.includes(notice) && !call.stdout.includes(prompt),
      "input receipt leaked message content");
    t.assertions.assert(session.journal().filter(entry => entry.event === "prompt").length === 1,
      "receipt lookup started another prompt");

    for (const messageIds of [[], ["same", "same"], ["bad id"], Array.from({ length: 33 }, (_, i) => `m.${i}`)]) {
      const invalid = cli(["session", "input-receipts", id, ...messageIds]);
      t.assertions.assert(invalid.code === 2 && invalid.envelope?.error?.code === "invalidArgs", "CLI did not reject an invalid batch");
      let refusal: ErrorCode | undefined;
      try {
        await session.client.call({ type: "session.inputReceipts", payload: { sessionId: id, messageIds } });
      } catch (error) {
        if (!(error instanceof ProtocolError_)) throw error;
        refusal = error.detail.code;
      }
      t.assertions.assert(refusal === "badRequest", "daemon did not reject an invalid batch");
    }
  } finally {
    await session.dispose();
  }
});

defineSpecialty({
  id: "specialty.daemon.session-input-receipts-cold",
  title: "Cold receipt lookup leaves project files untouched and distinguishes unreadable storage",
  oracle: "Point reads an externally stored receipt without opening conversation history, claiming a writer, or repairing missing ignore files. A corrupt, legacy, future-format, and retired session each has a distinguishable public result.",
  catches: ["receipt lookup repairs the session home", "a failed read is reported as missing input", "newer metadata is interpreted as an empty inbox", "cold input lookup loads chat data"],
  tags: ["core", "session-read", "recovery-depth"], llm: { default: "none" },
  requiredArtifacts: artifacts,
  productInterfaces: ["session.create", "session.list", "session.inputReceipts", "meta.json on disk"],
  surfaces: ["daemon", "filesystem", "workbench-client"],
  expectedDurationMs: 12_000, timeoutMs: 90_000,
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const { client, workspaceId } = opened;
  const home = join(t.env.workspace, ".genethub");
  const sessions = join(home, "sessions");
  const lookup = (sessionId: string, messageIds = ["notice.1"]) =>
    client.call({ type: "session.inputReceipts", payload: { sessionId, messageIds } });
  try {
    await t.flows.main.configureMockProvider(client, opened.mock);
    const seedId = await t.flows.main.createBuiltinSession(client, workspaceId);
    const seed = JSON.parse(readFileSync(join(sessions, seedId, "meta.json"), "utf8"));
    const fixture = (id: string, raw: string) => {
      const dir = join(sessions, id);
      mkdirSync(dir);
      writeFileSync(join(dir, "meta.json"), raw);
      return dir;
    };
    const format = Number(seed.format);
    const record = {
      messageId: "notice.1", digest: "opaque", source: "system", taskRunId: null,
      receivedAtMs: 111, state: "receiving", turnId: null,
    };
    const stale = {
      turnId: "old-turn",
      receiptExecution: { state: "linked", turnId: "old-turn", outcome: "completed" },
    };
    const cold = fixture("s_cold_receipts", JSON.stringify({
      ...seed, id: "s_cold_receipts", inbox: { entries: [
        ...Array.from({ length: 4093 }, (_, index) => ({ ...record, messageId: `old.${index}`, state: "handled" })),
        { ...record, ...stale },
        { ...record, ...stale, messageId: "queued.stale", state: "queued" },
        { ...record, messageId: "retry.pending", state: "sent", turnId: "old-turn",
          receiptExecution: { state: "pending" } },
      ], paused: true },
    }));
    const chat = join(cold, "chat.jsonl");
    writeFileSync(chat, "invalid chat fixture to catch unintended reads\n");
    const legacy = { ...seed, id: "s_legacy_receipts", format: 8 };
    delete legacy.inbox;
    fixture(legacy.id, JSON.stringify(legacy));
    fixture("s_retired_receipts", JSON.stringify({ ...seed, id: "s_retired_receipts", historyOnly: true }));
    fixture("s_future_receipts", JSON.stringify({ ...seed, id: "s_future_receipts", format: format + 100 }));
    fixture("s_corrupt_receipts", "{");
    const missingInbox = { ...seed, id: "s_missing_inbox" };
    delete missingInbox.inbox;
    fixture(missingInbox.id, JSON.stringify(missingInbox));

    // Warm the unrelated catalog before removing its ignore files.
    await client.call({ type: "session.list", payload: { workspaceId, includeArchived: false, lean: false } });
    const ignoreFiles = [join(home, ".gitignore"), join(home, ".rgignore")];
    for (const path of ignoreFiles) rmSync(path, { force: true });
    const diskBefore = {
      files: readdirSync(cold).sort().join(","),
      meta: readFileSync(join(cold, "meta.json"), "utf8"),
      chat: readFileSync(chat, "utf8"),
    };

    const messageIds = ["notice.1", "missing.1", "retry.pending", "queued.stale",
      ...Array.from({ length: 28 }, (_, index) => `old.${4092 - index}`)];
    const reply = await lookup("s_cold_receipts", messageIds);
    const match = reply?.type === "sessionInputReceipts" ? reply.data.items[0] : undefined;
    const queued = reply?.type === "sessionInputReceipts" ? reply.data.items[3] : undefined;
    t.assertions.assert(reply?.type === "sessionInputReceipts" && reply.data.paused === true
      && match?.lookup === "found" && match.delivery === "receiving" && match.receivedAtMs === 111
      && match.turnId === null && match.turnOutcome === null && match.executionEvidence === "unknown"
      && queued?.lookup === "found" && queued.delivery === "queued"
      && queued.turnId === null && queued.turnOutcome === null && queued.executionEvidence === "unknown"
      && reply.data.items[1]?.lookup === "notFound" && reply.data.items[2]?.lookup === "found"
      && reply.data.items[2].turnId === null && reply.data.items[2].turnOutcome === null
      && reply.data.items.map(item => item.messageId).join(",") === messageIds.join(","),
    "cold metadata projection was inaccurate or exposed a previous attempt");
    t.assertions.assert(ignoreFiles.every(path => !existsSync(path)) && readdirSync(cold).sort().join(",") === diskBefore.files
      && readFileSync(join(cold, "meta.json"), "utf8") === diskBefore.meta && readFileSync(chat, "utf8") === diskBefore.chat,
    "receipt query wrote to the session or project home");

    for (const [id, expected] of [["s_legacy_receipts", "unknown"], ["s_retired_receipts", "historyOnly"]] as const) {
      const result = await lookup(id);
      t.assertions.assert(result?.type === "sessionInputReceipts" && result.data.paused === null
        && result.data.items[0]?.lookup === expected, `wrong receipt semantics for ${id}`);
    }
    const errors: Record<string, ErrorCode> = {
      s_future_receipts: "unsupported",
      s_corrupt_receipts: "internal",
      s_missing_inbox: "internal",
      s_no_session: "notFound",
    };
    for (const [id, expected] of Object.entries(errors)) {
      let refusal: ErrorCode | undefined;
      try { await lookup(id); }
      catch (error) {
        if (!(error instanceof ProtocolError_)) throw error;
        refusal = error.detail.code;
      }
      t.assertions.assert(refusal === expected, `expected ${expected} for ${id}, saw ${refusal}`);
    }
  } finally {
    client.close();
    opened.daemon.stop();
    await opened.mock.stop();
  }
});

defineSpecialty({
  id: "specialty.daemon.session-input-receipts-routed",
  title: "Routed CLI receipts come from the receiving daemon",
  oracle: "Two isolated daemons pair through the product relay. A paused destination admits one notice. The source reads the same receipt as the destination's direct RPC, and the source has no such local session.",
  catches: ["the CLI ignores the machine selector", "a routed query selects local metadata", "a receipt query wakes a paused destination"],
  tags: ["core", "session-read", "genet-cli", "relay"], llm: { default: "none" },
  requiredArtifacts: [...artifacts, "apps/relay/dist/main.js"],
  productInterfaces: ["genet-cli", "session.inputReceipts", "device.invite", "device.remoteAttach"],
  surfaces: ["daemon", "relay", "filesystem"],
  resources: { environments: 1, cpu: 2, memoryMb: 1024, io: 2, browser: 0, pool: "standard" },
  expectedDurationMs: 20_000, timeoutMs: 120_000,
}, async t => {
  const agent = registerControlledAgent(t.env, { profile: "normal", delayMs: 4000 });
  let receiver = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const { client, workspaceId, daemon } = receiver;
  const caller = createLease("receipt-caller-");
  const callerEnv = { ...daemon.env, ...caller.env };
  const cli = (args: string[]) => runGenetAsync(daemon.genet, args, callerEnv);
  let relay: RelayHandle | undefined;
  let callerStarted = false;
  try {
    const sessionId = await t.flows.main.createAgentSession(client, {
      workspaceId, agentId: agent.agentId, modelId: null,
    });
    await client.call({ type: "session.interrupt", payload: { sessionId } });
    relay = await startRelay({ openRoot: t.openRoot });
    const remote = await client.call({
      type: "device.remoteAttach", payload: { relayUrl: relay.origin, joinToken: relay.joinToken },
    });
    if (remote?.type !== "remoteAccess" || !remote.data.rendezvousUrl) throw new Error("receiver could not attach to relay");
    await t.tools.waitUntil(async () => {
      const devices = await client.call({ type: "device.list" });
      return devices?.type === "devices" && devices.data.remote.online;
    }, 20_000);
    const invite = await client.call({ type: "device.invite", payload: null });
    if (invite?.type !== "invite") throw new Error("receiver did not issue a device invite");

    const started = await cli(["daemon", "start"]);
    callerStarted = started.code === 0;
    t.assertions.assert(callerStarted, "isolated caller daemon failed to start");
    const pair = await cli(["machine", "pair", invite.data.code, "--endpoint", remote.data.rendezvousUrl, "--name", "receipt-caller"]);
    const machineId = (cliEnvelope(pair.stdout)?.data?.machine as { machineId?: string } | undefined)?.machineId;
    if (pair.code !== 0 || !machineId) throw new Error("isolated caller could not pair");

    const messageId = "handoff.1";
    const route = ["--machine", machineId];
    const send = await cli(["session", "send", sessionId, "Pending handoff reminder",
      "--system", "--message-id", messageId, "--no-wait", ...route]);
    t.assertions.assert(send.code === 0, "routed notice was not accepted");
    const query = ["session", "input-receipts", sessionId, messageId];
    const local = await cli(query);
    const localError = cliEnvelope(local.stdout)?.error?.code;
    t.assertions.assert(local.code !== 0 && localError === "targetNotFound",
      `local control should miss the remote session: exit=${local.code}, error=${localError}`);
    const routed = await cli([...query, ...route]);
    const data = cliEnvelope(routed.stdout)?.data as unknown as SessionInputReceipts | undefined;
    const item = data?.items[0];
    const direct = await client.call({
      type: "session.inputReceipts", payload: { sessionId, messageIds: [messageId] },
    });
    t.assertions.assert(routed.code === 0 && item?.lookup === "found" && item.delivery === "queued"
      && data?.paused === true && direct?.type === "sessionInputReceipts"
      && isDeepStrictEqual(data, direct.data),
    "the routed caller did not observe the receiver's paused queue");

    const resume = await cli(["session", "send", sessionId, "Continue the queued work",
      "--message-id", "handoff.resume", "--no-wait", ...route]);
    t.assertions.assert(resume.code === 0, "could not resume the remote receiver");
    await t.tools.waitUntil(async () => {
      const status = await client.call({ type: "session.inputReceipts", payload: { sessionId, messageIds: ["handoff.resume"] } });
      const row = status?.type === "sessionInputReceipts" ? status.data.items[0] : undefined;
      return row?.lookup === "found" && row.turnId !== null && row.turnOutcome === null;
    }, 15_000);
    await client.call({ type: "device.remoteDetach" });
    await t.tools.waitUntil(async () => (await cli([...query, ...route])).code !== 0, 15_000);
    let terminal: SessionInputReceipts["items"][number] | undefined;
    await t.tools.waitUntil(async () => {
      const completion = await client.call({ type: "session.inputReceipts", payload: { sessionId, messageIds: [messageId] } });
      terminal = completion?.type === "sessionInputReceipts" ? completion.data.items[0] : undefined;
      return terminal?.lookup === "found" && terminal.delivery === "handled" && terminal.turnOutcome === "completed";
    }, 25_000);

    client.close();
    daemon.stop();
    await receiver.mock.stop();
    receiver = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    await receiver.client.call({ type: "device.remoteAttach", payload: { relayUrl: relay.origin, joinToken: relay.joinToken } });
    await t.tools.waitUntil(async () => {
      const devices = await receiver.client.call({ type: "device.list" });
      return devices?.type === "devices" && devices.data.remote.online;
    }, 20_000);
    const recovered = await cli([...query, ...route]);
    const result = cliEnvelope(recovered.stdout)?.data as unknown as SessionInputReceipts | undefined;
    t.assertions.assert(recovered.code === 0 && isDeepStrictEqual(result?.items[0], terminal),
      "the original message did not recover the same remote terminal after reconnect and restart");
  } finally {
    if (callerStarted) await cli(["daemon", "stop"]);
    releaseLease(caller);
    relay?.stop();
    receiver.client.close();
    receiver.daemon.stop();
    await receiver.mock.stop();
  }
});

for (const [outcome, profile] of [
  ["completed", "normal"],
  ["failed", "exit-without-terminal"],
  ["canceled", "accept-then-silent"],
] as const) {
  defineSpecialty({
    id: `specialty.daemon.session-input-receipts-${outcome}`,
    title: `Receipt preserves the original ${outcome} turn across restart`,
    oracle: "The real script Agent ends a durably admitted input. The receipt agrees with the persisted exact TurnSummary, and a separate caller finds that same result after restart without subscribing to events.",
    catches: ["terminal outcome remains empty", "outcome uses the session or conversation round instead of the native turn", "a resumed input inherits an earlier attempt's failure"],
    tags: ["core", "session-read", "recovery-depth"], llm: { default: "none" },
    requiredArtifacts: artifacts,
    productInterfaces: ["genet-cli", "session.send", "session.inputReceipts", "session.interrupt", "TurnSummary"],
    surfaces: ["daemon", "filesystem", "script-agent"],
    expectedDurationMs: 20_000, timeoutMs: 120_000,
  }, async t => {
    const session = await t.flows.branches.openControlledAgentSession({
      openRoot: t.openRoot, lease: t.env, agent: { profile, once: outcome === "failed" },
    });
    const sessionId = session.sessionId;
    const messageId = "receipt.original";
    const cli = localGenetCli(t.openRoot, t.env);
    const read = () => {
      const result = cli(["session", "input-receipts", sessionId, messageId]);
      if (result.code !== 0) return undefined;
      const data = result.envelope?.data as unknown as SessionInputReceipts | undefined;
      const item = data?.items[0];
      return item?.lookup === "found" ? item : undefined;
    };
    const expectOutcome = async (expected: TurnOutcome, previousId?: string) => {
      let receipt: ReturnType<typeof read>;
      await t.tools.waitUntil(() => {
        receipt = read();
        return receipt?.turnOutcome === expected && receipt.turnId !== null && receipt.turnId !== previousId;
      }, 25_000);
      if (!receipt || receipt.turnId === null) throw new Error("receipt has no execution association");
      return receipt;
    };
    const dir = join(t.env.workspace, ".genethub", "sessions", sessionId);
    const metaPath = join(dir, "meta.json");
    let receipt: Awaited<ReturnType<typeof expectOutcome>>;
    try {
      const sent = cli(["session", "send", sessionId, "Run the receipt scenario", "--system", "--message-id", messageId, "--no-wait"]);
      t.assertions.assert(sent.code === 0, `input acceptance failed: ${sent.stderr}`);
      if (outcome === "canceled") {
        await t.tools.waitUntil(() => session.journal().some(entry => entry.event === "went-silent"), 15_000);
        await session.client.call({ type: "session.interrupt", payload: { sessionId } });
      } else {
        const terminal = await session.waitForTerminal();
        t.assertions.assert(terminal.type === (outcome === "completed" ? "turnCompleted" : "turnFailed"),
          "fixture produced a different terminal event");
      }
      receipt = await expectOutcome(outcome);
      const snapshot = await session.client.call({ type: "session.get", payload: { sessionId } });
      const stored = snapshot?.type === "snapshot" && snapshot.data.items.find(
        item => item.type === "turnSummary" && item.stats.turnId === receipt.turnId,
      );
      t.assertions.assert(stored && stored.type === "turnSummary" && stored.stats.outcome === outcome,
        "the receipt did not match the durable exact-turn narrative");
    } finally {
      await session.dispose();
    }

    if (outcome === "failed") {
      // Exercise the durable window after the original summary is appended
      // but before the receipt's metadata was saved. Keep the proven binding.
      const meta = JSON.parse(readFileSync(metaPath, "utf8"));
      const entry = meta.inbox.entries.find((item: { messageId: string }) => item.messageId === messageId);
      if (entry?.receiptExecution?.outcome !== "failed") throw new Error("failure was not stored in the receipt");
      delete entry.receiptExecution.outcome;
      delete entry.recoveryFenced;
      meta.inbox.paused = false;
      delete meta.inbox.error;
      writeFileSync(metaPath, JSON.stringify(meta));
    } else if (outcome === "completed") {
      // Recreate an incomplete handover with the stale completed turn, and
      // the corresponding older-writer form with no receipt extension.
      const meta = JSON.parse(readFileSync(metaPath, "utf8"));
      for (const id of ["s_pending_old_turn", "s_legacy_old_turn", "s_conflicting_turn"]) {
        const entry = { ...meta.inbox.entries.find((row: { messageId: string }) => row.messageId === messageId),
          state: "sent", turnId: receipt.turnId };
        delete entry.recoveryFenced;
        if (id === "s_legacy_old_turn") delete entry.receiptExecution;
        else if (id === "s_pending_old_turn") entry.receiptExecution = { state: "pending" };
        else entry.receiptExecution = { state: "linked", turnId: receipt.turnId, outcome: "failed" };
        const copy = join(t.env.workspace, ".genethub", "sessions", id);
        mkdirSync(copy);
        writeFileSync(join(copy, "meta.json"), JSON.stringify({ ...meta, id, inbox: { entries: [entry], paused: false } }));
        writeFileSync(join(copy, "chat.jsonl"), readFileSync(join(dir, "chat.jsonl")));
      }
    }
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const recovered = await expectOutcome(outcome);
      t.assertions.assert(recovered.turnId === receipt.turnId && recovered.delivery === receipt.delivery,
        "restart changed the associated turn or its delivery obligation");

      if (outcome === "completed") {
        for (const id of ["s_pending_old_turn", "s_legacy_old_turn", "s_conflicting_turn"]) {
          await t.tools.waitUntil(async () => {
            const snapshot = await opened.client.call({
              type: "session.inputReceipts", payload: { sessionId: id, messageIds: [messageId] },
            });
            const row = snapshot?.type === "sessionInputReceipts" ? snapshot.data.items[0] : undefined;
            return snapshot?.type === "sessionInputReceipts" && snapshot.data.paused === true
              && row?.lookup === "found" && row.delivery === "sent" && row.turnId === null && row.turnOutcome === null;
          }, 15_000);
          const persisted = JSON.parse(readFileSync(join(t.env.workspace, ".genethub", "sessions", id, "meta.json"), "utf8"));
          const [entry] = persisted.inbox.entries;
          t.assertions.assert(entry.receiptExecution?.state === "pending" && entry.turnId === null && entry.recoveryFenced === true,
            "an older or conflicting turn could become authoritative on the next restart");
        }
      }
      if (outcome === "failed") {
        const paused = await opened.client.call({ type: "session.inputReceipts", payload: { sessionId, messageIds: [messageId] } });
        t.assertions.assert(paused?.type === "sessionInputReceipts" && paused.data.paused === true,
          "startup exposed the failed input to automatic redelivery");
        t.assertions.assert(session.journal().filter(entry => entry.event === "prompt").length === 1,
          "the failed input executed again before explicit resume");
        // An explicit human continuation permits the original system input to
        // run again. The controlled Agent's one-time fault has already fired.
        const resume = cli(["session", "send", sessionId, "Continue the original work", "--message-id", "resume.1", "--no-wait"]);
        t.assertions.assert(resume.code === 0, "could not resume the existing paused session");
        const retried = await expectOutcome("completed", receipt.turnId ?? undefined);
        t.assertions.assert(retried.messageId === messageId && retried.delivery === "handled",
          "retry did not bind the original input to its new successful execution");
      }
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  });
}

for (const [association, source] of [
  ["pending", "system"],
  ["pending", "user"],
  ["linked", "system"],
] as const) {
  defineSpecialty({
    id: `specialty.daemon.session-input-receipts-handover-${association}-${source}`,
    title: `Restart respects a ${association} handover for a ${source} input`,
    oracle: "The Agent sees the original prompt before an interrupted snapshot. After restart a confirmed link resumes. For an unresolved handover, ordinary chat and a new system message execute while the original receipt stays unknown.",
    catches: ["ordinary conversation silently replays a held system input", "ordinary conversation silently retires a held user input", "a confirmed interrupted turn never resumes"],
    tags: ["core", "session-read", "recovery-depth"], llm: { default: "none" },
    requiredArtifacts: artifacts,
    productInterfaces: ["session.send", "session.get", "session.inputReceipts", "meta.json on disk"],
    surfaces: ["daemon", "filesystem", "script-agent"],
    expectedDurationMs: 25_000, timeoutMs: 110_000,
  }, async t => {
    const session = await t.flows.branches.openControlledAgentSession({
      openRoot: t.openRoot, lease: t.env, agent: { profile: "normal", delayMs: 4500 },
    });
    const { sessionId } = session;
    const dir = join(t.env.workspace, ".genethub", "sessions", sessionId);
    const metaPath = join(dir, "meta.json");
    const chatPath = join(dir, "chat.jsonl");
    const cli = localGenetCli(t.openRoot, t.env);
    const originalId = "handover.original";
    const send = (id: string, text: string, system = false) =>
      cli(["session", "send", sessionId, text, "--message-id", id, "--no-wait", ...(system ? ["--system"] : [])]);
    const receipts = (client: typeof session.client, messageId: string) =>
      client.call({ type: "session.inputReceipts", payload: { sessionId, messageIds: [messageId] } });
    const snapshot = await (async () => {
      try {
        t.assertions.assert(send(originalId, "Handle the original fixture request", source === "system").code === 0,
          "the original message was not accepted");
        await t.tools.waitUntil(async () => {
          if (!session.journal().some(entry => entry.event === "prompt")) return false;
          const reply = await receipts(session.client, originalId);
          const item = reply?.type === "sessionInputReceipts" ? reply.data.items[0] : undefined;
          return item?.lookup === "found" && item.delivery === "sent" && item.turnId !== null && item.turnOutcome === null;
        }, 15_000);
        const meta = JSON.parse(readFileSync(metaPath, "utf8"));
        const entry = meta.inbox.entries.find((item: { messageId: string }) => item.messageId === originalId);
        if (typeof entry?.turnId !== "string") throw new Error("the control snapshot lacks the accepted turn");
        const turnId = entry.turnId;
        if (association === "pending") {
          delete entry.turnId;
          entry.receiptExecution = { state: "pending" };
        }
        return { meta, turnId, chat: readFileSync(chatPath, "utf8") };
      } finally {
        await session.dispose();
      }
    })();
    writeFileSync(metaPath, JSON.stringify(snapshot.meta));
    writeFileSync(chatPath, snapshot.chat);

    const reopened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const waitCompleted = (id: string, previousTurnId?: string) => t.tools.waitUntil(async () => {
      const receipt = await receipts(reopened.client, id);
      const item = receipt?.type === "sessionInputReceipts" ? receipt.data.items[0] : undefined;
      return item?.lookup === "found" && item.delivery === "handled" && item.turnOutcome === "completed"
        && item.turnId !== previousTurnId;
    }, 20_000);
    try {
      if (association === "linked") {
        await waitCompleted(originalId, snapshot.turnId);
        t.assertions.assert(session.journal().filter(entry => entry.event === "prompt").length === 2,
          "the known interrupted input did not resume once");
        return;
      }
      const held = (receipt: Awaited<ReturnType<typeof receipts>>, paused: boolean) => {
        const item = receipt?.type === "sessionInputReceipts" ? receipt.data.items[0] : undefined;
        return receipt?.type === "sessionInputReceipts" && receipt.data.paused === paused
          && item?.lookup === "found" && item.delivery === "sent" && item.executionEvidence === "unknown"
          && item.turnId === null && item.turnOutcome === null;
      };
      await t.tools.waitUntil(async () => held(await receipts(reopened.client, originalId), true), 15_000);
      t.assertions.assert(send("handover.chat", "What is the current status?").code === 0,
        "ordinary chat was not admitted");
      await waitCompleted("handover.chat");
      t.assertions.assert(send("handover.notice", "Process a separate system notice", true).code === 0,
        "a new system message was not admitted");
      await waitCompleted("handover.notice");
      const original = await receipts(reopened.client, originalId);
      t.assertions.assert(held(original, false), `the held receipt changed during unrelated delivery: ${JSON.stringify(original)}`);
      const summary = await reopened.client.call({ type: "session.get", payload: { sessionId, summaryOnly: true } });
      t.assertions.assert(summary?.type === "session" && summary.data.inputSummary?.error
        && summary.data.inputSummary.pendingMessageIds.includes(originalId),
      "the session lost its visible notice or the original message reference after resuming");
      t.assertions.assert(session.journal().filter(entry => entry.event === "prompt").length === 3,
        "the Agent must receive only the original attempt and the two new inputs");
    } finally {
      reopened.client.close();
      reopened.daemon.stop();
      await reopened.mock.stop();
    }
  });
}

for (const [file, outcome, recovery, suffix] of [
  ["chat.jsonl", "completed", "switch", "chat-write"],
  ["meta.json", "completed", "switch", "meta-write"],
  ["meta.json", "failed", "switch", "failed-meta-write"],
  ["chat.jsonl", "completed", "send", "chat-write"],
  ["meta.json", "failed", "send", "failed-meta-write"],
] as const) {
  defineSpecialty({
    id: `specialty.daemon.session-input-receipts-${recovery}-${suffix}`,
    title: `A ${recovery} recovers the ${outcome} round and receipt after a ${file} write failure`,
    oracle: "A real filesystem error stops terminal persistence. After restoring the file, switching Agent or sending the next durable input commits the original round and receipt once.",
    catches: ["the next user input waits forever behind a pending write", "the round stays running while the receipt is terminal", "a second save produces a second terminal round"],
    tags: ["core", "session-read", "recovery-depth"], llm: { default: "none" },
    requiredArtifacts: artifacts,
    productInterfaces: ["session.send", "session.switchAgent", "session.inputReceipts", "session.rounds", "meta.json on disk"],
    surfaces: ["daemon", "filesystem", "script-agent"],
    expectedDurationMs: 25_000, timeoutMs: 120_000,
  }, async t => {
    const replacement = registerControlledAgent(t.env, { id: "receipt-switch-target", profile: "normal" });
    const session = await t.flows.branches.openControlledAgentSession({
      openRoot: t.openRoot,
      lease: t.env,
      agent: {
        id: "receipt-switch-source",
        profile: outcome === "failed" ? (recovery === "send" ? "turn-failed" : "exit-without-terminal") : "normal",
        once: recovery === "send" && outcome === "failed",
        delayMs: 4500,
      },
    });
    const { client, sessionId } = session;
    const messageId = "receipt.switch";
    const cli = localGenetCli(t.openRoot, t.env);
    const dir = join(t.env.workspace, ".genethub", "sessions", sessionId);
    const path = join(dir, file);
    const backup = path + ".restore";
    let blocked = false;
    let stopped = false;
    const listRounds = async (connection = client) => {
      const page = await connection.call({
        type: "session.rounds", payload: { sessionId, limit: 10, throughRoundId: null, cursor: null },
      });
      if (page?.type !== "sessionRounds") throw new Error("missing round history after save retry");
      return page.data.rounds;
    };
    const switchAgent = () => client.call({
      type: "session.switchAgent",
      payload: { sessionId, target: { agentId: replacement.agentId, runtimeValues: {} } },
    });
    const unblock = () => {
      if (!blocked) return;
      rmSync(path, { recursive: true });
      renameSync(backup, path);
      blocked = false;
    };
    try {
      const sent = cli(["session", "send", sessionId, "Finish before I switch Agents", "--message-id", messageId, "--no-wait"]);
      t.assertions.assert(sent.code === 0, "could not admit the original message");
      const payload = { sessionId, messageIds: [messageId] };
      let turnId: string | null = null;
      await t.tools.waitUntil(async () => {
        const receipt = await client.call({ type: "session.inputReceipts", payload });
        const row = receipt?.type === "sessionInputReceipts" ? receipt.data.items[0] : undefined;
        if (row?.lookup !== "found" || row.delivery !== "sent" || row.turnOutcome !== null) return false;
        turnId = row.turnId;
        return turnId !== null;
      }, 15_000);
      const [original] = await listRounds();
      if (!original || original.outcome !== "running") throw new Error("missing original running round");
      renameSync(path, backup);
      mkdirSync(path);
      blocked = true;
      await t.tools.waitUntil(async () => {
        const summary = await client.call({ type: "session.get", payload: { sessionId, summaryOnly: true } });
        return summary?.type === "session" && summary.data.status === "failed";
      }, 20_000);
      if (outcome === "failed" && recovery === "switch") {
        let rejected = false;
        try {
          await switchAgent();
        } catch (error) {
          if (!(error instanceof ProtocolError_)) throw error;
          rejected = true;
        }
        t.assertions.assert(rejected, "switch unexpectedly succeeded with the second metadata write still blocked");
      }
      const beforeRetryMs = Date.now();
      unblock();

      if (recovery === "switch") {
        const switched = await switchAgent();
        t.assertions.assert(switched?.type === "session" && switched.data.agentId === replacement.agentId,
          "Agent switch did not recover the pending save");
      } else {
        const sent = cli(["session", "send", sessionId, "Check the result", "--message-id", "receipt.followup", "--no-wait"]);
        t.assertions.assert(sent.code === 0, "the next durable send was not accepted");
        await t.tools.waitUntil(async () => {
          const next = await client.call({
            type: "session.inputReceipts", payload: { sessionId, messageIds: ["receipt.followup"] },
          });
          const item = next?.type === "sessionInputReceipts" ? next.data.items[0] : undefined;
          return item?.lookup === "found" && item.delivery === "handled" && item.turnOutcome === "completed";
        }, 25_000).catch(async error => {
          const snapshot = await client.call({ type: "session.get", payload: { sessionId, summaryOnly: true } });
          throw new Error(`the follow-up did not complete: ${JSON.stringify(snapshot?.type === "session" ? snapshot.data.inputSummary : snapshot)}`, { cause: error });
        });
      }
      const reply = await client.call({ type: "session.inputReceipts", payload });
      const row = reply?.type === "sessionInputReceipts" ? reply.data.items[0] : undefined;
      const paused = outcome === "failed" && recovery === "switch";
      t.assertions.assert(row?.lookup === "found" && row.delivery === (paused ? "sent" : "handled")
        && row.turnId === turnId && row.turnOutcome === outcome
        && reply?.type === "sessionInputReceipts" && reply.data.paused === paused,
      "terminal persistence lost the original receipt or changed the expected pause");
      const rounds = await listRounds();
      const final = rounds.find(round => round.roundId === original.roundId);
      t.assertions.assert(rounds.length === (recovery === "send" ? 2 : 1) && final?.outcome === outcome
        && final.endedAtMs >= original.startedAtMs && final.endedAtMs <= beforeRetryMs,
      `the original round was lost or settled at the wrong time: ${JSON.stringify(rounds)}`);
      const terminalRows = readFileSync(join(dir, "chat.jsonl"), "utf8").split("\n").filter(Boolean)
        .map(line => JSON.parse(line)).filter(row => row.t === "round" && row.round.roundId === original.roundId && row.round.outcome);
      t.assertions.assert(terminalRows.length === 1, "terminal writes settled the same round more than once");
      t.assertions.assert(session.journal().filter(entry => entry.event === "prompt").length === (recovery === "send" ? 2 : 1),
        "the original input was replayed or the follow-up did not execute exactly once");
      if (outcome === "failed") {
        await session.dispose();
        stopped = true;
        const reopened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
        try {
          t.assertions.assert(isDeepStrictEqual(await listRounds(reopened.client), rounds),
            "the failed round and end timestamp changed after daemon restart");
        } finally {
          reopened.client.close();
          reopened.daemon.stop();
          await reopened.mock.stop();
        }
      }
    } finally {
      unblock();
      if (!stopped) await session.dispose();
    }
  });
}
