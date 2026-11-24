import { writeFileSync } from "node:fs";
import path from "node:path";

import { defineJourney, openTerminal } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.authorization.confined-pty-or-refused",
    title: "A paired terminal retains the OS account filesystem capability",
    oracle:
      "paired and local terminals open; the paired terminal reads a known sibling file",
    catches: ["paired terminal loses OS-account access", "successful PTY open fails to deliver exact output"],
    tags: ["core", "authorization", "parity"],
    resources: { environments: 1, cpu: 2, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
    expectedDurationMs: 40_000,
    timeoutMs: 120_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const narrow = await t.flows.main.pairDevice(opened.client, opened.daemon);
    const chunks: string[] = [];
    try {
      const pty = await openTerminal(narrow.client, {
        type: "open", workspaceId: opened.workspaceId, cols: 80, rows: 24,
      }, data => { if (data) chunks.push(data); });
      t.assertions.assert(Boolean(pty.ptyId), "complete device could not open PTY");
      const outside = path.join(path.dirname(opened.workspaceRoot), "outside-the-workspace.txt");
      writeFileSync(outside, "OS-ACCOUNT-RESOURCE");
      await pty.write(`cat '${outside}'; echo full-$((6*7))\n`);
      await t.tools.waitUntil(() => chunks.join("").includes("OS-ACCOUNT-RESOURCE") && chunks.join("").includes("full-42"),20_000);
      await pty.close();
      const whole = await t.flows.main.pairDevice(opened.client, opened.daemon);
      try {
        const unconfined = await openTerminal(whole.client, {
          type: "open", workspaceId: opened.workspaceId, cols: 80, rows: 24,
        });
        t.assertions.assert(Boolean(unconfined.ptyId), "an unconfined terminal is still allowed to those who hold it");
      } finally {
        whole.client.close();
      }

      const local = await openTerminal(opened.client, {
        type: "open", workspaceId: opened.workspaceId, cols: 80, rows: 24,
      });
      t.assertions.assert(Boolean(local.ptyId), "the local user opens a terminal");
    } finally {
      narrow.client.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
