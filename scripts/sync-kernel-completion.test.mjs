import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { checksFromPolicy, evaluateCompletion } from "./sync-kernel-completion.mjs";

const candidate = { open: "a".repeat(40), cloud: "b".repeat(40), clean: true };
const checks = [
  { id: "wire", reference: "v9 §8", description: "wire contract", check: "static" },
  { id: "runtime", reference: "v9 §11", description: "tested behavior", check: "cases", cases: ["subcase", "another"] },
  { id: "install", reference: "v9 §12", description: "live installation", check: "delivery" },
];

test("completion requires behavior evidence from all seven sync boundaries", () => {
  const policy = JSON.parse(readFileSync(new URL("../docs/proposals/sync-kernel-acceptance.json", import.meta.url), "utf8"));
  const requirements = checksFromPolicy(policy);
  for (const item of requirements) {
    assert.throws(
      () => checksFromPolicy({ ...policy, requirements: requirements.filter(row => row.id !== item.id) }),
      { message: `missing required acceptance item: ${item.id}` },
    );
  }
  const planes = requirements.filter(item => /^P[1-6]/.test(item.id));
  assert.equal(planes.length, 7);
  for (const item of planes) {
    assert.equal(item.check, "cases");
    assert.ok(item.cases.every(id => policy.localEngineeringCases.includes(id)));
    const replacement = requirements.map(row => row.id === item.id ? { ...row, check: "unwired" } : row);
    assert.throws(() => checksFromPolicy({ ...policy, requirements: replacement }), /must use cases/);
    const empty = requirements.map(row => row.id === item.id ? { ...row, cases: [] } : row);
    assert.throws(() => checksFromPolicy({ ...policy, requirements: empty }), /invalid/);
  }
  const changed = requirements.map(item => item.check === "delivery" ? { ...item, check: "cases", cases: ["case"] } : item);
  assert.throws(() => checksFromPolicy({ ...policy, requirements: changed }), /must use delivery/);
});

function run(id, caseId, guestHash = "3".repeat(64)) {
  return {
    directoryName: id,
    manifest: {
      schema: "genehub.test-run.v1", runId: id, gate: "dev-feedback", status: "passed",
      artifact: { path: "/artifacts/iterate/genet-local", hash: "1".repeat(64), kind: "genet-local" },
      endedAt: "2026-11-20T12:00:00Z",
      selected: [caseId], counts: { total: 1, passed: 1 },
      qualification: { gate: "dev-feedback", qualified: true },
      inputObservation: { changed: false, complete: true },
      inputDrift: false, unprovenArtifacts: [],
      inputsAtStart: {
        open: { sha: candidate.open, dirty: false },
        cloud: { sha: candidate.cloud, dirty: false },
        bundle: { files: [
          { path: "/artifacts/debug/genet-local", hash: "8".repeat(64) },
          { path: "/artifacts/iterate/genet-local", hash: "1".repeat(64) },
          { path: "/artifacts/genehub-host-local", hash: "2".repeat(64) },
          { path: "/artifacts/genehub_guest.wasm", hash: guestHash },
        ] },
      },
    },
    results: [{ caseId, status: "passed" }],
  };
}

const evaluate = (runs, overrides = {}, policy = checks) => evaluateCompletion(policy, {
  candidate, runs, staticReport: { ok: true, findings: [] }, delivery: { state: "通过" }, ...overrides,
});

test("accepts all required behavior covered by runs on one exact immutable candidate", () => {
  assert.equal(evaluate([run("one", "subcase"), run("two", "another")]).ok, true);
});

test("stale, dirty and unfinished runs cannot discharge a required case", () => {
  for (const mutate of [
    r => { r.manifest.inputsAtStart.open.sha = "c".repeat(40); },
    r => { r.manifest.inputsAtStart.cloud.dirty = true; },
    r => { r.manifest.endedAt = undefined; },
    r => { r.manifest.inputObservation.changed = true; },
    r => { r.manifest.unprovenArtifacts = ["test guest"]; },
    r => { r.manifest.qualification.qualified = false; },
    r => { r.results.length = 0; },
    r => { r.results[0].status = "blocked"; },
  ]) {
    const bad = run("one", "subcase");
    mutate(bad);
    const report = evaluate([bad, run("two", "another")]);
    assert.equal(report.ok, false);
    assert.deepEqual(report.results[1].missing, ["subcase"]);
    assert.equal(report.rejectedRuns.length, 1);
  }
});

test("rejects test results assembled from two different runtime binaries", () => {
  const report = evaluate([run("one", "subcase"), run("two", "another", "4".repeat(64))]);
  assert.equal(report.ok, false);
  assert.equal(report.results[1].state, "失败");
});

test("accepts only the CLI selection attested by the run's observed bundle", () => {
  const bad = run("one", "subcase");
  bad.manifest.artifact.path = "/artifacts/debug/genet-local";
  assert.equal(evaluate([bad, run("two", "another")]).ok, false);
  bad.manifest.artifact.hash = "8".repeat(64);
  assert.equal(evaluate([bad, run("two", "another")]).results[1].state, "失败");
});

test("unwired required rows, dirty checkout, and blocked delivery keep the overall result closed", () => {
  const runs = [run("one", "subcase"), run("two", "another")];
  const pending = [...checks, { id: "pending", reference: "v9 §11", description: "pending", check: "unwired" }];
  assert.equal(evaluate(runs, {}, pending).ok, false);
  assert.equal(evaluate(runs, { candidate: { ...candidate, clean: false } }).ok, false);
  assert.equal(evaluate(runs, { delivery: { state: "受阻" } }).ok, false);
  assert.equal(evaluate(runs, { staticReport: { ok: false, findings: ["retired method"] } }).ok, false);
});

