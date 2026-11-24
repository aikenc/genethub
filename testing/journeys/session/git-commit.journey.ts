import type { GitStatus } from "@genehub/proto";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.git-commit",
    title: "Changes made by the agent show up in git and can be committed",
    oracle: "git.status lists result.txt, and the existing status observer reports a clean tree when git.commit completes",
    catches: ["status from memory", "commit without the file"],
    tags: ["core", "session", "filesystem", "parity"],
    llm: { default: "mock", realEligible: true },
    resources: { environments: 1, cpu: 2, memoryMb: 768, io: 1, browser: 0, pool: "standard" },
    expectedDurationMs: 30_000,
    timeoutMs: 90_000,
    surfaces: ["daemon", "agent", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    t.data.git.init(t.env.workspace);
    const result = await t.flows.main.completeVerifiableTask({
      openRoot: t.openRoot,
      lease: t.env,
      task: t.data.tasks.writeFile("result.txt", "DONE"),
    });
    let observed: GitStatus | undefined;
    let observationError: string | undefined;
    const stop = result.client.observeView("git-status", "gitStatus", status => { observed = status; },
      { query: { workspaceId: result.workspaceId }, onError: error => { observationError = error; } });
    try {
      await t.tools.waitUntil(() => observed?.changes.some(change => change.path === "result.txt") ?? false, 10000);
      const status = await result.client.call({
        type: "git.status",
        payload: { workspaceId: result.workspaceId },
      });
      t.assertions.assert(status?.type === "gitStatus" && !status.data.clean, "git.status stayed clean");
      t.assertions.assert(
        status?.type === "gitStatus" && status.data.changes.some((change) => change.path.includes("result.txt")),
        "result.txt missing from git.status",
      );
      const commit = await result.client.call({
        type: "git.commit",
        payload: { workspaceId: result.workspaceId, message: "add result", paths: [] },
      });
      t.assertions.assert(
        commit?.type === "gitCommit" && commit.data.commit.length === 40,
        "git.commit did not return a SHA",
      );
      await t.tools.waitUntil(() => observed?.clean === true, 10000);
      t.assertions.assert(!observationError, "git observation reported an error");
      const after = await result.client.call({
        type: "git.status",
        payload: { workspaceId: result.workspaceId },
      });
      t.assertions.assert(after?.type === "gitStatus" && after.data.clean, "tree dirty after commit");
    } finally {
      stop();
      result.client.close();
      result.daemon.stop();
      await result.mock.stop();
    }
  },
);
