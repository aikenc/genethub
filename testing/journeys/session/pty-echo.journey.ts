import { defineJourney, openTerminal } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.pty-echo",
    title: "A terminal opens, echoes, resizes, and closes",
    oracle: "echo is visible on the terminal stream; a closed terminal refuses writes",
    catches: ["pty RPC without bytes"],
    tags: ["core", "session", "parity"],
    resources: { environments: 1, cpu: 2, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
    expectedDurationMs: 25_000,
    timeoutMs: 75_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const chunks: string[] = [];
      const terminal = await openTerminal(opened.client, {
        type: "open", workspaceId: opened.workspaceId, cols: 80, rows: 24,
      }, data => { if (data) chunks.push(data); });
      t.assertions.assert(Boolean(terminal.ptyId), "the daemon did not attach a terminal");
      await terminal.write("echo journey-marker\n");
      await t.tools.waitUntil(() => chunks.join("").includes("journey-marker"), 20_000);
      await terminal.resize(120, 40);
      await terminal.close();
      await t.assertions.expectProtocolCode(() => terminal.write("echo after-close\n"), "notFound");
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
