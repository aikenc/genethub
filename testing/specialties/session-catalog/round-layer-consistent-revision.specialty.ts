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
  const checks = [
    "session::manager::tests::expanded_trunk_reads_summary_and_body_from_one_snapshot",
    "session::store::project_home_tests::failed_trunk_commit_keeps_old_or_complete_new_round_after_reopen",
    "session::manager::tests::a_failed_terminal_trunk_is_not_reported_as_saved",
    "session::manager::tests::only_settled_non_prompt_items_are_written_at_the_end_of_a_turn",
    "session::manager::tests::an_open_trunk_failure_preserves_the_turn_until_the_save_retries",
    "session::manager::tests::reopening_after_an_open_trunk_failure_sees_an_unsettled_round",
    "session::manager::tests::confirmed_round_trunk_and_narrative_survive_an_append_error_after_sync",
  ];
  for (const check of checks) {
    const { stdout } = await promisify(execFile)("cargo", [
      "test", "--locked", "--profile", "iterate", "-p", "genet-daemon", "--lib",
      check, "--", "--exact", "--nocapture",
    ], {
      cwd: t.openRoot,
      env: { ...process.env, CARGO_TERM_COLOR: "never" },
      timeout: 170_000,
      maxBuffer: 4 * 1024 * 1024,
    });
    t.assertions.assert(/test result: ok\. 1 passed; 0 failed/.test(stdout), `${check} did not run successfully:\n${stdout.slice(-3000)}`);
    t.note(`${check} passed=1`);
  }
});
