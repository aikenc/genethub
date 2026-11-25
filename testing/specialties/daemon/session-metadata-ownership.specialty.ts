import { mkdirSync, readFileSync, renameSync, rmdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { SessionPageResult, SessionSummary } from "@genehub/proto";
import type { WebSocketLike } from "@genehub/workbench/client";
import { WebSocket } from "ws";
import { act, defineSpecialty, parseJson, runGenetAsync } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.daemon.session-metadata.confirmed-commit",
  title: "Session metadata has one confirmed value across edits, failure, and restart",
  oracle: "CLI inspection, detail and directory agree after overlapping edits, a lost response and retry, a real failed file replacement, restart, and external reconciliation.",
  catches: ["failed persistence publishes a draft", "retry advances the published version", "a parallel edit is lost", "warm detail or CLI inspection ignores external facts"],
  tags: ["core", "daemon", "state-machine-depth"],
  llm: { default: "none" },
  expectedDurationMs: 30_000,
  timeoutMs: 100_000,
  resources: { environments: 1, cpu: 1, memoryMb: 1024, io: 1, browser: 0 },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  surfaces: ["daemon", "workbench-client", "tcp", "genet-cli"],
  productInterfaces: ["session.updateMeta", "session.summary", "session.page", "session.drafts.edit", "session.drafts", "genet-cli"],
}, async t => {
  const open = () => t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let opened = await open();
  const stop = async () => {
    opened.client.close();
    opened.daemon.stop();
    await opened.mock.stop();
  };
  try {
    const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
    const readDetail = () => opened.client.readScope("session.summary", { sessionId });
    const inspectTitle = async () => {
      const result = await runGenetAsync(opened.daemon.genet, ["session", "inspect", sessionId], opened.daemon.env);
      if (result.code !== 0) throw Error(result.stderr || result.stdout);
      const inspected = parseJson(result.stdout) as { type: string; data: { inspection: { summary: SessionSummary } } };
      t.assertions.assert(inspected.type === "session.inspect", "CLI returned the wrong inspection shape");
      return inspected.data.inspection.summary.title;
    };
    const page = async () => {
      const [result] = await opened.client.readScope<SessionPageResult[]>("session.page", {
        requests: [{ workspaceId: opened.workspaceId, limit: 20 }],
        includeArchived: true,
      });
      const found = result?.rows.find(row => row.summary.id === sessionId);
      if (!found) throw Error(result?.error ?? "missing confirmed session row");
      return found;
    };
    const original = await page();
    const title = "Confirmed metadata";
    let socket: WebSocket | undefined;
    const caller = await t.flows.main.openSecondClient(opened, "metadata-lost-reply", {
      socketFactory(url) {
        socket = new WebSocket(url);
        return socket as unknown as WebSocketLike;
      },
    });
    try {
      if (!socket) throw Error("missing caller transport");
      socket.pause();
      let consumed = false;
      const lost = act(caller, "session.updateMeta", { sessionId, title })
        .then(() => { consumed = true; });
      void lost.catch(() => {});
      await act(opened.client, "session.updateMeta", { sessionId, archived: true });
      await t.tools.waitUntil(async () => {
        const summary = await readDetail();
        return summary.title === title && summary.archived;
      }, 10_000);
      t.assertions.assert(!consumed, "fault missed the actual rename response");
      caller.close();
      await Promise.allSettled([lost]);
    } finally {
      socket?.resume();
      caller.close();
    }

    const confirmed = await page();
    t.assertions.assert(confirmed.summary.title === title && confirmed.summary.archived && confirmed.version !== original.version,
      "the directory lost a parallel edit or the first version update");
    const retry = await act(opened.client, "session.updateMeta", { sessionId, title });
    t.assertions.assert(retry.title === title && retry.archived && (await page()).version === confirmed.version,
      "an identical retry changed the confirmed metadata version");

    const meta = join(opened.workspaceRoot, ".genethub", "sessions", sessionId, "meta.json");
    const originalMeta = meta + ".previous";
    renameSync(meta, originalMeta);
    mkdirSync(meta);
    try {
      const [rejected] = await Promise.allSettled([
        act(opened.client, "session.updateMeta", { sessionId, title: "Must never publish" }),
      ]);
      t.assertions.assert(rejected?.status === "rejected", "metadata was acknowledged after file replacement failed");
      const same = await readDetail();
      t.assertions.assert(same.title === title && same.archived && await inspectTitle() === title,
        "failed file replacement changed confirmed detail or CLI inspection");
    } finally {
      rmdirSync(meta);
      renameSync(originalMeta, meta);
    }
    t.assertions.assert((await page()).version === confirmed.version, "failed replacement advanced the directory version");

    await stop();
    opened = await open();
    const restarted = await page();
    t.assertions.assert(restarted.version === confirmed.version && (await readDetail()).title === title,
      "the daemon rebuilt a different value or content version after restart");

    let observed: SessionSummary | undefined;
    const watch = opened.client.watchScope("session.summary", { query: { sessionId } });
    let observedVersion: unknown;
    const unsubscribe = watch.subscribe((summary, _initial, objects) => {
      observed = summary;
      const observation = objects?.get("catalog.revision");
      observedVersion = Array.isArray(observation) ? observation[1] : undefined;
    });
    try {
      await watch.ready();
      const external = JSON.parse(readFileSync(meta, "utf8"));
      external.title = "Observed durable title";
      writeFileSync(meta + ".next", JSON.stringify(external), { mode: 0o600 });
      renameSync(meta + ".next", meta);
      await t.tools.waitUntil(() => observed?.title === external.title, 20_000);
      const reconciled = await page();
      t.assertions.assert(reconciled.summary.title === external.title && reconciled.version !== confirmed.version &&
        reconciled.version === observedVersion && await inspectTitle() === external.title,
        "CLI inspection, live detail and directory did not reconcile the same external value");
      await act(opened.client, "session.drafts.edit", {
        sessionId, operation: "save",
        draft: { id: "confirmed-edit", text: "Initial draft", attachments: [] }, nameSession: false,
      });
      t.assertions.assert((await page()).summary.title === external.title,
        "saving a draft restored the live copy's earlier title");
      const withDraft = JSON.parse(readFileSync(meta, "utf8"));
      withDraft.drafts[0].text = "Externally revised";
      writeFileSync(meta + ".next", JSON.stringify(withDraft), { mode: 0o600 });
      renameSync(meta + ".next", meta);
      const drafts = () => opened.client.readScope("session.drafts", { sessionId });
      await t.tools.waitUntil(async () => (await drafts())[0]?.text === "Externally revised", 20_000);
      await act(opened.client, "session.updateMeta", { sessionId, archived: false });
      t.assertions.assert(!(await page()).summary.archived && (await drafts())[0]?.text === "Externally revised",
        "unarchiving restored the live copy's earlier draft");
    } finally {
      unsubscribe();
    }
  } finally {
    await stop();
  }
});
