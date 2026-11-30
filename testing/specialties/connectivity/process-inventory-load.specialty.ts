import { mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import type { BackgroundProcess } from "@genehub/proto";
import { act, readAllSessions, defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.process-inventory.concurrent-live-descendants",
  title: "Concurrent process observers preserve actual live ownership across a hundred projects",
  oracle: "Eight real built-in Agents leave real OS descendants alive; concurrent global and scoped inventories retain each original PID/session/workspace while conversation reads complete, and the subscribed inventory shows creation and native exit without a fresh client request before another native turn succeeds.",
  catches: ["empty process inventory makes catalog load falsely easy", "process ownership rescans unrelated projects for every observer", "scoped inventories borrow another project's processes", "retained inventory survives an externally exited descendant or successful cleanup"],
  tags: ["core", "processes", "session-catalog", "process-inventory-load"],
  llm: { default: "mock" }, expectedDurationMs: 60000, timeoutMs: 240000,
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  resources: { environments: 1, cpu: 4, memoryMb: 4096, io: 2, browser: 0 },
  surfaces: ["daemon", "agent", "filesystem", "workbench-client"],
  productInterfaces: ["workspace.open", "session.create", "session.send", "session.list", "processes", "process.stop", "Client.watchScope"],
}, async t => {
  const o = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const projects = [{ id: o.workspaceId, root: t.env.workspace }];
  const owners: Array<{ id: string; workspace: string; pid: number; events: Array<{ type?: string; raw: unknown }> }> = [];
  let watched: BackgroundProcess[] | undefined;
  let watchError: string | undefined;
  const watchFrames: Array<{ version: string; reset: boolean; complete: boolean; first: boolean; initial: boolean; bytes: number }> = [];
  const processWatch = o.client.watchScope("processes", {
    onError: error => { watchError = error; },
    onPublication: ({ batch, bytes, first }, initial) => {
      watchFrames.push({ version: batch.version, reset: batch.reset, complete: batch.complete, first, initial, bytes });
    },
  });
  const unwatch = processWatch.subscribe(rows => { watched = rows; });
  void processWatch.ready().catch(error => {
    watchError ??= error instanceof Error ? error.message : String(error);
  });
  try {
    try {
      await t.tools.waitUntil(() => watched !== undefined, 10000);
    } catch (error) {
      throw new Error("initial process watch snapshot was not confirmed" +
        (watchError ? ": " + watchError : "") + "; frames=" + JSON.stringify(watchFrames), { cause: error });
    }
    t.assertions.assert(watched!.length === 0, "initial process snapshot was not empty");
    await t.flows.main.configureMockProvider(o.client, o.mock);
    for (let i = 1; i < 100; i++) {
      const root = join(t.env.root, "inventory-project-" + i); mkdirSync(root);
      const opened = await act(o.client, "workspace.open", { root });
      if (!opened) throw Error("inventory project did not open");
      projects.push({ id: opened.id, root });
    }
    for (const project of projects.slice(0, 8)) {
      const id = await t.flows.main.createBuiltinSession(o.client, project.id);
      const events = await t.flows.main.attachEventLog(o.client, id);
      o.mock.script({ tool: { name: "bash", arguments: {
        command: "sleep 150 > /dev/null 2>&1 & echo $! > inventory-child.pid",
      } } }, { text: "The background waiter is running." });
      await t.flows.main.sendPrompt(o.client, id, "Start one background waiter and finish this turn while it remains alive.");
      await t.tools.waitUntil(() => events.some(e => e.type === "turnCompleted"), 45000);
      const pid = Number(readFileSync(join(project.root, "inventory-child.pid"), "utf8").trim());
      t.assertions.assert(Number.isInteger(pid) && pid > 0, "native Agent did not write its real descendant PID");
      process.kill(pid, 0);
      owners.push({ id, workspace: project.id, pid, events });
    }
    const isOwner = (row: BackgroundProcess, owner: (typeof owners)[number]) =>
      row.pid === owner.pid && row.sessionId === owner.id && row.workspaceId === owner.workspace;
    await t.tools.waitUntil(() => owners.every(owner => watched?.some(row => isOwner(row, owner))), 15000);
    const samples: number[] = [];
    // An existing registry directory with no registered applications must
    // still preserve actual Agent descendants without a second OS census.
    mkdirSync(join(t.env.data, "service-previews"), { recursive: true });
    for (let round = 0; round < 6; round++) {
      const start = performance.now();
      const global = Array.from({ length: 20 }, () => o.client.readScope<import("@genehub/proto").BackgroundProcess[]>("processes"));
      const scoped = owners.map(owner => o.client.readScope<import("@genehub/proto").BackgroundProcess[]>("processes", { workspaceId: owner.workspace }));
      const catalogs = Array.from({ length: 10 }, () => readAllSessions(o.client, null, true));
      const [inventories, subsets, lists] = await Promise.all([Promise.all(global), Promise.all(scoped), Promise.all(catalogs)]);
      t.assertions.assert(inventories.every(reply => Array.isArray(reply) && owners.every(owner => reply.some(p => p.pid === owner.pid && p.sessionId === owner.id && p.workspaceId === owner.workspace))), "global inventory lost a real native descendant or its execution owner");
      t.assertions.assert(subsets.every((reply, i) => Array.isArray(reply) && reply.some(p => p.pid === owners[i]!.pid && p.sessionId === owners[i]!.id) && reply.every(p => p.workspaceId === owners[i]!.workspace)), "scoped inventory was empty or included another project");
      t.assertions.assert(lists.every(reply => Array.isArray(reply) && owners.every(owner => reply.some(s => s.id === owner.id && s.workspaceId === owner.workspace))), "inventory observers starved or corrupted conversation reads");
      samples.push(Math.round(performance.now() - start));
      t.assertions.assert(samples.at(-1)! < 5000, "concurrent process/catalog batch exceeded five seconds: " + samples.at(-1));
      await new Promise(resolve => setTimeout(resolve, 500));
    }
    const independent = owners.at(-1)!;
    const exitAt = performance.now();
    process.kill(independent.pid, "SIGTERM");
    await t.tools.waitUntil(() => !watched!.some(row => isOwner(row, independent)), 4000);
    t.note(JSON.stringify({ nativeExitMs: Math.round(performance.now() - exitAt) }));
    for (const owner of owners) await act(o.client, "process.stop", { sessionId: owner.id });
    await t.tools.waitUntil(() => !watched!.some(row => owners.some(owner => isOwner(row, owner))), 15000);
    const after = await o.client.readScope<import("@genehub/proto").BackgroundProcess[]>("processes");
    t.assertions.assert(Array.isArray(after) && !after.some(p => owners.some(owner => owner.pid === p.pid)), "completed cleanup reused an old in-flight inventory");
    o.mock.script({ text: "Continued after cleanup." });
    await t.flows.main.sendPrompt(o.client, owners[0]!.id, "Record one more observation after the background waiter ended.");
    await t.tools.waitUntil(() => owners[0]!.events.filter(e => e.type === "turnCompleted").length === 2, 15000);
    t.note(JSON.stringify({ projects: projects.length, nativeOwners: owners.length, actualDescendants: owners.length, processObservers: 28, catalogReaders: 10, rounds: samples.length, batchMs: samples, subscriptionCreateAndCleanup: true, cleanupFresh: true, agentContinued: true }));
  } finally { unwatch(); o.client.close(); o.daemon.stop(); await o.mock.stop(); }
});
