import type { SessionCreationReceipt, Settings } from "@genehub/proto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import type { WebSocketLike } from "@genehub/workbench/client";
import { WebSocket } from "ws";

import { readAllSessions, act, defineSpecialty, parseJson, runGenetAsync, type CaseContext } from "../../framework/public.ts";

type Opened = Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>;

function stateCase(id: string, title: string, oracle: string, catches: string[], run: (t: CaseContext, opened: Opened) => Promise<void>): void {
  defineSpecialty({
    id: `specialty.daemon.state-machine.${id}`,
    title,
    oracle,
    catches,
    tags: ["core", "daemon", "state-machine-depth"],
    llm: { default: "none" },
    expectedDurationMs: 20_000,
    timeoutMs: 120_000,
    resources: { environments: 1, cpu: 1, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client", "daemon-protocol"],
  }, async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await run(t, opened);
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  });
}

async function sessions(opened: Opened, includeArchived: boolean) {
  const reply = await readAllSessions(opened.client, opened.workspaceId, includeArchived);
  if (!Array.isArray(reply)) throw new Error(`session.list returned ${typeof reply}`);
  return reply;
}

stateCase("workspace-unicode-rename", "Workspace names preserve full Unicode", "a second client sees the exact Unicode name on the same workspace id", ["name encoding loss", "rename creates replacement identity"], async (t, opened) => {
  const name = "工程 Δ 🧬 e\u0301";
  await opened.client.call({ type: "workspace.rename", payload: { workspaceId: opened.workspaceId, name } });
  const observer = await t.flows.main.openSecondClient(opened, "unicode-workspace-observer");
  try {
    const reply = await observer.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    const found = Array.isArray(reply) ? reply.find((item) => item.id === opened.workspaceId) : undefined;
    t.assertions.assert(found?.name === name, `renamed workspace changed: ${JSON.stringify(found)}`);
  } finally { observer.close(); }
});

stateCase("workspace-rename-idempotent", "Repeating the same workspace rename is idempotent", "three identical renames leave exactly one workspace with the original id", ["duplicate registration", "id changes on no-op rename"], async (t, opened) => {
  for (let index = 0; index < 3; index += 1) await opened.client.call({ type: "workspace.rename", payload: { workspaceId: opened.workspaceId, name: "stable-name" } });
  const reply = await opened.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
  const matches = Array.isArray(reply) ? reply.filter((item) => item.id === opened.workspaceId) : [];
  t.assertions.assert(matches.length === 1 && matches[0]?.name === "stable-name", `workspace duplicated: ${JSON.stringify(matches)}`);
});

stateCase("session-unicode-rename", "Session titles preserve full Unicode", "session.get returns the exact title and unchanged id", ["title normalization", "emoji truncation", "rename remaps id"], async (t, opened) => {
  const id = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
  const title = "会话 Ελληνικά 🧬 e\u0301";
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, title } });
  const reply = await opened.client.readObject<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: id });
  t.assertions.assert(Boolean(reply?.summary?.id) && reply.summary.id === id && reply.summary.title === title, `title changed: ${JSON.stringify(reply)}`);
});

stateCase("session-last-rename-wins", "Sequential session renames converge to the final value", "both clients observe only the third title for the same id", ["stale rename wins", "client cache diverges"], async (t, opened) => {
  const id = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
  for (const title of ["first", "second", "third"]) await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, title } });
  const observer = await t.flows.main.openSecondClient(opened, "last-rename-observer");
  try {
    const reply = await observer.readObject<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: id });
    t.assertions.assert(Boolean(reply?.summary?.id) && reply.summary.title === "third", `last rename lost: ${JSON.stringify(reply)}`);
  } finally { observer.close(); }
});

stateCase("archive-idempotent", "Archiving an already archived session is idempotent", "two archive=true calls leave one hidden session that appears once with includeArchived", ["duplicate archived entries", "second archive toggles state"], async (t, opened) => {
  const id = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, archived: true } });
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, archived: true } });
  t.assertions.assert(!(await sessions(opened, false)).some((item) => item.id === id), "archived session remained live");
  t.assertions.assert((await sessions(opened, true)).filter((item) => item.id === id).length === 1, "archive duplicated session");
});

