import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.session-catalog.round-layer-consistent-revision",
  title: "Round writes and expansion expose one self-consistent trunk snapshot",
  oracle: "Every trunk replace failure exposes the complete old or complete new summary and rows after a concurrent reopen; round append failures publish only after durable confirmation and remain retryable.",
  catches: ["summary and body are read from different trunk replacements", "a stale page summary is returned beside newer body rows", "a failed file-replace step leaves a mixed trunk snapshot", "a round append error publishes an unconfirmed row", "an append durable before its reported error is not confirmed", "a confirmed trunk and narrative disagree after a Store reopen"],
  tags: ["core", "session-catalog", "recovery"],
  llm: { default: "none" },
  expectedDurationMs: 30_000,
  timeoutMs: 180_000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0 },
  requiredArtifacts: ["genet-daemon-lib-tests"],
  surfaces: ["daemon", "session"],
  productInterfaces: ["round.trunk.list"],
}, async t => {
  const { stdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::manager::tests::expanded_trunk_reads_summary_and_body_from_one_snapshot",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const passed = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(passed), `round revision guard did not run successfully:\n${stdout.slice(-3000)}`);
  t.note(`expanded_trunk_reads_summary_and_body_from_one_snapshot passed=${passed![1]}`);

  const { stdout: writeStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::store::project_home_tests::failed_trunk_commit_keeps_old_or_complete_new_round_after_reopen",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const writePassed = writeStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(writePassed), `atomic trunk write fault matrix failed:\n${writeStdout.slice(-3000)}`);
  t.note(`failed_trunk_commit_keeps_old_or_complete_new_round_after_reopen passed=${writePassed![1]}`);

  const { stdout: ledgerStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::manager::tests::round_ledger_", "--", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const ledgerPassed = ledgerStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(ledgerPassed), `RoundLedger confirmation and retry tests failed:\n${ledgerStdout.slice(-3000)}`);
  t.note(`round_ledger_confirmation_and_retry passed=${ledgerPassed![1]}`);

  const { stdout: turnStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::manager::tests::only_settled_non_prompt_items_are_written_at_the_end_of_a_turn",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const turnPassed = turnStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(turnPassed), `turn append/metadata confirmation retry failed:\n${turnStdout.slice(-3000)}`);
  t.note(`turn_append_metadata_confirmation_retry passed=${turnPassed![1]}`);

  const { stdout: openTrunkStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::manager::tests::an_open_trunk_failure_preserves_the_turn_until_the_save_retries",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const openTrunkPassed = openTrunkStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(openTrunkPassed), `open-trunk failure recovery failed:\n${openTrunkStdout.slice(-3000)}`);
  t.note(`open_trunk_failure_retry passed=${openTrunkPassed![1]}`);

  const { stdout: reopenStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::manager::tests::reopening_after_an_open_trunk_failure_sees_an_unsettled_round",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const reopenPassed = reopenStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(reopenPassed), `reopened round state was not coherent:\n${reopenStdout.slice(-3000)}`);
  t.note(`reopen_after_open_trunk_failure passed=${reopenPassed![1]}`);

  const { stdout: appendStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "session::manager::tests::confirmed_round_trunk_and_narrative_survive_an_append_error_after_sync",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const appendPassed = appendStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(appendPassed), `confirmed trunk/narrative recovery failed:\n${appendStdout.slice(-3000)}`);
  t.note(`confirmed_round_trunk_and_narrative_survive_append_error_after_sync passed=${appendPassed![1]}`);
});
