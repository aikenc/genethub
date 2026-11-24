import { act } from "../../framework/drivers/client.ts";
import { execFileSync } from "node:child_process";
import { BlockedError, defineSpecialty, seedScriptAgentRuntime } from "../../framework/public.ts";

// No model call: compare this installed CLI's published choices with the
// catalog exposed by the actual guest through the normal workbench client.
for (const cli of ["claude", "codebuddy"] as const) defineSpecialty({
  id: `specialty.agent.${cli}-catalog-installed-cli`,
  title: `${cli} permission picker matches the installed CLI's launch options`,
  oracle: "The public guest catalog contains exactly the supported user-facing permission modes from real CLI help",
  catches: ["truncated CLI help removes modes", "unrelated default text invents an asking mode", "native fixture hides guest process capture differences"],
  tags: ["network-audit-fix", "claude-catalog", cli], llm: { default: "none" },
  expectedDurationMs: 15000, timeoutMs: 90000,
  surfaces: ["daemon", "agent", "workbench-client"],
}, async (t) => {
  let help: string;
  try { help = execFileSync(cli === "codebuddy" ? "cbc" : cli, ["--help"], { encoding: "utf8", timeout: 15000 }); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") throw new BlockedError(`${cli} CLI is not installed`);
    throw error;
  }
  const choices = help.split("--permission-mode")[1]?.split(/\n\s+--/)[0] ?? "";
  t.assertions.assert(/choices:/i.test(choices), "Installed CLI did not provide a complete permission-mode listing");
  const listedModes = choices.split(/choices:/i)[1]?.split(/[).]/)[0] ?? "";
  const expected = ["manual", "default", "acceptEdits", "plan", "bypassPermissions"]
    .filter((mode) => new RegExp(`\\b${mode}\\b`).test(listedModes)).sort();
  t.assertions.assert(expected.includes("bypassPermissions") && expected.length > 1, "Empty CLI permission oracle");
  seedScriptAgentRuntime(t.env);
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  try {
    // The catalog comes from the installed CLI, not from a login: wait for
    // the script Agent's first state, whether or not this machine is signed in.
    await act(opened.client, "agent.refresh", null);
    const listed = async () => {
      const current = await opened.client.readScope<import("@genehub/proto").AgentInfo[]>("agents");
      const entry = Array.isArray(current) ? current.find((agent) => agent.id === cli) : undefined;
      return (entry?.catalog.modes.length ?? 0) > 0;
    };
    await t.tools.waitUntil(listed, 60_000);
    const reply = await opened.client.readScope<import("@genehub/proto").AgentInfo[]>("agents");
    t.assertions.assert(Array.isArray(reply), "Agent list was not returned");
    const claude = Array.isArray(reply) ? reply.find((agent) => agent.id === cli) : undefined;
    t.assertions.assert(!!claude, `Installed ${cli} agent is missing`);
    const actual = (claude?.catalog.modes ?? []).map((mode) => mode.id).sort();
    t.assertions.assert(JSON.stringify(actual) === JSON.stringify(expected), `Permission catalog differs: actual=${actual}, CLI=${expected}`);
    t.assertions.assert(claude?.catalog.defaultMode === "bypassPermissions", "Product highest-permission default was lost");
    if (cli === "codebuddy") {
      const models = claude?.catalog.models ?? [];
      t.assertions.assert(models.length > 0 && models.every(model => model.id.trim() && model.label.trim()), "CodeBuddy's installed model catalog was lost");
      t.assertions.assert(models.some(model => model.id === claude?.catalog.defaultModel), "CodeBuddy default model is missing from its catalog");
    }
  } finally { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
