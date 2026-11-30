import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.workspace.view-revision-owner",
  title: "Workspace catalog and file views use the shared revision owner",
  oracle: "A watched file-tree view receives a committed root update, and the catalog revision advances only after confirmed catalog changes.",
  catches: ["workspace view source bypasses the shared revision owner", "confirmed root changes do not invalidate an active file-tree view", "workspace catalog revision advances before its durable update"],
  tags: ["core", "workspace", "sync", "recovery"],
  llm: { default: "none" },
  expectedDurationMs: 30_000,
  timeoutMs: 180_000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0 },
  requiredArtifacts: ["genet-daemon-lib-tests"],
  surfaces: ["daemon", "workspace"],
  productInterfaces: ["file.tree", "workspace.addRoot", "workspace-list"],
}, async t => {
  const { stdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "dataplane::workspace_views::tests::a_live_file_tree_tracks_committed_root_changes",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const passed = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(passed), `workspace view revision owner did not run successfully:\n${stdout.slice(-3000)}`);
  t.note(`a_live_file_tree_tracks_committed_root_changes passed=${passed![1]}`);

  const { stdout: catalogStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "workspace::tests::catalog_revision_changes_only_when_the_catalog_changes",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const catalogPassed = catalogStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(catalogPassed), `workspace catalog revision owner did not run successfully:\n${catalogStdout.slice(-3000)}`);
  t.note(`catalog_revision_changes_only_when_the_catalog_changes passed=${catalogPassed![1]}`);

  const { stdout: commitStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "config::tests::config_commit_confirms_a_replacement_that_reported_an_error_after_replace",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const commitPassed = commitStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(commitPassed), `workspace commit confirmation did not run successfully:\n${commitStdout.slice(-3000)}`);
  t.note(`config_commit_confirms_a_replacement_that_reported_an_error_after_replace passed=${commitPassed![1]}`);

  const { stdout: failureStdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "workspace::tests::failed_remove_persistence_keeps_the_workspace_active",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const failurePassed = failureStdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(failurePassed), `pre-replacement workspace failure did not run successfully:\n${failureStdout.slice(-3000)}`);
  t.note(`failed_remove_persistence_keeps_the_workspace_active passed=${failurePassed![1]}`);
});
