import assert from "node:assert/strict";
import test from "node:test";
import { checksFromPolicy, evaluateCompletion } from "./sync-kernel-completion.mjs";

const candidate = { open: "a".repeat(40), cloud: "b".repeat(40), clean: true };
const checks = checksFromPolicy({
  schema: "genehub.sync-kernel-acceptance.v1",
  requirements: [
    { id: "wire", reference: "v9 §8", description: "wire contract", check: "static" },
    { id: "runtime", reference: "v9 §11", description: "tested behavior", check: "cases", cases: ["subcase", "another"] },
    { id: "install", reference: "v9 §12", description: "live installation", check: "delivery" },
  ],
});

function run(id, caseId, guestHash = "3".repeat(64)) {
  return {
    directoryName: id,
    manifest: {
      schema: "genehub.test-run.v1", runId: id, gate: "dev-feedback", status: "passed",
      endedAt: "2026-11-20T12:00:00Z",
      selected: [caseId], counts: { total: 1, passed: 1 },
      qualification: { gate: "dev-feedback", qualified: true },
      inputObservation: { changed: false, complete: true },
      inputDrift: false, unprovenArtifacts: [],
      inputsAtStart: {
        open: { sha: candidate.open, dirty: false },
        cloud: { sha: candidate.cloud, dirty: false },
        bundle: { files: [
          { path: "/artifacts/genet-local", hash: "1".repeat(64) },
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

test("unwired required rows, dirty checkout, and blocked delivery keep the overall result closed", () => {
  const runs = [run("one", "subcase"), run("two", "another")];
  const pending = [...checks, { id: "pending", reference: "v9 §11", description: "pending", check: "unwired" }];
  assert.equal(evaluate(runs, {}, pending).ok, false);
  assert.equal(evaluate(runs, { candidate: { ...candidate, clean: false } }).ok, false);
  assert.equal(evaluate(runs, { delivery: { state: "受阻" } }).ok, false);
  assert.equal(evaluate(runs, { staticReport: { ok: false, findings: ["retired method"] } }).ok, false);
});