stateCase("unarchive-idempotent", "Restoring an already live session is idempotent", "two archive=false calls leave exactly one live session", ["duplicate live entries", "false toggles to archived"], async (t, opened) => {
  const id = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, archived: false } });
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, archived: false } });
  t.assertions.assert((await sessions(opened, false)).filter((item) => item.id === id).length === 1, "unarchive duplicated or hid session");
});

stateCase("delete-archived-session", "An archived session can be permanently deleted", "the id disappears from both filtered and inclusive lists", ["delete ignores archived records", "tombstone remains listable"], async (t, opened) => {
  const id = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, archived: true } });
  await opened.client.call({ type: "session.delete", payload: { sessionId: id } });
  t.assertions.assert(!(await sessions(opened, false)).some((item) => item.id === id), "deleted archive appeared live");
  t.assertions.assert(!(await sessions(opened, true)).some((item) => item.id === id), "deleted archive remained inclusive");
});

stateCase("ten-session-identities-unique", "A burst of session creation produces unique durable identities", "ten creates yield ten distinct ids all present exactly once", ["id collision", "create acknowledgement before registry insert"], async (t, opened) => {
  const ids = await Promise.all(Array.from({ length: 10 }, () => t.flows.main.createBuiltinSession(opened.client, opened.workspaceId)));
  t.assertions.assert(new Set(ids).size === ids.length, `duplicate ids: ${JSON.stringify(ids)}`);
  const listed = await sessions(opened, true);
  for (const id of ids) t.assertions.assert(listed.filter((item) => item.id === id).length === 1, `id not listed once: ${id}`);
});

stateCase("empty-file-roundtrip", "An empty file is a real persisted file", "file.write creates a zero-byte path distinguishable from absence", ["empty write treated as delete", "ack before file creation"], async (t, opened) => {
  await opened.client.call({ type: "file.edit", payload: { kind: "file", workspaceId: opened.workspaceId, path: `${opened.rootHandle}/empty.txt`, content: "" } });
  const disk = path.join(opened.workspaceRoot, "empty.txt");
  t.assertions.assert(existsSync(disk) && readFileSync(disk).byteLength === 0, "empty file absent or nonempty");
});

stateCase("overwrite-truncates", "Overwriting with shorter content truncates old bytes", "a long file overwritten by x contains exactly one byte", ["stale suffix retained", "append used instead of replace"], async (t, opened) => {
  const target = `${opened.rootHandle}/truncate.txt`;
  await opened.client.call({ type: "file.edit", payload: { kind: "file", workspaceId: opened.workspaceId, path: target, content: "long-content-that-must-go" } });
  await opened.client.call({ type: "file.edit", payload: { kind: "file", workspaceId: opened.workspaceId, path: target, content: "x" } });
  t.assertions.fileEquals(opened.workspaceRoot, "truncate.txt", "x");
});

stateCase("mkdir-existing-preserved", "Creating an existing directory fails without damaging it", "the second mkdir is refused while the directory and its sentinel remain intact", ["second mkdir deletes contents", "existing directory replaced", "duplicate create silently acknowledged"], async (t, opened) => {
  const disk = path.join(opened.workspaceRoot, "stable-dir");
  const remote = `${opened.rootHandle}/stable-dir`;
  await opened.client.call({ type: "file.edit", payload: { kind: "folder", workspaceId: opened.workspaceId, path: remote } });
  writeFileSync(path.join(disk, "sentinel"), "keep");
  let refused = false;
  try {
    await opened.client.call({ type: "file.edit", payload: { kind: "folder", workspaceId: opened.workspaceId, path: remote } });
  } catch {
    refused = true;
  }
  t.assertions.assert(refused, "duplicate mkdir was silently accepted");
  t.assertions.assert(readFileSync(path.join(disk, "sentinel"), "utf8") === "keep", "second mkdir changed contents");
});

