import { spawnSync } from "node:child_process";
import { readFileSync, realpathSync } from "node:fs";
import { basename, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { checkSyncContract, readSyncContractSources } from "./ci-sync-contract.mjs";

const policyPath = "docs/proposals/sync-kernel-acceptance.json";
const runtimeArtifacts = ["genehub-host-local", "genehub_guest.wasm"];
// v9 and the landing plan define the required scope. Removing a verifier or a
// row from the editable policy cannot reduce that scope.
const requiredChecksByStage = {
  P0: ["retirement", "baseline"],
  P1: ["state-contract", "wasm-comparison"],
  P2: ["directory-live", "directory-views", "cli-team"],
  P3: ["multisource", "demand", "cost"],
  P4: ["low-frequency", "action-contract"],
  P5: ["files", "streams"],
  R1: ["abi", "paired-rollback"],
  R2: ["decision"],
  E0: ["boundary", "physical"],
  E1: ["team-baseline"],
  S: ["simplicity", "single-definition", "generic-cli", "schema", "test-retention", "guide", "ownership"],
  Delivery: ["dev3"],
};
// Items judged by the simplicity gate rather than by test runs.
const simplicityItems = {
  "S-simplicity": ["lines.product", "lines.all", "lines.generated", "lines.cli-front", "lines.protocol",
    "lines.daemon-sync", "lines.daemon-state", "lines.workbench-state", "workbench.stateTimers",
    "daemon.stateBroadcasts"],
  "S-single-definition": ["protocol.replyVariants", "registry.handwrittenTables",
    "registry.scopeDispatchArms", "workbench.scopeWrappers", "workbench.requestLiterals",
    "protocol.entryPoints", "arch.forbiddenSymbols", "arch.forbiddenFiles", "arch.clientDataMethods"],
  "S-generic-cli": ["cli.requestConstructions", "cli.replyMatches", "protocol.requestNames", "protocol.callNames",
    "daemon.cursorCodecs"],
};

const ownershipCases = {
  "session-metadata": [
    "specialty.daemon.session-metadata.confirmed-commit",
    "specialty.daemon.cached-catalog.background-reconciliation",
  ],
  "round-timeline": [
    "journey.session.round-ledger-on-disk",
    "journey.session.reconnect-replays-gap",
    "journey.session.gap-older-than-window",
    "specialty.connectivity.paused-consumers-preserve-liveness",
  ],
  "workbench-cache": [
    "specialty.page-experience.catalog-cache.browser-restart",
    "specialty.connectivity.directory-confirmation-before-history",
    "specialty.connectivity.retired-directory-page-recovery",
  ],
  "draft-keyed-commit": [
    "journey.session.drafts-survive-restart",
    "specialty.page-experience.session-consumer-lifecycle",
  ],
  "workbench-source-lifecycle": [
    "specialty.contracts.workbench-baseline",
    "specialty.connectivity.directory-confirmation-before-history",
    "specialty.connectivity.retired-directory-page-recovery",
    "specialty.team-summary.confirmed-denial",
    "journey.session.reconnect-replays-gap",
    "journey.session.gap-older-than-window",
    "journey.authorization.revoke-stops-acting",
  ],
  "daemon-catalog-query": [
    "specialty.daemon.catalog-sync.conditional-and-restart",
    "specialty.daemon.activity-pages.complete-and-recovery",
    "specialty.cli.usability.paged-history-summary",
    "specialty.daemon.fs-change-discovery.scale-steady-state",
    "specialty.session-catalog.thousand-session-parallel-reads",
    "specialty.daemon.catalog-io.project-descriptors",
    "specialty.filesystem.saved-workspace-add-root",
  ],
};
const requiredOwnershipCases = [...new Set(Object.values(ownershipCases).flat())];

const protectionItems = { "S-schema": "cliSchema", "S-test-retention": "testRetention" };

const guideCase = "specialty.daemon.state-machine.creation-receipt-after-route-change";
const guideSourceFiles = [
  "packages/proto/src/rpc.rs",
  "packages/proto/src/registry.rs",
  "apps/daemon/src/router.rs",
  "apps/daemon/src/router/views.rs",
];
const guideSupportingFiles = [
  "packages/proto/bindings/index.ts",
  "packages/proto/bindings/sync-registry.json",
  "docs/proposals/sync-simplicity-budget.json",
  // The exercise only edits #[cfg(test)] blocks in these Rust modules.
  "packages/proto/src/call.rs",
  "packages/proto/src/lib.rs",
  "packages/workbench/src/workspace/onboarding.test.tsx",
  "testing/framework/drivers/client.ts",
  "testing/framework/public.ts",
  "testing/specialties/authorization/hosted-cross-project.specialty.ts",
  "testing/specialties/daemon/state-machine-depth.specialty.ts",
];

export function auditGuideFiles(files) {
  const missing = guideSourceFiles.filter(path => !files.includes(path));
  const allowed = new Set([...guideSourceFiles, ...guideSupportingFiles]);
  const unexpected = files.filter(path => !allowed.has(path));
  return { ok: missing.length === 0 && unexpected.length === 0, files, missing, unexpected };
}

function readJson(file) {
  return JSON.parse(readFileSync(file, "utf8"));
}

export function checksFromPolicy(policy) {
  if (policy.schema !== "genehub.sync-kernel-acceptance.v1" || !Array.isArray(policy.requirements) || !policy.requirements.length) {
    throw Error("invalid sync-kernel acceptance policy");
  }
  const ids = new Set();
  for (const item of policy.requirements) {
    if (!item.id || ids.has(item.id) || !item.reference || !item.description ||
        !["static", "cases", "delivery", "simplicity", "protection", "unwired"].includes(item.check) ||
        (item.check === "cases" && (!Array.isArray(item.cases) || !item.cases.length ||
          item.cases.some(id => typeof id !== "string" || !id)))) {
      throw Error(`invalid or duplicate acceptance item: ${item.id}`);
    }
    ids.add(item.id);
  }
  for (const [stage, names] of Object.entries(requiredChecksByStage)) {
    for (const name of names) {
      if (!ids.has(`${stage}-${name}`)) throw Error(`missing required acceptance item: ${stage}-${name}`);
    }
  }
  const boundaries = { "P0-retirement": "static", "Delivery-dev3": "delivery", "S-guide": "cases", "S-ownership": "cases",
    ...Object.fromEntries(Object.keys(simplicityItems).map(id => [id, "simplicity"])),
    ...Object.fromEntries(Object.keys(protectionItems).map(id => [id, "protection"])) };
  for (const item of policy.requirements) {
    const expected = boundaries[item.id];
    if (expected && item.check !== expected) throw Error(`acceptance boundary ${item.id} must use ${expected}`);
    if (!expected && ["static", "delivery", "simplicity", "protection"].includes(item.check)) {
      throw Error(`acceptance item ${item.id} requires its own evidence`);
    }
  }
  const ownership = policy.requirements.find(item => item.id === "S-ownership");
  if (ownership.cases.length !== requiredOwnershipCases.length ||
      !requiredOwnershipCases.every(id => ownership.cases.includes(id))) {
    throw Error("S-ownership requires the exact ownership and recovery cases");
  }
  const guide = policy.requirements.find(item => item.id === "S-guide");
  if (!/^[a-f0-9]{40}$/.test(guide.auditRevision ?? "") ||
      guide.cases.length !== 1 || guide.cases[0] !== guideCase) {
    throw Error("S-guide requires the audited implementation and creation receipt case");
  }
  return policy.requirements;
}

function matchingRevision(input, sha) {
  return input?.sha === sha && input.dirty === false;
}

function validArtifactSignature(bundle, primary) {
  // testctl fingerprints the CLI selected for this run as well as other
  // artifact candidates in the build tree. Bind to its recorded selection.
  if (primary?.kind !== "genet-local" || typeof primary.path !== "string" ||
      basename(primary.path) !== "genet-local" || !/^[0-9a-f]{64}$/.test(primary.hash ?? "")) return null;
  const cli = bundle?.files?.filter(file => file.path === primary.path);
  if (cli?.length !== 1 || cli[0].hash !== primary.hash) return null;
  const hashes = runtimeArtifacts.map(name => bundle?.files?.filter(file => basename(file.path) === name));
  if (!hashes.every(files => files?.length === 1 && /^[0-9a-f]{64}$/.test(files[0].hash))) return null;
  return [primary.hash, ...hashes.map(files => files[0].hash)].join("/");
}

function acceptedEvidence(run, candidate) {
  if (!candidate.clean) return { reason: "整案验收需要干净的双仓提交" };
  const { manifest, results, directoryName } = run;
  const { inputsAtStart: inputs, qualification, inputObservation } = manifest;
  if (manifest.schema !== "genehub.test-run.v1" || manifest.runId !== directoryName ||
      !matchingRevision(inputs?.open, candidate.open) || !matchingRevision(inputs?.cloud, candidate.cloud)) {
    return { reason: "测试回执与当前干净的双仓提交不一致" };
  }
  if (!manifest.endedAt || manifest.status !== "passed" || qualification?.qualified !== true ||
      qualification.gate !== manifest.gate || inputObservation?.complete !== true ||
      inputObservation.changed !== false || manifest.inputDrift !== false ||
      !Array.isArray(manifest.unprovenArtifacts) || manifest.unprovenArtifacts.length) {
    return { reason: "测试运行未完成、未通过或输入身份未证实" };
  }
  const signature = validArtifactSignature(inputs.bundle, manifest.artifact);
  if (!signature) return { reason: "缺少 CLI、Host 与 Guest 的制品签名" };
  const selected = manifest.selected;
  if (!Array.isArray(selected) || !selected.length || new Set(selected).size !== selected.length ||
      manifest.counts?.total !== selected.length || manifest.counts.passed !== selected.length ||
      results.length !== selected.length || new Set(results.map(row => row.caseId)).size !== results.length ||
      results.some(row => !selected.includes(row.caseId) || row.status !== "passed")) {
    return { reason: "计划中的必需用例与通过记录不一致" };
  }
  return { signature, cases: new Set(selected) };
}

export function evaluateCompletion(checks, { candidate, staticReport, simplicityReport, runs, delivery, localCases, guideAudit }) {
  const evidence = [];
  const rejectedRuns = [];
  for (const run of runs) {
    const verdict = acceptedEvidence(run, candidate);
    if (verdict.reason) rejectedRuns.push({ run: run.directoryName, reason: verdict.reason });
    else evidence.push({ run: run.directoryName, ...verdict });
  }
  const signatures = new Set(evidence.map(run => run.signature));
  const mixed = signatures.size > 1;
  const results = checks.map(item => {
    const { id, reference, description } = item;
    const base = { id, reference, description };
    if (item.check === "unwired") return { ...base, state: "未接验收器" };
    if (item.check === "static") {
      return { ...base, state: staticReport.ok ? "通过" : "失败", findings: staticReport.findings, inventory: staticReport.inventory };
    }
    if (item.check === "delivery") return { ...base, ...delivery };
    if (item.check === "protection") {
      const protection = simplicityReport?.safeguards?.[protectionItems[id]];
      const checked = simplicityReport?.mode === "complete" && protection?.ok === true;
      return { ...base, state: checked ? "通过" : protection?.ok === false ? "失败" : "缺证据",
        findings: protection?.findings ?? [], reason: protection?.reason };
    }
    if (item.check === "simplicity") {
      const rows = (simplicityReport?.metrics ?? []).filter(row => simplicityItems[id].includes(row.metric));
      const failed = rows.filter(row => !row.ok).map(row => `${row.metric} ${row.value}>${row.limit}`);
      const complete = simplicityReport?.mode === "complete" && !simplicityReport.budgetErrors?.length &&
        rows.length === simplicityItems[id].length && !failed.length &&
        (id !== "S-simplicity" || simplicityReport?.finalPhase?.ok === true);
      return { ...base, state: complete ? "通过" : "未达标", failed, guide: simplicityReport?.guide,
        ...(id === "S-simplicity" ? { finalPhase: simplicityReport?.finalPhase } : {}),
        budgetErrors: simplicityReport?.budgetErrors ?? ["simplicity gate did not run"] };
    }
    if (id === "S-guide" && !guideAudit?.ok) {
      return { ...base, state: guideAudit ? "失败" : "缺证据", audit: guideAudit };
    }
    if (id === "S-ownership") {
      const report = simplicityReport?.mode === "complete" && simplicityReport.ownership;
      const chains = Object.entries(ownershipCases).map(([chain, cases]) => ({
        chain, staticOk: report?.[chain]?.ok === true,
        findings: report?.[chain]?.findings ?? ["缺少生产代码审计"],
        missing: cases.filter(id => !evidence.some(run => run.cases.has(id))),
        runs: evidence.filter(run => cases.some(id => run.cases.has(id))).map(run => run.run),
      }));
      const state = mixed || chains.some(chain => !chain.staticOk) ? "失败"
        : chains.some(chain => chain.missing.length) ? "缺证据" : "通过";
      return { ...base, state, chains, ...(mixed ? { reason: "提供的测试回执来自不同制品" } : {}) };
    }
    if (mixed) return { ...base, state: "失败", reason: "提供的测试回执来自不同制品" };
    const missing = item.cases.filter(id => !evidence.some(run => run.cases.has(id)));
    const matched = evidence.filter(run => item.cases.some(id => run.cases.has(id))).map(run => run.run);
    return { ...base, state: missing.length ? "缺证据" : "通过", missing, runs: matched,
      ...(id === "S-guide" ? { audit: guideAudit } : {}) };
  });
  const clean = candidate.clean === true;
  const local = localCases && {
    missing: localCases.filter(id => !evidence.some(run => run.cases.has(id))),
    testedBy: evidence.map(run => run.run),
    sameArtifacts: evidence.length > 0 && !mixed,
  };
  if (local) {
    local.ok = clean && staticReport.ok && local.sameArtifacts && local.missing.length === 0
      && checks.every((check, index) => !["cases", "simplicity", "protection"].includes(check.check) || results[index].state === "通过");
  }
  return { ok: clean && results.every(row => row.state === "通过"), candidate, results, rejectedRuns, local };
}

function command(name, args, cwd) {
  const result = spawnSync(name, args, { cwd, encoding: "utf8", timeout: 15_000 });
  return { ok: result.status === 0, stdout: result.stdout ?? "" };
}

function requiredJson(name, args, cwd) {
  const result = command(name, args, cwd);
  if (!result.ok) throw Error(`${name} failed to read acceptance context`);
  return JSON.parse(result.stdout);
}

function revision(root, staged) {
  const head = command("git", ["rev-parse", "HEAD"], root);
  const state = command("git", ["status", "--porcelain"], root);
  const index = staged ? command("git", ["write-tree"], root) : head;
  const sha = head.stdout.trim();
  const source = index.stdout.trim();
  if (!head.ok || !state.ok || !index.ok || !/^[0-9a-f]{40}$/.test(sha) ||
      !/^[0-9a-f]{40}$/.test(source)) throw Error("cannot read repository revision");
  return { sha, source, clean: !state.stdout.trim() };
}

function sourceReader(root, revision) {
  return path => {
    const result = command("git", ["show", `${revision}:${path}`], root);
    if (!result.ok) throw Error(`cannot read ${path} from ${revision}`);
    return result.stdout;
  };
}

function verifyDelivery(space, candidate) {
  const dev = ".agents/skills/genethub-dev-development/scripts";
  const running = command("python3", [`${dev}/dev-identity.py`, "running"], space);
  const alive = command("bash", [`${dev}/devctl.sh`, "liveness"], space);
  if (!running.ok || !alive.ok) {
    return { state: "受阻", reason: "槽位制品身份或共享入口活性检查失败", identityMatches: running.ok, gatewayHealthy: alive.ok };
  }
  const identity = JSON.parse(running.stdout);
  const workflow = requiredJson("python3", [
    ".agents/skills/genethub-agent-workflow/scripts/workflowctl.py", "show", "--task", "sync-kernel-dev3-implementation-20261120",
  ], space);
  const receipt = identity.receiptSha256;
  const evidence = workflow.task?.evidence;
  if (identity.source?.open?.sha !== candidate.open || identity.source?.cloud?.sha !== candidate.cloud ||
      workflow.task?.state !== "completed" || !/^[0-9a-f]{64}$/.test(receipt) ||
      !evidence?.build_identity?.includes(receipt) ||
      !evidence?.runtime_liveness || !evidence?.smoke_result || !evidence?.experience_url) {
    return { state: "缺证据", reason: "缺少与此运行制品一致的已完成 dev-experience 回执" };
  }
  return { state: "通过", receipt };
}

function simplicityGate(openRoot, sha) {
  const result = spawnSync("python3", ["scripts/sync-simplicity-gate.py", "complete", "--rev", sha],
    { cwd: openRoot, encoding: "utf8", timeout: 190_000 });
  try { return JSON.parse(result.stdout); }
  catch { return { mode: "complete", budgetErrors: [`simplicity gate failed to run: ${result.stderr?.trim()}`], metrics: [] }; }
}

function auditGuideRevision(openRoot, sha, auditRevision) {
  const present = command("git", ["merge-base", "--is-ancestor", auditRevision, sha], openRoot);
  if (!present.ok) return { ok: false, auditRevision, reason: "候选缺少已审查的开发引导演练提交" };
  const diff = command("git", [
    "diff-tree", "--no-commit-id", "--name-only", "-r", "--no-renames", auditRevision,
  ], openRoot);
  if (!diff.ok) return { ok: false, auditRevision, reason: "无法读取演练改动文件" };
  return { auditRevision, ...auditGuideFiles(diff.stdout.trim().split("\n").filter(Boolean)) };
}

function loadRun(space, id) {
  if (!/^[0-9]{6}-[0-9]{4}-[a-z0-9-]+$/.test(id)) throw Error(`invalid test run ID: ${id}`);
  const runs = realpathSync(resolve(space, "runs"));
  const directory = realpathSync(resolve(runs, id));
  if (directory !== resolve(runs, id)) throw Error(`test run is outside its canonical entry: ${id}`);
  return {
    directoryName: id,
    manifest: readJson(resolve(directory, "manifest.json")),
    results: readFileSync(resolve(directory, "results.ndjson"), "utf8").split("\n").filter(Boolean).map(line => JSON.parse(line)),
  };
}

function main(args) {
  const local = args.includes("--local");
  const staged = args.includes("--staged");
  if (staged && !local) throw Error("--staged requires --local");
  args = args.filter(arg => arg !== "--local" && arg !== "--staged");
  const plan = args.length === 1 && args[0] === "--plan";
  const openRoot = realpathSync(fileURLToPath(new URL("../", import.meta.url)));
  const open = revision(openRoot, staged);
  const read = sourceReader(openRoot, open.source);
  const policy = JSON.parse(read(policyPath));
  const checks = checksFromPolicy(policy);
  const localCases = policy.localEngineeringCases;
  if (!Array.isArray(localCases) || localCases.length < 57 || new Set(localCases).size !== localCases.length
      || localCases.some(id => typeof id !== "string" || !id)) {
    throw Error("invalid local engineering regression inventory");
  }
  if (plan) {
    const required = checks.filter(item => item.check === "cases").flatMap(item => item.cases);
    const cases = [...new Set(local ? [...required, ...localCases] : required)];
    console.log(JSON.stringify({ cases, requirements: checks.length, unwired: checks.filter(item => item.check === "unwired").map(item => item.id) }, null, 2));
    return;
  }
  if (args[0] !== "--space" || !args[1]) throw Error("usage: node scripts/sync-kernel-completion.mjs [--local [--staged]] --space <dev-3 Space> [test run IDs...]");
  const space = realpathSync(args[1]);
  const ctx = requiredJson("python3", [".agents/skills/genethub-dev-development/scripts/dev-context.py"], space);
  if (ctx.slot !== "dev-3" || realpathSync(ctx.open) !== openRoot) throw Error("completion gate must run against its managed dev-3 product pair");
  const cloud = revision(ctx.cloud, staged);
  const candidate = { clean: !staged && open.clean && cloud.clean, open: open.sha, cloud: cloud.sha,
    ...(staged ? { index: { open: open.source, cloud: cloud.source } } : {}) };
  const simplicityReport = simplicityGate(openRoot, staged ? "INDEX" : open.source);
  if (simplicityReport.revision && simplicityReport.revision !== open.source) {
    throw Error("the simplicity report measured a different Open source");
  }
  const report = evaluateCompletion(checks, {
    candidate,
    staticReport: checkSyncContract(readSyncContractSources(read)),
    simplicityReport,
    runs: args.slice(2).map(id => loadRun(space, id)),
    guideAudit: auditGuideRevision(openRoot, open.sha, checks.find(item => item.id === "S-guide").auditRevision),
    localCases,
    delivery: local ? { state: "待验", reason: "本地工程运行不探测共享入口" } : verifyDelivery(space, candidate),
  });
  for (const [root, before] of [[openRoot, open], [ctx.cloud, cloud]]) {
    const after = revision(root, staged);
    if (after.sha !== before.sha || after.source !== before.source || after.clean !== before.clean) {
      throw Error("the repository identity changed while evaluating completion");
    }
  }
  console.log(JSON.stringify(report, null, 2));
  if (!(local ? report.local.ok : report.ok)) process.exitCode = 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { main(process.argv.slice(2)); }
  catch (error) { console.error(error.message); process.exitCode = 2; }
}
