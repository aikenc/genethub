import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.workspace.view-revision-owner",
  title: "Workspace catalog and file views use the shared revision owner",
  oracle: "A watched file-tree view receives a committed root update, the catalog revision advances only after confirmed catalog changes, and external preview pins publish exactly once.",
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
  for (const test of [
    "dataplane::workspace_views::tests::a_live_file_tree_tracks_committed_root_changes",
    "workspace::tests::catalog_revision_changes_only_when_the_catalog_changes",
    "config::tests::config_commit_confirms_a_replacement_that_reported_an_error_after_replace",
    "workspace::tests::failed_remove_persistence_keeps_the_workspace_active",
    "workspace::tests::external_preview_facts_publish_once_without_changing_hub_revision",
  ]) {
    const { stdout } = await promisify(execFile)("cargo", [
      "test", "--profile", "iterate", "-p", "genet-daemon", "--lib", test,
      "--", "--exact", "--nocapture",
    ], {
      cwd: t.openRoot,
      env: { ...process.env, CARGO_TERM_COLOR: "never" },
      timeout: 170_000,
      maxBuffer: 4 * 1024 * 1024,
    });
    const passed = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
    t.assertions.assert(Boolean(passed), `${test} did not run successfully:\n${stdout.slice(-3000)}`);
    t.note(`${test} passed=${passed![1]}`);
  }
});