stateCase("copy-preserves-source", "Copy duplicates bytes without changing the source", "source and destination both contain the exact multiline payload", ["copy implemented as move", "source truncated", "destination differs"], async (t, opened) => {
  writeFileSync(path.join(opened.workspaceRoot, "source.txt"), "one\ntwo\n");
  await opened.client.call({ type: "file.edit", payload: { kind: "transfer", workspaceId: opened.workspaceId, from: `${opened.rootHandle}/source.txt`, to: `${opened.rootHandle}/copy.txt` } });
  t.assertions.fileEquals(opened.workspaceRoot, "source.txt", "one\ntwo\n");
  t.assertions.fileEquals(opened.workspaceRoot, "copy.txt", "one\ntwo\n");
});

stateCase("move-preserves-bytes", "Move transfers exact bytes and removes only the source", "destination matches a binary-safe text payload and source is absent", ["move becomes copy", "move rewrites content"], async (t, opened) => {
  const payload = "α\nβ\n🧬\n";
  writeFileSync(path.join(opened.workspaceRoot, "before.txt"), payload);
  await opened.client.call({ type: "file.edit", payload: { kind: "transfer", moveSource: true, workspaceId: opened.workspaceId, from: `${opened.rootHandle}/before.txt`, to: `${opened.rootHandle}/after.txt` } });
  t.assertions.assert(!existsSync(path.join(opened.workspaceRoot, "before.txt")), "move kept source");
  t.assertions.fileEquals(opened.workspaceRoot, "after.txt", payload);
});

stateCase("bulk-delete-mixed-tree", "Bulk delete removes files and a populated directory together", "all requested paths disappear while an unrequested sibling survives", ["directory deletion partial", "bulk loop stops early", "sibling over-deleted"], async (t, opened) => {
  mkdirSync(path.join(opened.workspaceRoot, "tree", "nested"), { recursive: true });
  writeFileSync(path.join(opened.workspaceRoot, "tree", "nested", "a.txt"), "a");
  writeFileSync(path.join(opened.workspaceRoot, "single.txt"), "single");
  writeFileSync(path.join(opened.workspaceRoot, "keep.txt"), "keep");
  await opened.client.call({ type: "file.edit", payload: { kind: "remove", workspaceId: opened.workspaceId, paths: [`${opened.rootHandle}/tree`, `${opened.rootHandle}/single.txt`] } });
  t.assertions.assert(!existsSync(path.join(opened.workspaceRoot, "tree")) && !existsSync(path.join(opened.workspaceRoot, "single.txt")), "requested paths survived");
  t.assertions.fileEquals(opened.workspaceRoot, "keep.txt", "keep");
});

stateCase("parallel-read-snapshot-consistent", "Parallel clients read one converged session snapshot", "eight simultaneous gets return the same id and title", ["per-client stale cache", "concurrent read mutates snapshot"], async (t, opened) => {
  const id = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
  await opened.client.call({ type: "session.updateMeta", payload: { sessionId: id, title: "converged" } });
  const replies = await Promise.all(Array.from({ length: 8 }, () => opened.client.readObject<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: id })));
  t.assertions.assert(replies.every((reply) => reply?.summary.id === id && reply.summary.title === "converged"), `snapshots diverged: ${JSON.stringify(replies)}`);
});

