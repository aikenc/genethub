import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { act } from "../../framework/drivers/client.ts";
import { gitStatusFromSync } from "@genehub/workbench/client";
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
    const stop = result.client.watchScope("git-status", {
      query: { workspaceId: result.workspaceId }, onError: error => { observationError = error; },
    }).subscribe(objects => { observed = gitStatusFromSync(objects); });
    try {
      await t.tools.waitUntil(() => observed?.changes.some(change => change.path === "result.txt") ?? false, 10000);
      const status = gitStatusFromSync(await result.client.readScope("git-status", { workspaceId: result.workspaceId }));
      t.assertions.assert(!status.clean, "git.status stayed clean");
      t.assertions.assert(
        status.changes.some((change) => change.path.includes("result.txt")),
        "result.txt missing from git.status",
      );
      const commit = await act(result.client, "git.commit", {
        workspaceId: result.workspaceId, message: "add result", paths: [],
      });
      t.assertions.assert(commit.length === 40, "git.commit did not return a SHA");
      await t.tools.waitUntil(() => observed?.clean === true, 10000);
      t.assertions.assert(!observationError, "git observation reported an error");
      const after = gitStatusFromSync(await result.client.readScope("git-status", { workspaceId: result.workspaceId }));
      t.assertions.assert(after.clean, "tree dirty after commit");
      await writeFile(join(result.workspaceRoot, "result.txt"), "DONE\n修改已验证\n");
      const malformed = result.client.stream({
        method: "git.diff", metadata: { workspaceId: 17, path: "result.txt" },
        bodyLength: 0, timeoutMs: 10_000,
      });
      try {
        await malformed.finish();
        const head = await malformed.responseHead;
        t.assertions.assert(head.status === 400 && head.error?.code === "badRequest" &&
          head.error.message.includes("expected a string"), "malformed git.diff metadata was not rejected as a bad request");
      } finally { malformed.reset(); }

      const stream = result.client.stream({
        method: "git.diff", metadata: { workspaceId: result.workspaceId, path: "result.txt" },
        bodyLength: 0, timeoutMs: 10_000,
      });
      try {
        await stream.finish();
        const head = await stream.responseHead;
        t.assertions.assert(head.status === 200, "the patch request was refused");
        const chunks: Buffer[] = [];
        for await (const chunk of stream.body()) chunks.push(Buffer.from(chunk));
        const patch = Buffer.concat(chunks).toString("utf8");
        t.assertions.assert(patch.includes("diff --git a/result.txt b/result.txt") &&
          patch.includes("+修改已验证"), "git.diff did not return the UTF-8 patch");
      } finally { stream.reset(); }

    } finally {
      stop();
      result.client.close();
      result.daemon.stop();
      await result.mock.stop();
    }
  },
);