test("local engineering requires its own exact cases while delivery remains pending", () => {
  const runs = [run("one", "subcase"), run("two", "another")];
  const overrides = { delivery: { state: "待验" }, localCases: ["subcase", "another"] };
  const report = evaluate(runs, overrides);
  assert.equal(report.local.ok, true);
  assert.equal(report.ok, false);
  assert.deepEqual(evaluate(runs, { ...overrides, localCases: ["extra"] }).local.missing, ["extra"]);
  assert.equal(evaluate(runs, { ...overrides, localCases: ["extra"] }).local.ok, false);
  assert.equal(evaluate([runs[0], run("two", "another", "4".repeat(64))], overrides).local.ok, false);
  const staged = evaluate(runs, { ...overrides, candidate: { ...candidate, clean: false,
    index: { open: "c".repeat(40), cloud: "d".repeat(40) } } });
  assert.deepEqual(staged.local.missing, ["subcase", "another"]);
  assert.equal(staged.rejectedRuns.length, runs.length);
  assert.equal(staged.local.ok, false);
});

test("simplicity items pass only on a complete-mode report that met every bound metric", () => {
  const policy = JSON.parse(readFileSync(new URL("../docs/proposals/sync-kernel-acceptance.json", import.meta.url), "utf8"));
  const rows = checksFromPolicy(policy).filter(item => item.check === "simplicity");
  assert.deepEqual(rows.map(row => row.id), ["S-simplicity", "S-single-definition", "S-generic-cli"]);
  const changed = policy.requirements.map(item => item.id === "S-generic-cli" ? { ...item, check: "unwired" } : item);
  assert.throws(() => checksFromPolicy({ ...policy, requirements: changed }), /must use simplicity/);

  const names = ["cli.requestConstructions", "cli.replyMatches", "protocol.requestNames",
    "daemon.cursorCodecs"];
  const item = [{ id: "S-generic-cli", reference: "r", description: "d", check: "simplicity" }];
  const report = (mode, value, budgetErrors = []) => ({
    mode, budgetErrors, guide: "docs/sync-framework-guide.md",
    metrics: names.map(metric => ({ metric, value, limit: 0, ok: value <= 0 })),
  });
  const runs = [];
  const judge = simplicityReport => evaluate(runs, { simplicityReport }, item).results[0];
  assert.equal(judge(report("complete", 0)).state, "通过");
  assert.equal(judge(report("complete", 3)).state, "未达标");
  assert.equal(judge(report("check", 0)).state, "未达标");
  assert.equal(judge(report("complete", 0, ["budget loosened"])).state, "未达标");
  assert.equal(judge(undefined).state, "未达标");
  assert.equal(judge({ ...report("complete", 0), metrics: report("complete", 0).metrics.slice(1) }).state, "未达标");
});

test("schema and test retention protection cannot be skipped for local completion", () => {
  const policy = JSON.parse(readFileSync(new URL("../docs/proposals/sync-kernel-acceptance.json", import.meta.url), "utf8"));
  const required = checksFromPolicy(policy).filter(item => item.check === "protection");
  assert.deepEqual(required.map(row => row.id), ["S-schema", "S-test-retention"]);
  const rows = [...checks, ...required];
  const runs = [run("one", "subcase"), run("two", "another")];
  const safeguards = { cliSchema: { ok: true }, testRetention: { ok: true } };
  const verify = (mode, protections) => evaluate(runs, {
    localCases: ["subcase", "another"],
    simplicityReport: { mode, safeguards: protections },
  }, rows).local.ok;
  assert.equal(verify("complete", safeguards), true);
  assert.equal(verify("check", safeguards), false);
  assert.equal(verify("complete", { ...safeguards, cliSchema: { ok: null } }), false);
  assert.equal(verify("complete", { ...safeguards, testRetention: { ok: false } }), false);
});

test("plane acceptance matches case receipts without binding their source paths", () => {
  const policy = JSON.parse(readFileSync(new URL("../docs/proposals/sync-kernel-acceptance.json", import.meta.url), "utf8"));
  const planes = checksFromPolicy(policy).filter(item => /^P[1-6]/.test(item.id));
  const caseIds = [...new Set(planes.flatMap(item => item.cases))];
  const runs = caseIds.map((id, index) => run(`plane-${index}`, id));
  const assess = (evidence) => evaluate(evidence, { localCases: [] }, planes);
  assert.equal(assess(runs).local.ok, true);
  assert.equal(assess(runs.slice(1)).local.ok, false);
  assert.ok(assess(runs.slice(1)).results[0].missing.includes(caseIds[0]));
});

test("the final phase requires the terminal structure and measured milestone limits", () => {
  const policy = JSON.parse(readFileSync(new URL("../docs/proposals/sync-kernel-acceptance.json", import.meta.url), "utf8"));
  const item = checksFromPolicy(policy).find(row => row.id === "S-simplicity");
  const names = ["lines.product", "lines.all", "lines.generated", "lines.cli-front", "lines.protocol",
    "lines.daemon-sync", "lines.daemon-state", "lines.workbench-state", "workbench.stateTimers", "daemon.stateBroadcasts"];
  const report = { mode: "complete", budgetErrors: [],
    metrics: names.map(metric => ({ metric, value: 0, limit: 0, ok: true })) };
  const assess = finalPhase => evaluate([], { simplicityReport: { ...report, finalPhase } }, [item]).ok;
  assert.equal(assess(undefined), false);
  assert.equal(assess({ ok: false }), false);
  assert.equal(assess({ ok: true }), true);
});
