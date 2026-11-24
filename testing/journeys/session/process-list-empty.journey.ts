import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.process-list-empty",
    title: "An agent that left nothing running answers an empty process list",
    oracle: "the process inventory is empty and process.kill of pid 1 is notFound",
    catches: ["killing foreign pids", "invented process table"],
    tags: ["core", "session", "parity", "processes"],
    expectedDurationMs: 15_000,
    timeoutMs: 45_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const listed = await opened.client.readObject<import("@genehub/proto").BackgroundProcess[]>("processes");
      t.assertions.assert(Array.isArray(listed) && listed.length === 0, "the process inventory was not empty");
      await t.assertions.expectProtocolCode(
        () => opened.client.call({ type: "process.stop", payload: { sessionId, pid: 1 } }),
        "notFound",
      );
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
