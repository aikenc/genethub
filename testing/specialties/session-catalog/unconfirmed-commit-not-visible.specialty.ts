import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.session-catalog.unconfirmed-commit-not-visible",
  title: "A concurrent session reader cannot see a durable but unconfirmed write",
  oracle: "The native ObjectStore reader waits while persistence is between its durable write and confirmed install, then reads the confirmed value.",
  catches: ["a cold snapshot publishes disk bytes before the commit owner confirms them"],
  tags: ["core", "session-catalog", "sync", "concurrency", "recovery"],
  llm: { default: "none" },
  expectedDurationMs: 30_000,
  timeoutMs: 180_000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0 },
  requiredArtifacts: ["genet-daemon-lib-tests"],
  surfaces: ["daemon", "sync", "native-concurrency"],
}, async t => {
  const { stdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "dataplane::sync::tests::snapshot_does_not_return_a_durable_value_before_commit_confirmation",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const passed = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(passed), `commit visibility interleaving failed:\n${stdout.slice(-3000)}`);
  t.note(`snapshot_does_not_return_a_durable_value_before_commit_confirmation passed=${passed![1]}`);
});
