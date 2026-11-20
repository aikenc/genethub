import { defineJourney } from "../../framework/public.ts";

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
    const stopOwner = opened.client.onPty((_id, data) => {
      if (data) ownerChunks.push(data);
    });
    const stopDevice = device.client.onPty((_id, data) => {
      if (data) deviceChunks.push(data);
    });
    try {
      const pty = await opened.client.call({
        type: "pty.open",
        payload: { workspaceId: opened.workspaceId, cols: 80, rows: 24 },
      });
      t.assertions.assert(pty?.type === "pty", `pty.open returned ${pty?.type}`);
      const ptyId = pty?.type === "pty" ? pty.data.ptyId : "";
      await opened.client.call({ type: "pty.write", payload: { ptyId, data: "echo private-until-attached\n" } });
      await t.tools.waitUntil(() => ownerChunks.join("").includes("private-until-attached"), 20_000);
      const attached = await device.client.call({ type: "pty.attach", payload: { ptyId } });
      t.assertions.assert(attached?.type === "pty" && attached.data.ptyId === ptyId, "paired device did not attach");
      t.assertions.assert(!deviceChunks.join("").includes("private-until-attached"), "detached client received terminal bytes");
      await opened.client.call({ type: "pty.write", payload: { ptyId, data: "echo grant-marker\n" } });
      await t.tools.waitUntil(() => ownerChunks.join("").includes("grant-marker"), 20_000);
      await t.tools.waitUntil(() => deviceChunks.join("").includes("grant-marker"), 20_000);
      t.assertions.assert(
        deviceChunks.join("").includes("grant-marker"),
        `paired device lost shared terminal output: ${deviceChunks.join("")}`,
      );
    } finally {
      stopOwner();
      stopDevice();
      device.client.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
