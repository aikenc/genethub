import { defineJourney, openTerminal } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.authorization.no-pty-grant-no-bytes",
    title: "A complete paired device can attach to a shared terminal",
    oracle: "only the owner receives output before attachment; both receive the shared terminal marker after attachment",
    catches: ["ambient terminal output on non-observing connections", "paired attachment loses terminal output"],
    tags: ["core", "authorization", "parity"],
    expectedDurationMs: 35_000,
    timeoutMs: 100_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const device = await t.flows.main.pairDevice(opened.client, opened.daemon);
    const ownerChunks: string[] = [];
    const deviceChunks: string[] = [];
    try {
      const owner = await openTerminal(opened.client, {
        type: "open", workspaceId: opened.workspaceId, cols: 80, rows: 24,
      }, data => { if (data) ownerChunks.push(data); });
      await owner.write("echo private-until-attached\n");
      await t.tools.waitUntil(() => ownerChunks.join("").includes("private-until-attached"), 20_000);
      const attached = await openTerminal(device.client, { type: "resume", ptyId: owner.ptyId },
        data => { if (data) deviceChunks.push(data); });
      t.assertions.assert(attached.ptyId === owner.ptyId, "paired device did not attach");
      t.assertions.assert(!deviceChunks.join("").includes("private-until-attached"), "detached client received terminal bytes");
      await owner.write("echo grant-marker\n");
      await t.tools.waitUntil(() => ownerChunks.join("").includes("grant-marker"), 20_000);
      await t.tools.waitUntil(() => deviceChunks.join("").includes("grant-marker"), 20_000);
      t.assertions.assert(
        deviceChunks.join("").includes("grant-marker"),
        `paired device lost shared terminal output: ${deviceChunks.join("")}`,
      );
    } finally {
      device.client.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
