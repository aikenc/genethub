import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.workspace.bundle-failure-matrix",
  title: "Workspace bundle failures leave the durable config and saved definition in one revision",
  oracle: "Injected failures at the journal, saved workspace definition, and config replacement boundaries leave either the complete old pair or the complete new pair, with matching in-memory revision and no retained journal.",
  catches: ["workspace bundle rollback leaves mixed config and definition", "confirmed bundle publication advances when persistence did not complete", "workspace transaction journal remains after recovery"],
  tags: ["core", "workspace", "recovery", "filesystem"],
  llm: { default: "none" },
  expectedDurationMs: 30_000,
  timeoutMs: 180_000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0 },
  requiredArtifacts: ["genet-daemon-lib-tests"],
  surfaces: ["daemon", "workspace"],
  productInterfaces: ["workspace.addRoot", "workspace-list"],
}, async t => {
  const { stdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "config::tests::workspace_bundle_faults_leave_one_complete_config_and_definition_pair",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const passed = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(passed), `workspace bundle fault matrix did not run successfully:\n${stdout.slice(-3000)}`);
  t.note(`workspace_bundle_faults_leave_one_complete_config_and_definition_pair passed=${passed![1]}`);
});
