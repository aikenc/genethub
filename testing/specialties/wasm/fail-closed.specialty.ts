import type { SpeechCapabilities, SpeechContextPack } from "@genehub/proto";
import { chmodSync, copyFileSync, mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

import {
  act,
  BlockedError,
  defineSpecialty,
  genetEnv,
  locateGenet,
  parseJson,
  procCmdline,
  runGenet,
  tryLocateDaemonComponent,
  tryLocateHost,
} from "../../framework/public.ts";

function requireWasm(openRoot: string): { host: string; component: string } {
  const host = tryLocateHost(openRoot);
  const component = tryLocateDaemonComponent(openRoot);
  if (!host || !component) throw new BlockedError("wasm artifacts missing");
  return { host, component };
}

function meta(id: string, title: string, oracle: string, catches: string[], ms = 20_000) {
  return {
    id,
    title,
    oracle,
    catches,
    tags: ["core", "wasm-guest", "v2-shell"],
    llm: { default: "none" as const },
    expectedDurationMs: ms,
    timeoutMs: 120_000,
    resources: { environments: 1, cpu: 1, memoryMb: 512, io: 1, browser: 0, pool: "standard" as const },
    surfaces: ["genehub-host", "daemon"],
    productInterfaces: ["genet-cli", "@genehub/workbench/client"],
  };
}

defineSpecialty(
  meta(
    "specialty.wasm.lifecycle.garbage-component-fails-closed",
    "A truncated or text file named .wasm is not started as a native daemon",
    "daemon start exits non-zero and names a component/instantiate failure",
    ["garbage wasm silently ignored", "native genet daemon run starts instead", "start hangs compiling junk"],
    15_000,
  ),
  async (t) => {
    const artifacts = requireWasm(t.openRoot);
    const junk = path.join(t.env.root, "not-a-component.wasm");
    writeFileSync(junk, "this is not a wasm component\n");
    const genet = locateGenet(t.openRoot);
    const env = genetEnv(t.openRoot, {
      ...t.env.env,
      GENEHUB_LOCAL_DAEMON_COMPONENT: junk,
      GENEHUB_HOST: artifacts.host,
    });
    const result = runGenet(genet, ["daemon", "start"], env);
    t.assertions.assert(result.code !== 0, `garbage component started: ${result.stdout}`);
    t.assertions.assert(
      /component|instantiate|wasm|compile|exited|endpoint/i.test(`${result.stderr}\n${result.stdout}`),
      `failure was not about the component: ${result.stderr || result.stdout}`,
    );
    const status = parseJson(runGenet(genet, ["daemon", "status"], env).stdout);
    t.assertions.assert(status.running === false, `garbage component left a daemon running: ${JSON.stringify(status)}`);
  },
);

defineSpecialty(
  meta(
    "specialty.wasm.lifecycle.two-data-dirs-two-hosts",
    "Two data directories get two host processes, each loading the one component",
    "pids differ, both cmdlines contain genehub_guest.wasm, and stop of one leaves the other running",
    ["second start reuses the first host", "one dir falls back to native"],
    25_000,
  ),
  async (t) => {
    requireWasm(t.openRoot);
    const genet = locateGenet(t.openRoot);
    const a = path.join(t.env.root, "data-a");
    const b = path.join(t.env.root, "data-b");
    mkdirSync(a, { recursive: true });
    mkdirSync(b, { recursive: true });
    const envA = genetEnv(t.openRoot, { ...t.env.env, GENEHUB_LOCAL_DATA_DIR: a });
    const envB = genetEnv(t.openRoot, { ...t.env.env, GENEHUB_LOCAL_DATA_DIR: b });
    const startedA = parseJson(runGenet(genet, ["daemon", "start"], envA).stdout);
    const startedB = parseJson(runGenet(genet, ["daemon", "start"], envB).stdout);
    try {
      t.assertions.assert(startedA.pid !== startedB.pid, `shared pid ${startedA.pid}`);
      t.assertions.assert(procCmdline(Number(startedA.pid)).includes("genehub_guest.wasm"), procCmdline(Number(startedA.pid)));
      t.assertions.assert(procCmdline(Number(startedB.pid)).includes("genehub_guest.wasm"), procCmdline(Number(startedB.pid)));
      runGenet(genet, ["daemon", "stop"], envA);
      const stillB = parseJson(runGenet(genet, ["daemon", "status"], envB).stdout);
      t.assertions.assert(stillB.running === true && stillB.pid === startedB.pid, `B died when A stopped: ${JSON.stringify(stillB)}`);
    } finally {
      runGenet(genet, ["daemon", "stop"], envA);
      runGenet(genet, ["daemon", "stop"], envB);
    }
  },
);

defineSpecialty(
  meta(
    "specialty.wasm.speech.capabilities-do-not-hang",
    "speech.capabilities on the wasm guest returns a structured reply instead of parking the fiber",
    "the sync scope returns typed capabilities in under 5s; a cold prompt keeps the latest eight messages in order and refuses another workspace",
    ["speech host call blocks the instance", "speech panics on wasm", "speech context loses message order or workspace ownership"],
    15_000,
  ),
  async (t) => {
    requireWasm(t.openRoot);
    let opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const began = Date.now();
      const reply = await opened.client.readScope<SpeechCapabilities>("speech-capabilities");
      t.assertions.assert(Date.now() - began < 5_000, "speech.capabilities blocked the guest");
      t.assertions.assert(typeof reply.protocolVersion === "number" && typeof reply.runtime?.id === "string", "speech-capabilities returned an invalid runtime");
      const runtime = await act(opened.client, "speech.runtime.configure", {});
      t.assertions.assert(runtime?.protocolVersion === reply.protocolVersion, "local unregister lost its capabilities result");
      await act(opened.client, "speech.settings.setQwen3", {
        stubEnabled: true, contextEnabled: true, pinnedTerms: ["GeneHub"], languageHints: ["zh"],
        collectCorrections: false,
      });
      const voice = (await opened.client.readScope("settings")).speech;
      t.assertions.assert(voice && !Object.hasOwn(voice, "collectCorrections") &&
        voice.correctionWorkspaces.length === 0,
      "the settings view exposed obsolete machine-wide consent");
      const stub = await opened.client.readScope<SpeechCapabilities>("speech-capabilities");
      t.assertions.assert(stub.runtime.implementation === "stub", "live preference change did not select the Stub");
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const otherRoot = path.join(t.env.root, "other-speech-project");
      mkdirSync(otherRoot);
      const other = await act(opened.client, "workspace.open", { root: otherRoot });
      if (!other) throw new Error("the second workspace did not open");
      opened.client.close(); opened.daemon.stop(); await opened.mock.stop();
      const messages = Array.from({ length: 10 }, (_, index) => `voice-cue-${index}:`);
      const records = [...messages, "   "].map((text, index) => JSON.stringify({
        t: "item", item: { type: "userMessage", id: `voice-${index}`, text, attachments: [] },
      }));
      writeFileSync(path.join(t.env.workspace, ".genethub", "sessions", sessionId, "chat.jsonl"), records.join("\n") + "\n");
      opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
      const context = await opened.client.readScope<SpeechContextPack>("speech.context.preview", {
        workspaceId: opened.workspaceId, sessionId, draft: "请检查现有项目",
      });
      t.assertions.assert(Array.isArray(context.terms), "speech context source did not return a context pack");
      const positions = messages.slice(2).map(message => context.prompt.indexOf(message));
      t.assertions.assert(context.omitted.messages === 2 && !messages.slice(0, 2).some(message => context.prompt.includes(message)) &&
        positions.every((position, index) => position >= 0 && (index === 0 || position > positions[index - 1]!)),
      "speech context dropped, reordered or miscounted stored messages");
      let failure = "";
      try {
        await opened.client.readScope<SpeechContextPack>("speech.context.preview", { workspaceId: other.id, sessionId });
      } catch (error) { failure = String(error); }
      t.assertions.assert(failure.includes("session is not a member of this workspace"), "speech context read a session through a different workspace");
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);

defineSpecialty(
  meta(
    "specialty.wasm.lifecycle.copied-host-without-component-refuses",
    "A host binary copied next to the CLI is not enough if the .wasm is absent",
    "start fails naming genehub_guest.wasm rather than running a native daemon",
    ["host without a component falls through to genet daemon run"],
    10_000,
  ),
  async (t) => {
    const artifacts = requireWasm(t.openRoot);
    const isolated = path.join(t.env.root, "cli-and-host");
    mkdirSync(isolated, { recursive: true });
    const genet = locateGenet(t.openRoot);
    const clone = path.join(isolated, path.basename(genet));
    const hostClone = path.join(isolated, path.basename(artifacts.host));
    copyFileSync(genet, clone);
    copyFileSync(artifacts.host, hostClone);
    chmodSync(clone, 0o755);
    chmodSync(hostClone, 0o755);
    const env = genetEnv(t.openRoot, {
      ...t.env.env,
      GENEHUB_LOCAL_DATA_DIR: path.join(t.env.root, "copied-host-data"),
    });
    delete env.GENEHUB_LOCAL_COMPONENT;
    delete env.GENEHUB_LOCAL_DAEMON_COMPONENT;
    delete env.GENEHUB_LOCAL_DAEMON_COMMAND;
    delete env.GENEHUB_HOST;
    const result = runGenet(clone, ["daemon", "start"], env);
    t.assertions.assert(result.code !== 0, `CLI+host without wasm started: ${result.stdout}`);
    t.assertions.assert(
      /genehub_guest\.wasm is missing/i.test(`${result.stderr}\n${result.stdout}`),
      `wrong failure: ${result.stderr || result.stdout}`,
    );
  },
);
