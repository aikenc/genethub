import type { SessionPageResult } from "@genehub/proto";
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.daemon.team-directory",
  title: "Team directory and member roster group current work with one active snapshot",
  oracle: "Two actual Teams retain active native sessions and --team filtering; directory and member roster each make one active session-list invocation regardless of role count. Idle history is excluded, archived obligations remain visible and invalid public response shapes stay unknown.",
  catches: ["per-role CLI amplification blocks the front", "sessions grouped under another Team", "filter drops an existing leader", "an uncertain list becomes no sessions"],
  tags: ["core", "expert", "performance"], llm: { default: "none" },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  requirements: [{ kind: "python", env: "GENEHUB_PYTHON", minVersion: [3, 7], modules: [] }],
  productInterfaces: ["tools/team.py directory", "tools/team.py member ls", "genet session list --active", "session.create"],
  surfaces: ["team-template", "daemon", "genet-cli"], expectedDurationMs: 20_000, timeoutMs: 180_000,
}, async t => {
  const o = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const python = process.env.GENEHUB_PYTHON!;
  try {
    await t.flows.main.configureMockProvider(o.client, o.mock);
    const declareActivity = (root: string, id: string) => {
      const home = join(root, ".genethub");
      writeFileSync(join(home, "coordination-source.json"), JSON.stringify({version: 1, source: "directory"}));
      writeFileSync(join(home, "session-coordination.json"), JSON.stringify({version: 1, source: "directory", revision: 1,
        receivedAtMs: Date.now(), updatedAtMs: Date.now(), sessions: {[id]: {source: "directory", active: true, pending: 1, ready: 0, unknown: 0, updatedAtMs: Date.now()}}}));
    };
    const teams: Array<{ root: string; name: string; session: string }> = [];
    for (const name of ["directory-alpha", "directory-beta"]) {
      const root = join(t.env.root, "spaces", name);
      mkdirSync(join(root, "spaces", "leader"), { recursive: true });
      mkdirSync(join(root, "tools"));
      writeFileSync(join(root, "tools", "team.py"), readFileSync(join(t.openRoot, "apps/daemon/builtin-skills/genehub/references/team-template/tools/team.py")));
      writeFileSync(join(root, "tools", "team_tasks.py"), readFileSync(join(t.openRoot, "apps/daemon/builtin-skills/genehub/references/team-template/tools/team_tasks.py")));
      cpSync(join(t.openRoot, "apps/daemon/builtin-skills/genehub/references/team-template/tools/genet_builtin"), join(root, "tools/genet_builtin"), { recursive: true });
      writeFileSync(join(root, "agent-space.genet.json"), JSON.stringify({ schema: "agent-space.v1", name, tags: ["team"], children: ["spaces/leader"], folders: [{ path: "." }] }));
      writeFileSync(join(root, "spaces", "leader", "agent-space.genet.json"), JSON.stringify({ schema: "agent-space.v1", name: "leader", folders: [{ path: "." }] }));
      mkdirSync(join(root, "spaces", "qa"));
      writeFileSync(join(root, "spaces", "qa", "agent-space.genet.json"), JSON.stringify({ schema: "agent-space.v1", name: "qa", folders: [{ path: "." }] }));
      const opened = await o.client.call({ type: "workspace.open", payload: { root } });
      t.assertions.assert(opened?.type === "workspace", "Team workspace did not open");
      const listed = await o.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      if (!Array.isArray(listed)) throw new Error("workspace.list did not return workspaces");
      const leader = listed.find(w => w.folders[0]?.root === join(root, "spaces", "leader"));
      t.assertions.assert(leader, "actual leader workspace missing");
      const session = await t.flows.main.createBuiltinSession(o.client, leader!.id);
      declareActivity(join(root, "spaces", "leader"), session);
      const qa = listed.find(w => w.folders[0]?.root === join(root, "spaces", "qa"));
      t.assertions.assert(qa, "actual QA workspace missing");
      if (teams.length === 0) {
        const pending = await t.flows.main.createBuiltinSession(o.client, qa!.id);
        declareActivity(join(root, "spaces", "qa"), pending);
        await o.client.call({type: "session.updateMeta", payload: {sessionId: pending, archived: true}});
        await t.flows.main.createBuiltinSession(o.client, qa!.id); // idle history must not inflate activity
      }
      teams.push({ root, name, session });
    }
    const currentContains = async (ids: string[]) => {
      const r = await o.client.readObject<SessionPageResult[]>("session.page", {requests: [{workspaceId: null, cursor: null, limit: 100, activeOnly: true}], includeArchived: true});
      return Array.isArray(r) && ids.every(id => r[0]?.sessions.some(s => s.id === id));
    };
    await t.tools.waitUntil(() => currentContains(teams.map(team => team.session)), 10000);
    // A transparent process-boundary recorder forwards every call to the real CLI.
    // Fault modes mutate only its public response envelope, after the real query.
    const calls = join(t.env.root, "directory-calls.jsonl"), mode = join(t.env.root, "response-mode");
    const recorder = join(t.env.root, "record-cli");
    writeFileSync(mode, "normal");
    writeFileSync(recorder, `#!${python}
import json,pathlib,subprocess,sys
with pathlib.Path(${JSON.stringify(calls)}).open('a') as f:f.write(json.dumps(sys.argv[1:])+'\\n')
r=subprocess.run([${JSON.stringify(o.daemon.genet)},*sys.argv[1:]],capture_output=True,text=True)
out=r.stdout
if sys.argv[1:3]==['session','list'] and r.returncode==0:
 m=pathlib.Path(${JSON.stringify(mode)}).read_text()
 if m!='normal':
  d=json.loads(out.strip().splitlines()[-1]);v=d['data']
  if m=='missing':v.pop('sessions',None)
  elif m=='wrong-scope':v['workspaceId']='w_other'
  elif m=='invalid-row':v['sessions']=[None]
  out=json.dumps(d)+'\\n'
sys.stdout.write(out);sys.stderr.write(r.stderr);sys.exit(r.returncode)
`, { mode: 0o755 });
    const command = (...args: string[]) => {
      writeFileSync(calls, "");
      return spawnSync(python, [join(teams[0]!.root, "tools", "team.py"), "directory", ...args], { cwd: teams[0]!.root, env: { ...o.daemon.env, GENEHUB_CLI: recorder }, encoding: "utf8", timeout: 90_000, maxBuffer: 4 * 1024 * 1024 });
    };
    const all = command();
    t.assertions.assert(all.status === 0, `directory failed: ${all.stdout} ${all.stderr}`);
    for (const team of teams) t.assertions.assert(all.stdout.includes(`${team.name}/leader ${team.session}`), `native leader lost or grouped incorrectly: ${team.name}`);
    const invocations = readFileSync(calls, "utf8").trim().split("\n").map(s => JSON.parse(s) as string[]);
    const queries = invocations.filter(a => a[0] === "session" && a[1] === "list");
    t.assertions.assert(queries.length === 1 && queries[0]!.includes("--active"), `directory made a full or per-role history query: ${JSON.stringify(queries)}`);
    const filtered = command("--team", teams[0]!.name);
    t.assertions.assert(filtered.status === 0 && filtered.stdout.includes(teams[0]!.session) && !filtered.stdout.includes(teams[1]!.session), "--team filtering changed native session membership");
    const roster = () => {
      writeFileSync(calls, "");
      return spawnSync(python, [join(teams[0]!.root, "tools", "team.py"), "member", "ls"], { cwd: teams[0]!.root, env: { ...o.daemon.env, GENEHUB_CLI: recorder }, encoding: "utf8", timeout: 90_000, maxBuffer: 4 * 1024 * 1024 });
    };
    const members = roster();
    t.assertions.assert(members.status === 0, `member roster failed: ${members.stderr}`);
    for (const role of ["leader", "qa"]) {
      t.assertions.assert(members.stdout.split("\n").some(line => line.startsWith(`- ${role} `) && line.endsWith("活跃会话: 1")), `native ${role} count lost: ${members.stdout}`);
    }
    const memberQueries = readFileSync(calls, "utf8").trim().split("\n").map(s => JSON.parse(s) as string[]).filter(a => a[0] === "session" && a[1] === "list");
    t.assertions.assert(memberQueries.length === 1 && memberQueries[0]!.includes("--active"), `member roster made a full or per-role history query: ${JSON.stringify(memberQueries)}`);
    // A canonical source and its deployed runtime legitimately share a Team name.
    // Register both physical roots and prove each scoped invocation keeps its own
    // native leader, independent of the name-keyed global directory ordering.
    const source = join(t.env.root, "source", teams[0]!.name);
    mkdirSync(join(source, "spaces", "leader"), { recursive: true });
    mkdirSync(join(source, "tools"));
    for (const file of ["agent-space.genet.json", "spaces/leader/agent-space.genet.json", "tools/team.py", "tools/team_tasks.py"]) {
      writeFileSync(join(source, file), readFileSync(join(teams[0]!.root, file)));
    }
    cpSync(join(teams[0]!.root, "tools/genet_builtin"), join(source, "tools/genet_builtin"), { recursive: true });
    const sourceOpened = await o.client.call({ type: "workspace.open", payload: { root: source } });
    t.assertions.assert(sourceOpened?.type === "workspace", "same-name source did not open");
    const sourceCatalog = await o.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    if (!Array.isArray(sourceCatalog)) throw new Error("source catalog unavailable");
    const sourceLeader = sourceCatalog.find(w => w.folders[0]?.root === join(source, "spaces", "leader"));
    t.assertions.assert(sourceLeader, "same-name source leader workspace absent");
    const sourceSession = await t.flows.main.createBuiltinSession(o.client, sourceLeader!.id);
    declareActivity(join(source, "spaces", "leader"), sourceSession);
    await t.tools.waitUntil(() => currentContains([sourceSession]), 10000);
    for (const [root, own, other] of [[teams[0]!.root, teams[0]!.session, sourceSession], [source, sourceSession, teams[0]!.session]]) {
      writeFileSync(calls, "");
      const scoped = spawnSync(python, [join(root!, "tools", "team.py"), "directory", "--team", teams[0]!.name], { cwd: join(root!, "spaces", "leader"), env: { ...o.daemon.env, GENEHUB_CLI: recorder }, encoding: "utf8", timeout: 90_000, maxBuffer: 4 * 1024 * 1024 });
      t.assertions.assert(scoped.status === 0 && scoped.stdout.includes(own!) && !scoped.stdout.includes(other!), `same-name physical Team lost or borrowed native leader: ${scoped.stdout} ${scoped.stderr}`);
      const scopedQueries = readFileSync(calls, "utf8").trim().split("\n").map(s => JSON.parse(s) as string[]).filter(a => a[0] === "session" && a[1] === "list");
      t.assertions.assert(scopedQueries.length === 1 && scopedQueries[0]!.includes("--active"), "same-name scoped directory read full history");
    }
    for (const fault of ["missing", "wrong-scope", "invalid-row"]) {
      writeFileSync(mode, fault);
      const bad = command();
      t.assertions.assert(bad.status !== 0 && bad.stderr.includes("目录会话快照") && !bad.stdout.includes("没有团队") && !bad.stdout.includes(teams[0]!.session), `${fault} response was interpreted as a known directory: ${bad.stderr}`);
      const badRoster = roster();
      t.assertions.assert(badRoster.status !== 0 && badRoster.stderr.includes("目录会话快照") && !badRoster.stdout.includes("活跃会话:"), `${fault} response published partial member counts: ${badRoster.stdout} ${badRoster.stderr}`);
    }
    t.note("Two real active leaders grouped; one public active snapshot; archived obligation included, idle history excluded; three public envelope faults remain unknown.");
  } finally { o.client.close(); o.daemon.stop(); await o.mock.stop(); }
});
