// A Space tree is a directory with `agent-space.genet.json` files, nothing more.
// A script (or a person) lays one down under `<data>/spaces/`, and the daemon
// has to treat it as the project it describes: the child Spaces are registered
// under their parent, a session starts where the descriptor says (`agentCwd`)
// and not at the root, and a session that another session started is marked so
// the default conversation list can leave it out. These cases drive the shipped
// daemon; only the LLM endpoint is replaced.

import { existsSync, mkdirSync, readFileSync, realpathSync, renameSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import path from "node:path";
import { randomBytes } from "node:crypto";

import {
  defineSpecialty,
  hideHostAgentClis,
  seedScriptAgentRuntime,
  type CaseContext,
} from "../../framework/public.ts";

type Opened = Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>;

const DESCRIPTOR = "agent-space.genet.json";

function lay(dir: string, descriptor: Record<string, unknown> | string): void {
  mkdirSync(dir, { recursive: true });
  writeFileSync(path.join(dir, DESCRIPTOR), typeof descriptor === "string" ? descriptor : JSON.stringify(descriptor));
}

/** admin (agentCwd front) with think and work children, and a broken sibling. */
function layTree(data: string): { admin: string; think: string; work: string } {
  const admin = path.join(data, "spaces", "tree-fixture");
  lay(admin, { name: "admin", description: "the machine's expert", tags: ["expert"], agentCwd: "front" });
  mkdirSync(path.join(admin, "front"), { recursive: true });
  lay(path.join(admin, "spaces", "think"), { name: "think" });
  lay(path.join(admin, "spaces", "work"), { name: "work" });
  lay(path.join(data, "spaces", "broken"), "{");
  return { admin, think: path.join(admin, "spaces", "think"), work: path.join(admin, "spaces", "work") };
}

type Info = { id: string; name: string; root?: string; folders?: Array<{ path: string }>; agentSpace?: { parentWorkspaceId?: string } };

async function workspaces(opened: Opened): Promise<Info[]> {
  const reply = await opened.client.call({ type: "workspace.list" });
  if (reply?.type !== "workspaces") throw new Error(`workspace.list returned ${reply?.type}`);
  return reply.data as unknown as Info[];
}

const byPath = (list: Info[], dir: string): Info | undefined =>
  list.find((w) => (w.folders?.[0]?.path ?? w.root) === dir);

async function create(opened: Opened, workspaceId: string): Promise<{ id: string; labels?: string[] }> {
  const reply = await opened.client.call({
    type: "session.create",
    payload: { workspaceId, agentId: "genet", modelId: "deepseek/deepseek-v4-flash", modeId: null, title: null, cwd: null },
  });
  if (reply?.type !== "session") throw new Error(`session.create returned ${reply?.type}`);
  return reply.data as unknown as { id: string; labels?: string[] };
}

/** Where the session's own shell starts: the summary has no cwd, so ask the shell. */
async function startingDirectory(t: CaseContext, opened: Opened, sessionId: string, out: string): Promise<string> {
  opened.mock.script({ tool: { name: "bash", arguments: { command: `pwd -P > '${out}'` } } }, { text: "done" });
  await t.flows.main.sendPrompt(opened.client, sessionId, "where are you", null, "u_" + randomBytes(16).toString("hex"));
  await t.tools.waitUntil(async () => existsSync(out) && readFileSync(out, "utf8").trim() !== "", 30_000);
  return readFileSync(out, "utf8").trim();
}

function treeCase(
  name: string,
  title: string,
  oracle: string,
  catches: string[],
  run: (t: CaseContext, opened: Opened, tree: ReturnType<typeof layTree>) => Promise<void>,
): void {
  defineSpecialty(
    {
      id: `specialty.daemon.space-tree.${name}`,
      title,
      oracle,
      catches,
      tags: ["core", "daemon", "space-tree"],
      llm: { default: "mock" },
      expectedDurationMs: 25_000,
      timeoutMs: 120_000,
      resources: { environments: 1, cpu: 1, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
      surfaces: ["daemon", "builtin-agent", "genet-cli"],
      productInterfaces: ["workspace.list", "session.create", "session.createRouted", "session.fork", "session.forkImport", "genet agent run"],
    },
    async (t) => {
      hideHostAgentClis(t.env);
      seedScriptAgentRuntime(t.env);
      const tree = layTree(t.env.data);
      const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
      try {
        await t.flows.main.configureMockProvider(opened.client, opened.mock);
        await run(t, opened, tree);
      } finally {
        opened.client.close();
        opened.daemon.stop();
        await opened.mock.stop();
      }
    },
  );
}

treeCase(
  "registers-children-and-honours-agent-cwd",
  "a Space tree laid under the data directory is registered under its parent and sessions start in agentCwd",
  "after the daemon starts, workspace.list holds admin, think and work with think and work pointing at admin; a session created with no cwd starts in admin/front, in think it starts at its root; a broken descriptor creates nothing and does not stop the others",
  [
    "children registered with no parent, so they show up as primary projects",
    "a session starting at the root of a Space whose descriptor names agentCwd",
    "one unreadable descriptor hiding every other Space",
  ],
  async (t, opened, tree) => {
    const list = await workspaces(opened);
    const admin = byPath(list, tree.admin);
    const think = byPath(list, tree.think);
    const work = byPath(list, tree.work);
    t.assertions.assert(admin && think && work, `Spaces not registered: ${JSON.stringify(list.map((w) => [w.name, w.folders?.[0]?.path ?? w.root]))}`);
    t.assertions.assert(admin!.agentSpace?.parentWorkspaceId === undefined, "the root must have no parent");
    t.assertions.assert(
      think!.agentSpace?.parentWorkspaceId === admin!.id && work!.agentSpace?.parentWorkspaceId === admin!.id,
      `children must point at admin: ${JSON.stringify([think, work])}`,
    );
    t.assertions.assert(!byPath(list, path.join(path.dirname(tree.admin), "broken")), "a broken descriptor registered something");
    const inAdmin = await create(opened, admin!.id);
    const adminCwd = await startingDirectory(t, opened, inAdmin.id, path.join(t.env.root, "admin.cwd"));
    t.assertions.assert(adminCwd === realpathSync(path.join(tree.admin, "front")), `admin session cwd ${adminCwd}`);
    const inThink = await create(opened, think!.id);
    const thinkCwd = await startingDirectory(t, opened, inThink.id, path.join(t.env.root, "think.cwd"));
    t.assertions.assert(thinkCwd === realpathSync(tree.think), `think session cwd ${thinkCwd}`);
    t.assertions.assert(!inAdmin.labels?.includes("系统发起"), "a session the user started must not carry the system label");
  },
);

treeCase(
  "create-rejects-invalid-cwd",
  "Invalid execution directories do not create sessions",
  "Ordinary and routed creation reject a moved agentCwd before recording a session; explicit nonexistent, non-directory and escaping paths also fail; restoring the directory allows normal creation",
  ["missing agentCwd silently falls back to the root", "explicit invalid paths create unusable sessions"],
  async (t, opened, tree) => {
    const admin = byPath(await workspaces(opened), tree.admin);
    if (!admin) throw new Error("The fixture workspace is not registered");
    const workspaceId = admin.id;
    const front = path.join(tree.admin, "front");
    const moved = path.join(tree.admin, "moved-front");
    const concrete = (cwd: string | null) => opened.client.call({
      type: "session.create",
      payload: { workspaceId, agentId: "genet", modelId: "deepseek/deepseek-v4-flash", modeId: null, title: null, cwd },
    });
    const routed = () => opened.client.call({
      type: "session.createRouted",
      payload: { workspaceId, tags: [], mediaTags: [], title: null, cwd: null },
    });
    const rejects = async (start: () => Promise<unknown>, expected: string) => {
      let problem: unknown;
      try {
        await start();
      } catch (error) {
        problem = error;
      }
      t.assertions.assert(problem instanceof Error && problem.message.includes(expected),
        `Expected a directory error about ${expected}, got ${String(problem)}`);
    };

    renameSync(front, moved);
    await rejects(() => concrete(null), "agentCwd `front`");
    await rejects(routed, "agentCwd `front`");
    await rejects(() => concrete(front), "working directory is unavailable");
    await rejects(() => concrete(path.join(tree.admin, DESCRIPTOR)), "must be a directory");
    symlinkSync(t.env.workspace, front, "dir");
    // WASI may refuse to resolve the link before the workspace boundary check.
    await rejects(() => concrete(front), "session working directory");
    unlinkSync(front);

    const listed = await opened.client.call({
      type: "session.list",
      payload: { workspaceId, includeArchived: true, lean: true },
    });
    t.assertions.assert(listed?.type === "sessions" && listed.data.length === 0,
      "An invalid directory left a session in the catalog");

    renameSync(moved, front);
    for (const cwd of [null, "front"]) {
      const session = await concrete(cwd);
      t.assertions.assert(session?.type === "session" && session.data.cwd === front,
        "Restored directory was not used during session creation");
    }
  },
);

treeCase(
  "fork-preserves-execution-directory",
  "A rebuilt fork stays in the source's actual directory or uses the destination's configured directory",
  "Workbench's explicit same-workspace Fork runs its first command in the source subdirectory and reads its instructions; a portable import starts in the destination's configured directory; a missing inherited directory rejects the fork",
  [
    "an explicit same-workspace Fork starts at the workspace root",
    "a portable fork import ignores the destination's configured agentCwd",
    "a fork silently falls back when its intended working directory is missing",
  ],
  async (t, opened, tree) => {
    const list = await workspaces(opened);
    const sourceWorkspace = byPath(list, tree.admin);
    const destination = byPath(list, tree.think);
    const unconfigured = byPath(list, tree.work);
    if (!sourceWorkspace || !destination || !unconfigured) {
      throw new Error("the source and destination Spaces must be registered");
    }

    const front = path.join(tree.admin, "front");
    writeFileSync(path.join(front, "AGENTS.md"), "instructions for the front office");
    writeFileSync(path.join(tree.admin, "AGENTS.md"), "instructions for the root");
    const targetCwd = path.join(tree.think, "execution");
    mkdirSync(targetCwd);
    lay(tree.think, { name: "think", agentCwd: "execution" });

    const source = await create(opened, sourceWorkspace.id);
    const events = await t.flows.main.attachEventLog(opened.client, source.id);
    opened.mock.script({ text: "Ready for the next request." });
    await t.flows.main.sendPrompt(opened.client, source.id, "Finish this task before I make a branch.");
    await t.tools.waitUntil(() => events.some((event) => event.type === "turnCompleted"), 30_000);
    const completed = (events.find((event) => event.type === "turnCompleted")?.raw as { event?: { turnId?: string } })?.event;
    if (!completed?.turnId) throw new Error("missing completed turn");
    const boundary = { sessionId: source.id, turnId: completed.turnId };
    const target = { agentId: "genet", workspaceId: sourceWorkspace.id };
    const reply = await opened.client.call({ type: "session.fork", payload: { ...boundary, target } });
    if (reply?.type !== "session") throw new Error("the explicit fork was not created");
    const snapshot = await opened.client.call({ type: "session.get", payload: { sessionId: reply.data.id } });
    t.assertions.assert(
      snapshot?.type === "snapshot" && snapshot.data.summary.cwd === front &&
        snapshot.data.summary.lineage?.method === "reconstructedContext",
      "same-workspace reconstruction did not preserve the source working directory",
    );
    const firstCommand = path.join(t.env.root, "branch-cwd.txt");
    opened.mock.script({ tool: { name: "bash", arguments: { command: `{ pwd -P; cat AGENTS.md; } > '${firstCommand}'` } } }, { text: "Done." });
    await t.flows.main.sendPrompt(opened.client, reply.data.id, "Check the working directory and the project instructions.");
    await t.tools.waitUntil(() => existsSync(firstCommand) && readFileSync(firstCommand, "utf8").includes("instructions"), 30_000);
    t.assertions.assert(readFileSync(firstCommand, "utf8").trim() ===
      `${realpathSync(front)}\ninstructions for the front office`, "the Agent ran with the wrong project instructions");

    const exported = await opened.client.call({ type: "session.forkExport", payload: boundary });
    if (exported?.type !== "forkTransfer") throw new Error("the fork could not be exported");
    const imported = await opened.client.call({ type: "session.forkImport", payload: {
      transfer: exported.data, target: { ...target, workspaceId: destination.id },
    } });
    if (imported?.type !== "session") throw new Error("the portable import was not created");
    t.assertions.assert(
      await startingDirectory(t, opened, imported.data.id, path.join(t.env.root, "import-cwd.txt")) === realpathSync(targetCwd),
      "portable import did not start in the destination's configured subdirectory",
    );
    const withinMachine = await opened.client.call({ type: "session.fork", payload: {
      ...boundary, target: { ...target, workspaceId: destination.id },
    } });
    t.assertions.assert(withinMachine?.type === "session" && withinMachine.data.cwd === targetCwd,
      "a directed fork ignored the other workspace's configured working directory");
    const atRoot = await opened.client.call({ type: "session.fork", payload: {
      ...boundary, target: { ...target, workspaceId: unconfigured.id },
    } });
    t.assertions.assert(atRoot?.type === "session" && atRoot.data.cwd === tree.work,
      "an unconfigured workspace did not keep its root as the default");

    const rejectDirectory = async (workspaceId: string): Promise<void> => {
      let problem: unknown;
      try {
        await opened.client.call({ type: "session.fork", payload: { ...boundary, target: { ...target, workspaceId } } });
      } catch (error) {
        problem = error;
      }
      t.assertions.assert(problem instanceof Error && /cwd|working directory/i.test(problem.message),
        "an invalid fork working directory was not reported");
    };
    lay(tree.think, { name: "think", agentCwd: "does-not-exist" });
    await rejectDirectory(destination.id);
    renameSync(front, path.join(tree.admin, "renamed-front"));
    await rejectDirectory(sourceWorkspace.id);
    symlinkSync(t.env.workspace, front, "dir");
    await rejectDirectory(sourceWorkspace.id);
  },
);

treeCase(
  "marks-sessions-that-a-session-started",
  "a session started by another session is labelled, one started by a person is not",
  "a built-in Agent runs `genet agent run --workspace <child>` from its own shell; the session that appears carries 系统发起 and the Agent's own session does not",
  [
    "sessions an expert starts for its work crowding the person's conversation list",
    "the person's own session being labelled as system-started",
  ],
  async (t, opened, tree) => {
    const list = await workspaces(opened);
    const admin = byPath(list, tree.admin)!;
    const think = byPath(list, tree.think)!;
    const parent = await create(opened, admin.id);
    const command = `"$GENEHUB_CLI" agent run --agent genet --workspace ${think.id} --no-wait "hello"`;
    opened.mock.script({ tool: { name: "bash", arguments: { command } } }, { text: "started" }, { text: "ok" });
    await t.flows.main.sendPrompt(opened.client, parent.id, "start a child session", null, "u_" + randomBytes(16).toString("hex"));
    const children = async () => {
      const reply = await opened.client.call({ type: "session.list", payload: { workspaceId: think.id, includeArchived: false, lean: true } });
      if (reply?.type !== "sessions") throw new Error(`session.list returned ${reply?.type}`);
      return reply.data as unknown as Array<{ id: string; labels?: string[] }>;
    };
    await t.tools.waitUntil(async () => (await children()).length > 0, 30_000);
    const started = (await children())[0]!;
    t.assertions.assert(started.labels?.includes("系统发起") === true, `child labels ${JSON.stringify(started.labels)}`);
    const all = await opened.client.call({ type: "session.list", payload: { workspaceId: admin.id, includeArchived: false, lean: true } });
    const mine = (all?.type === "sessions" ? (all.data as unknown as Array<{ id: string; labels?: string[] }>) : []).find((s) => s.id === parent.id);
    t.assertions.assert(mine && !mine.labels?.includes("系统发起"), "the parent session must not be labelled");
  },
);
