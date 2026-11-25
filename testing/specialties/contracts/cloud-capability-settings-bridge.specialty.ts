import { execFile } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import { promisify } from "node:util";

import { BlockedError, defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.contracts.cloud-capability-settings-bridge",
  title: "Cloud bridge permits machine-global Agent tag and cost writes",
  oracle:
    "Machine diagnostics retain global Agent settings and every tag-routed Session operation, and the paired Cloud server and Console typecheck",
  catches: [
    "remote Workbench can read Agent tag/cost settings but cannot save them",
    "tag-routed Session failures are silently discarded from feedback diagnostics",
    "the Cloud app API bridge drifts from the daemon request surface",
    "the hosted Console still uses retired Workbench state fields or request wrappers",
  ],
  tags: ["contract", "cloud-server", "tag-routing"],
  llm: { default: "none" },
  requiredRepos: ["cloud"],
  expectedDurationMs: 30_000,
  timeoutMs: 120_000,
  resources: { environments: 1, cpu: 2, memoryMb: 1536, io: 1, browser: 0 },
  surfaces: ["cloud-server", "app-api", "cloud-console"],
  productInterfaces: ["settings.setAgentPreferences"],
}, async t => {
  const cloudRoot = process.env.TESTCTL_CLOUD_ROOT;
  if (!cloudRoot) throw new BlockedError("The paired Cloud repository is required");
  const serverRoot = path.join(cloudRoot, "server");
  const bridge = readFileSync(path.join(serverRoot, "src/http/app-api.ts"), "utf8");
  const safeOperations = bridge.match(
    /const SAFE_MACHINE_OPERATIONS = new Set\(\[([\s\S]*?)\]\);/,
  )?.[1];
  for (const operation of [
    "settings.setAgentPreferences",
    "session.create",
    "session.fork",
    "session.forkExport",
    "session.route",
    "session.switchAgent",
  ]) {
    t.assertions.assert(
      safeOperations?.includes(`"${operation}"`) === true,
      `${operation} is missing from SAFE_MACHINE_OPERATIONS`,
    );
  }
  const typecheck = async (component: "server" | "console", config: string) => {
    const cwd = path.join(cloudRoot, component);
    try {
      await promisify(execFile)(
        process.execPath,
        [path.join(cwd, "node_modules/typescript/bin/tsc"), "-p", config, "--noEmit"],
        { cwd, timeout: 110_000, maxBuffer: 4 * 1024 * 1024 },
      );
    } catch (error) {
      const failure = error as Error & { stdout?: string; stderr?: string };
      throw new Error(`Cloud ${component} typecheck failed\n${failure.stdout ?? ""}\n${failure.stderr ?? failure.message}`);
    }
  };
  await Promise.all([typecheck("server", "tsconfig.test.json"), typecheck("console", "tsconfig.json")]);
  t.note("Cloud app API safe operations and paired server and Console typechecks passed");
});
