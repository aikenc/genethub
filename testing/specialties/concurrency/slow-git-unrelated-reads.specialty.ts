import { act } from "../../framework/drivers/client.ts";
import { fileTreeFromSync, gitStatusFromSync } from "@genehub/workbench/client";
import { chmodSync, existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import path from "node:path";

import { defineSpecialty } from "../../framework/public.ts";

defineSpecialty(
  {
    id: "specialty.concurrency.slow-git-unrelated-reads",
    title: "A slow git.status does not stall unrelated daemon reads",
    oracle: "Unrelated workspace and tree reads finish in under 500ms during slow Git, and retiring a workspace rejects its in-flight status and patch reads",
    catches: ["git Process::Run holds the daemon message loop", "a cold Git read publishes after its workspace retires", "a Git patch belongs to a retired workspace root"],
    tags: ["network-risk-v2", "core", "concurrency", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 20_000,
    timeoutMs: 60_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const git = spawnSync("which", ["git"], { encoding: "utf8" });
    t.assertions.assert(git.status === 0, "git is not on PATH");
    const realGit = git.stdout.trim();
    const wrapperDir = path.join(t.env.root, "slow-bin");
    mkdirSync(wrapperDir, { recursive: true });
    const marker = path.join(wrapperDir, "git-started");
    const hold = path.join(wrapperDir, "hold-git");
    writeFileSync(
      path.join(wrapperDir, "git"),
      `#!/bin/sh\n: > ${JSON.stringify(marker)}\nwhile test -e ${JSON.stringify(hold)}; do sleep 0.05; done\nsleep 0.9\nexec ${JSON.stringify(realGit)} "$@"\n`,
    );
    chmodSync(path.join(wrapperDir, "git"), 0o755);
    t.env.env.PATH = `${wrapperDir}${path.delimiter}${t.env.env.PATH ?? process.env.PATH ?? ""}`;

    const gitRoot = path.join(t.env.root, "git-canary");
    mkdirSync(gitRoot, { recursive: true });
    t.data.git.init(gitRoot);
    writeFileSync(path.join(gitRoot, "tracked.txt"), "content\n");

    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const reader = await t.flows.main.openSecondClient(opened, "canary-git-read");
    try {
      const extra = await act(opened.client, "workspace.open", { root: gitRoot });
      t.assertions.assert(Boolean(extra?.id), "no workspace identity in the action result");
      const workspaceId = Boolean(extra) ? extra.id : "";
      const gitStatus = opened.client.readScope("git-status", { workspaceId }).then(gitStatusFromSync);
      await t.tools.waitUntil(() => existsSync(marker), 10_000);
      const readStarted = Date.now();
      const listed = await reader.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      const readMs = Date.now() - readStarted;
      const treeStarted = Date.now();
      const tree = fileTreeFromSync(await reader.readScope("file-tree", { workspaceId, path: null, depth: 1 }));
      const treeMs = Date.now() - treeStarted;
      t.assertions.assert(Array.isArray(listed), `workspace.list returned ${typeof listed}`);
      t.assertions.assert(tree.isDir, "file.tree result has no root directory");
      t.assertions.assert(readMs < 500, `unrelated read during slow git took ${readMs}ms`);
      t.assertions.assert(treeMs < 500, `unrelated file.tree during slow git took ${treeMs}ms`);
      const status = await gitStatus;
      t.assertions.assert(Array.isArray(status.changes), "git.status changes are missing");

      rmSync(marker, { force: true });
      writeFileSync(hold, "");
      const pending = opened.client.readScope("git-status", { workspaceId });
      void pending.catch(() => {});
      try {
        await t.tools.waitUntil(() => existsSync(marker), 10_000);
        await act(reader, "workspace.lifecycle", { workspaceId, operation: "remove" });
      } finally { rmSync(hold, { force: true }); }
      await t.assertions.expectProtocolCode(() => pending, "notFound");

      const reopened = await act(reader, "workspace.open", { root: gitRoot });
      t.assertions.assert(reopened.id === workspaceId, "reopening did not restore the same workspace identity");
      rmSync(marker, { force: true });
      writeFileSync(hold, "");
      const patch = opened.client.stream({ method: "git.diff", metadata: { workspaceId }, bodyLength: 0 });
      try {
        try {
          await patch.finish();
          await t.tools.waitUntil(() => existsSync(marker), 10_000);
          await act(reader, "workspace.lifecycle", { workspaceId, operation: "remove" });
        } finally { rmSync(hold, { force: true }); }
        const head = await patch.responseHead;
        t.assertions.assert(head.status === 404 && head.error?.code === "notFound",
          "Git patch returned a result from a retired workspace root");
      } finally { patch.reset(); }
    } finally {
      reader.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
