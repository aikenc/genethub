import { act } from "../../framework/drivers/client.ts";
import type { FileNode } from "@genehub/proto";
import { fileTreeFromSync } from "@genehub/workbench/client";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import {
  defineSpecialty,
  runGenet,
} from "../../framework/public.ts";

defineSpecialty(
  {
    id: "specialty.filesystem.saved-workspace-add-root",
    title:
      "A saved Agent gains a directory without changing its identity or existing roots",
    oracle:
      "The public addRoot reply, saved workspace file and already open file tree agree; duplicate/invalid requests leave membership unchanged and reopening retains handles",
    catches: [
      "workspace identity replaced",
      "existing settings lost",
      "duplicate root added",
      "failed addition corrupts saved workspace",
      "root handle changes on reopen",
      "open file tree never receives confirmed root membership",
    ],
    tags: ["core", "filesystem", "workspace-roots"],
    llm: { default: "none" },
    expectedDurationMs: 15000,
    timeoutMs: 90000,
    resources: {
      environments: 1,
      cpu: 1,
      memoryMb: 512,
      io: 1,
      browser: 0,
      pool: "standard",
    },
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["workspace.addRoot", "workspace.open", "file.tree"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({
      openRoot: t.openRoot,
      lease: t.env,
    });
    try {
      const first = path.join(opened.workspaceRoot, "first"),
        second = path.join(opened.workspaceRoot, "second");
      mkdirSync(first);
      mkdirSync(second);
      writeFileSync(path.join(second, "proof.txt"), "added-root");
      const source = path.join(opened.workspaceRoot, "saved.code-workspace");
      writeFileSync(
        source,
        '{ // user settings\n "folders": [{"path":"first", "name":"Primary"}], "settings":{"editor.tabSize":7}, "extensions":{"recommendations":["example.tool"]}}',
      );
      const before = await act(opened.client, "workspace.open", { root: source });
      if (!before)
        throw new Error("open did not return saved workspace");
      t.assertions.assert(before.id === opened.workspaceId, "saved file split its owning directory identity");
      const plainRoot = path.join(opened.workspaceRoot, "plain-folder");
      mkdirSync(plainRoot);
      const plain = await act(opened.client, "workspace.open", { root: plainRoot });
      if (!plain) throw new Error("plain folder did not open");
      const id = before.id,
        firstHandle = before.folders[0]!.rootHandle;
      let watched: FileNode | undefined;
      const stopWatching = opened.client.watchScope("file-tree", {
        query: { workspaceId: id, path: null, depth: 1 },
      }).subscribe(objects => { watched = fileTreeFromSync(objects); });
      try {
        await t.tools.waitUntil(() => watched?.children?.length === 1, 5000);
        const observer = await t.flows.main.pairDevice(
          opened.client, opened.daemon, "root-observer",
        );
        try {
          const addedByDevice = await act(observer.client, "workspace.addRoot", { workspaceId: id, root: second });
          if (!addedByDevice) throw new Error("complete paired device cannot add a root");
          const newHandle = addedByDevice.folders[1]?.rootHandle;
          await t.tools.waitUntil(
            () => watched?.children?.some(folder => folder.path === newHandle) ?? false,
            5000,
          );
        } finally {
          observer.client.close();
        }
      } finally {
        stopWatching();
      }
      const added = await act(opened.client, "workspace.addRoot", { workspaceId: id, root: second });
      if (!added)
        throw new Error("addRoot did not return workspace");
      t.assertions.assert(
        added.id === id &&
          added.folders.length === 2 &&
          added.folders[0]!.rootHandle === firstHandle,
        "identity/order changed",
      );
      const disk = JSON.parse(readFileSync(source, "utf8"));
      t.assertions.assert(
        disk.settings["editor.tabSize"] === 7 &&
          disk.extensions.recommendations[0] === "example.tool" &&
          disk.folders[0].name === "Primary",
        "unknown configuration fields lost",
      );
      const tree = fileTreeFromSync(await opened.client.readScope("file-tree", {
          workspaceId: id,
          path: added.folders[1]!.rootHandle,
          depth: 1,
        }));
      t.assertions.assert(
        JSON.stringify(tree).includes("proof.txt"),
        "added root not accessible",
      );
      const committed = readFileSync(source, "utf8");
      await act(opened.client, "workspace.addRoot", { workspaceId: id, root: second });
      t.assertions.assert(
        readFileSync(source, "utf8") === committed,
        "duplicate addition changed file",
      );
      for (const [workspaceId, root] of [
        [id, path.join(second, "missing")],
        [id, path.join(second, "proof.txt")],
        [plain.id, second],
      ]) {
        let rejected = false;
        try {
          await act(opened.client, "workspace.addRoot", { workspaceId: workspaceId!, root: root! });
        } catch {
          rejected = true;
        }
        t.assertions.assert(
          rejected && readFileSync(source, "utf8") === committed,
          `invalid addition ${root} to ${workspaceId} accepted or altered source`,
        );
      }
      const restart = runGenet(
        opened.daemon.genet,
        ["daemon", "restart"],
        opened.daemon.env,
      );
      t.assertions.assert(restart.code === 0, "daemon restart failed");
      const afterRestart = await t.flows.main.openSecondClient(
        opened,
        "root-restart",
      );
      const durable = await afterRestart.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      t.assertions.assert(
        Array.isArray(durable) &&
          JSON.stringify(durable.find((w) => w.id === id)?.folders) ===
            JSON.stringify(added.folders),
        "restart lost directory membership",
      );
      afterRestart.close();
      const reopenedClient = await t.flows.main.openSecondClient(
        opened,
        "root-reopen",
      );
      const reopened = await act(reopenedClient, "workspace.open", { root: source });
      t.assertions.assert(
        Boolean(reopened) &&
          reopened.id === id &&
          JSON.stringify(reopened.folders) ===
            JSON.stringify(added.folders),
        "reopening lost identity or handles",
      );
      reopenedClient.close();
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