defineSpecialty({
  id: "specialty.daemon.state-machine.creation-receipt-after-route-change",
  title: "A lost Session creation reply can be checked after its route is disabled",
  oracle: "After a lost authenticated response, the registered receipt view and a replay of the action both identify the original Session with the Agent route disabled. Changing the inputs is refused.",
  catches: ["a lost reply duplicates a durable Session", "replaying a committed operation checks current routing", "a changed payload reuses the same operation ID"],
  tags: ["core", "daemon", "state-machine-depth"], llm: { default: "none" },
  expectedDurationMs: 15_000, timeoutMs: 90_000,
  resources: { environments: 1, cpu: 1, memoryMb: 1024, io: 1, browser: 0 },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  surfaces: ["daemon", "workbench-client", "tcp"],
  productInterfaces: ["session.create", "session.creationReceipt", "session.list", "settings.setAgentPreferences"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  try {
    let socket: WebSocket | undefined;
    const initiator = await t.flows.main.openSecondClient(opened, "creation-lost-reply", {
      socketFactory(url) {
        socket = new WebSocket(url);
        return socket as unknown as WebSocketLike;
      },
    });
    const creationArgs = {
      workspaceId: opened.workspaceId, creationId: "creation-receipt-once",
      agentId: "genet", modelId: "deepseek/deepseek-v4-flash", modeId: null,
      cwd: null, title: "Durable receipt can be rediscovered",
    };
    const receipt = (args = creationArgs) =>
      opened.client.readObject<SessionCreationReceipt | null>("session.creationReceipt", args);
    try {
      if (!socket) throw Error("missing authenticated caller socket");
      t.assertions.assert(await receipt() === null, "read exposed a creation before it was committed");
      socket.pause();
      let replyConsumed = false;
      const creation = act(initiator, "session.create", creationArgs).then(reply => {
        replyConsumed = true;
        return reply;
      });
      void creation.catch(() => {});
      let committedId = "";
      await t.tools.waitUntil(async () => {
        const rows = await sessions(opened, true);
        committedId = rows.find(row => row.title === creationArgs.title)?.id ?? "";
        return Boolean(committedId);
      }, 10_000);
      t.assertions.assert(!replyConsumed, "fault missed the action response");
      initiator.close();
      await Promise.allSettled([creation]);
      const before = await opened.client.readObject<Settings>("settings");
      const settings = await opened.client.call({
        type: "settings.setAgentPreferences",
        payload: { preferences: {
          runtimes: {}, ...before.agentPreferences,
          disabledAgentIds: [...(before.agentPreferences?.disabledAgentIds ?? []), "genet"],
        } },
      });
      t.assertions.assert(settings?.type === "ack", "could not disable the original route");
      const committed = await receipt();
      t.assertions.assert(committed?.sessionId === committedId && committed.workspaceId === opened.workspaceId,
        "the receipt view did not identify the commit after its route was disabled");
      const retried = await act(opened.client, "session.create", creationArgs);
      t.assertions.assert(retried?.type === "session" && retried.data.id === committedId,
        "a confirmed commit could not be retrieved after its route was disabled");
      for (const change of [{ title: "different payload" }, { creationId: "new-action-on-disabled-route" }]) {
        let denied = false;
        try { await act(opened.client, "session.create", { ...creationArgs, ...change }); }
        catch { denied = true; }
        t.assertions.assert(denied, "reused parameters or a new disabled action was accepted");
      }
      await receipt({ ...creationArgs, title: "different payload" }).then(
        () => { throw Error("a receipt lookup accepted different inputs for the same operation"); },
        () => {},
      );
      t.assertions.assert(await receipt({ ...creationArgs, creationId: "unknown-operation" }) === null,
        "an unknown operation returned a receipt");
      const after = await sessions(opened, true);
      t.assertions.assert(after.length === 1 && after[0]?.id === committedId,
        "creation retry or failure produced an extra durable Session");
    } finally {
      socket?.resume();
      initiator.close();
    }
  } finally {
    opened.client.close();
    opened.daemon.stop();
    await opened.mock.stop();
  }
});

defineSpecialty({
  id: "specialty.daemon.state-machine.space-action-receipt",
  title: "A lost AgentSpace configuration reply survives restart",
  oracle: "A competing write cannot overwrite a committed revision. Replaying the original action after restart returns its committed revision even after a later write. Reusing the same ID with different arguments is rejected.",
  catches: ["lost durable receipt", "historical receipt returns current state", "lost reply re-executes registration", "conflicting use of an action ID"],
  tags: ["core", "daemon", "state-machine-depth"], llm: { default: "none" },
  expectedDurationMs: 20_000, timeoutMs: 90_000,
  resources: { environments: 1, cpu: 1, memoryMb: 1024, io: 1, browser: 0 },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  surfaces: ["daemon", "workbench-client", "tcp"],
  productInterfaces: ["agentSpace.configure", "agentSpace.receipt", "workspace.list", "genet daemon"],
}, async t => {
  let opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const stop = async () => {
    opened.client.close();
    opened.daemon.stop();
    await opened.mock.stop();
  };
  const state = async () => {
    const reply = await opened.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    return Array.isArray(reply)
      ? reply.find(row => row.id === opened.workspaceId)?.agentSpace : undefined;
  };
  const request = {
    type: "agentSpace.configure" as const,
    payload: {
      workspaceId: opened.workspaceId, expectedRevision: 0, actionId: "space-receipt",
      operation: { kind: "setLifecycle" as const, lifecycle: "persistent" },
    },
  };
  try {
    let socket: WebSocket | undefined;
    const writer = await t.flows.main.openSecondClient(opened, "configuration-lost-reply", {
      socketFactory(url) {
        socket = new WebSocket(url);
        return socket as unknown as WebSocketLike;
      },
    });
    try {
      if (!socket) throw Error("missing authenticated caller socket");
      socket.pause();
      let consumed = false;
      const lost = writer.call(request).then(reply => { consumed = true; return reply; });
      void lost.catch(() => {});
      await t.tools.waitUntil(async () => (await state())?.revision === 1, 10_000);
      t.assertions.assert(!consumed, "the caller received the supposedly lost reply");
      writer.close();
      await Promise.allSettled([lost]);
    } finally {
      socket?.resume();
      writer.close();
    }

    const competitor = await t.flows.main.openSecondClient(opened, "competing-configuration");
    try {
      const change = (actionId: string, lifecycle: string) => ({
        ...request, payload: { ...request.payload, actionId, expectedRevision: 1,
          operation: { kind: "setLifecycle" as const, lifecycle } },
      });
      const replies = await Promise.allSettled([
        opened.client.call(change("new-revision-a", "pooled")),
        competitor.call(change("new-revision-b", "persistent")),
      ]);
      t.assertions.assert(replies.filter(reply => reply.status === "fulfilled").length === 1,
        "two connections committed the same previous revision");
    } finally {
      competitor.close();
    }
    const latest = await state();
    t.assertions.assert(latest?.revision === 2, "competing writes did not leave exactly one newer revision");
    await stop();
    opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const receipt = await opened.client.readObject<import("@genehub/proto").WorkspaceInfo | null>("agentSpace.receipt", {
      workspaceId: opened.workspaceId, actionId: request.payload.actionId,
    });
    t.assertions.assert(receipt?.agentSpace?.revision === 1 && receipt.agentSpace.lifecycle === "persistent",
      "reading the saved receipt after restart did not return the original registration");
    t.assertions.assert(await opened.client.readObject("agentSpace.receipt", {
      workspaceId: opened.workspaceId, actionId: "not-a-committed-action",
    }) === null, "an unknown receipt looked committed");
    const { workspaceId, actionId, operation, expectedRevision } = request.payload;
    const cli = (args: string[]) => runGenetAsync(opened.daemon.genet, args, opened.daemon.env);
    const synced = await cli(["sync", "agentSpace.receipt", "--query", JSON.stringify({workspaceId, actionId})]);
    const fromSync = parseJson(synced.stdout) as { type?: string; data?: {receipt?: {agentSpace?: {revision?: number}}} };
    t.assertions.assert(synced.code === 0 && fromSync.type === "sync" && fromSync.data?.receipt?.agentSpace?.revision === 1,
      "generic sync could not retrieve the committed AgentSpace receipt");
    const replay = await cli(["call", "agentSpace.configure", "--args", JSON.stringify({workspaceId, operation}),
      "--if-token", String(expectedRevision), "--op-id", actionId]);
    const fromCall = parseJson(replay.stdout) as {type?: string; data?: {agentSpace?: {revision?: number; lifecycle?: string}}};
    t.assertions.assert(replay.code === 0 && fromCall.type === "workspace" && fromCall.data?.agentSpace?.revision === 1
      && fromCall.data.agentSpace.lifecycle === "persistent", "generic call did not return the original registration");
    const [conflict] = await Promise.allSettled([opened.client.call({
      ...request, payload: { ...request.payload, operation: { kind: "setLifecycle", lifecycle: "pooled" } },
    })]);
    t.assertions.assert(conflict?.status === "rejected" && String(conflict.reason).includes("bound to a different request"),
      "the daemon accepted a different request under the saved action ID");
    t.assertions.assert((await state())?.revision === 2, "receipt reads modified the newer registration");
  } finally {
    await stop();
  }
});
