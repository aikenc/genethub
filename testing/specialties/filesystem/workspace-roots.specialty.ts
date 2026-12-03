import { act } from "../../framework/drivers/client.ts";
import type { CatalogWorkspaceRow, FileNode, SessionPageResult } from "@genehub/proto";
import { fileTreeFromSync } from "@genehub/workbench/client";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import {
  cliEnvelope,
  defineSpecialty,
  runGenet,
  runGenetAsync,
} from "../../framework/public.ts";

defineSpecialty(
  {
    id: "specialty.filesystem.saved-workspace-add-root",
    title:
      "A saved Agent gains a directory without changing its identity or existing roots",
    oracle:
      "Workspace root edits agree in the action reply, saved file and open file tree. Confirmed preview pins appear and disappear in the open directory, and reopening retains root handles.",
    catches: [
      "workspace identity replaced",
      "existing settings lost",
      "duplicate root added",
      "failed addition corrupts saved workspace",
      "root handle changes on reopen",
      "open file tree never receives confirmed root membership",
      "open directory never receives confirmed preview pin changes",
      "parallel preview edits overwrite a confirmed entry",
      "CLI confirms a new preview pin beyond the directory's manifest limits",
      "a malformed preview manifest hides confirmed pins or loses the CLI error",
      "a directory read racing a root change cannot confirm the workspace page",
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
    surfaces: ["daemon", "workbench-client", "genet-cli"],
    productInterfaces: ["workspace.addRoot", "workspace.open", "file.tree", "session.page", "genet preview"],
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
      writeFileSync(path.join(first, "pin.md"), "# Project entry");
      const cli = (args: string[]) => runGenetAsync(opened.daemon.genet, args, opened.daemon.env, { cwd: first });
      let catalogRow: CatalogWorkspaceRow | undefined;
      const stopDirectory = opened.client.watchScope("directory").subscribe(objects => {
        catalogRow = objects.get(JSON.stringify(["workspace", id])) as CatalogWorkspaceRow | undefined;
      });
      try {
        await t.tools.waitUntil(() => catalogRow?.workspace.id === id, 5000);
        const addedPin = await cli(["preview", "add", "--workspace", id, "--title", "Project entry", "--entry", "pin.md", "--id", "root-pin"]);
        const savedPin = cliEnvelope(addedPin.stdout);
        t.assertions.assert(addedPin.code === 0 && savedPin?.type === "preview.add" &&
          savedPin.data?.workspaceId === id && savedPin.data?.projectRoot === opened.workspaceRoot,
          "preview add did not use the confirmed code-workspace owner");
        await t.tools.waitUntil(() => catalogRow?.workspace.previewEntries?.some(pin => pin.id === "root-pin") ?? false, 5000);
        const listedPin = await cli(["preview", "list"]);
        const pins = cliEnvelope(listedPin.stdout);
        t.assertions.assert(listedPin.code === 0 && pins?.type === "preview.list" && pins.data?.workspaceId === id &&
          JSON.stringify(pins.data?.entries) === JSON.stringify([savedPin?.data?.entry]),
          "implicit preview list did not resolve the same project and disk entry");
        const removedPin = await cli(["preview", "remove", "root-pin", "--workspace", id]);
        t.assertions.assert(removedPin.code === 0 && cliEnvelope(removedPin.stdout)?.data?.total === 0,
          "preview removal did not confirm deletion of the same pin");
        await t.tools.waitUntil(() => catalogRow !== undefined && !catalogRow.workspace.previewEntries?.length, 5000);
        writeFileSync(path.join(first, "other-pin.md"), "# Another entry");
        const siblings = await Promise.all(["pin.md", "other-pin.md"].map(entry =>
          cli(["preview", "add", "--workspace", id, "--title", "__Parallel__中 Entry--", "--entry", entry])));
        t.assertions.assert(siblings.every(result => result.code === 0), "parallel preview pins did not both succeed");
        const addedEntries = siblings.map(result =>
          (cliEnvelope(result.stdout)?.data?.entry as { id: string; entry: string } | undefined));
        t.assertions.assert(addedEntries.every(Boolean) &&
          JSON.stringify(addedEntries.map(entry => entry?.id).sort()) === '["parallel-entry","parallel-entry-2"]',
          "parallel preview pins lost the canonical slug or allocated the same id");
        await t.tools.waitUntil(() => catalogRow?.workspace.previewEntries?.length === 2, 5000);
        const concurrentList = cliEnvelope((await cli(["preview", "list"])).stdout);
        t.assertions.assert(Array.isArray(concurrentList?.data?.entries) && concurrentList.data.entries.length === 2,
          "parallel preview edits did not leave two confirmed entries");

        const manifest = path.join(opened.workspaceRoot, ".genethub", "preview-entries.json");
        const original = readFileSync(manifest);
        try {
          const extraPin = "over-the-limit.md";
          writeFileSync(path.join(first, extraPin), "# A pin outside the limit");
          const manifestOf = (entries: object[]) => JSON.stringify({ schema: "genet.preview-entries.v1", entries });
          const full = Array.from({ length: 32 }, (_, i) => {
            const entry = `pin-${i}.md`;
            writeFileSync(path.join(first, entry), "# Confirmed pin");
            return { id: `pin-${i}`, title: `Pin ${i}`, entry };
          });
          const nearSizeLimit = { id: "large", title: "Large", entry: "pin.md", padding: "" };
          nearSizeLimit.padding = "x".repeat(64 * 1024 - Buffer.byteLength(manifestOf([nearSizeLimit])));
          for (const entries of [full, [nearSizeLimit]]) {
            const before = manifestOf(entries);
            writeFileSync(manifest, before);
            await t.tools.waitUntil(() => catalogRow?.workspace.previewEntries?.length === entries.length, 5000);
            const overflow = await cli(["preview", "add", "--workspace", id, "--title", "Overflow", "--entry", extraPin]);
            t.assertions.assert(overflow.code !== 0 && cliEnvelope(overflow.stdout)?.error?.code === "previewEntryError",
              "preview add confirmed a pin the directory cannot display");
            t.assertions.assert(readFileSync(manifest, "utf8") === before, "a refused preview pin changed the confirmed manifest");
          }
          const legacy = [...full, nearSizeLimit, { ...nearSizeLimit, id: "legacy" }];
          writeFileSync(manifest, manifestOf(legacy));
          const trimmed = await cli(["preview", "remove", "legacy", "--workspace", id]);
          t.assertions.assert(trimmed.code === 0 && cliEnvelope(trimmed.stdout)?.data?.total === 33,
            "an over-limit legacy manifest could no longer be repaired");
          writeFileSync(manifest, original);
          await t.tools.waitUntil(() => catalogRow?.workspace.previewEntries?.length === 2, 5000);
          const confirmedPins = JSON.stringify(catalogRow?.workspace.previewEntries);
          writeFileSync(manifest, "{");
          const invalid = await cli(["preview", "list"]);
          t.assertions.assert(invalid.code !== 0 && cliEnvelope(invalid.stdout)?.error?.code === "previewEntryError",
            "CLI lost the invalid preview JSON error");
          const renamed = "Workspace with an invalid preview manifest";
          await act(opened.client, "workspace.rename", { workspaceId: id, name: renamed });
          await t.tools.waitUntil(() => catalogRow?.workspace.name === renamed, 5000);
          t.assertions.assert(JSON.stringify(catalogRow?.workspace.previewEntries) === confirmedPins,
            "a malformed manifest hid the last confirmed pins on a new directory publication");
        } finally {
          writeFileSync(manifest, original);
        }
        await t.tools.waitUntil(() => catalogRow?.workspace.previewEntries?.length === 2, 5000);
      } finally {
        stopDirectory();
      }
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
          const readPage = () => opened.client.readScope<SessionPageResult[]>("session.page", {
            requests: [{ workspaceId: id, limit: 10, cursor: null }], includeArchived: false,
          });
          const [addedByDevice, ...reads] = await Promise.all([
            act(observer.client, "workspace.addRoot", { workspaceId: id, root: second }),
            readPage(), readPage(),
          ]);
          if (!addedByDevice) throw new Error("complete paired device cannot add a root");
          t.assertions.assert(reads.every(pages => pages.length === 1 && pages[0]?.workspaceId === id && !pages[0].error),
            "a concurrent scoped read did not confirm the workspace page");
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

      const dataConfig = path.join(t.env.data, "config.json");
      const oldWorkspace = readFileSync(source, "utf8");
      const oldConfig = readFileSync(dataConfig);
      const third = path.join(opened.workspaceRoot, "third");
      mkdirSync(third);
      writeFileSync(path.join(third, "recovered.txt"), "bundle-recovery");
      const recovered = await act(opened.client, "workspace.addRoot", { workspaceId: id, root: third });
      if (!recovered) throw new Error("preparing interrupted workspace registration failed");
      const nextWorkspace = readFileSync(source, "utf8");
      const nextConfig = readFileSync(dataConfig);
      const stopped = runGenet(opened.daemon.genet, ["daemon", "stop"], opened.daemon.env);
      t.assertions.assert(stopped.code === 0, "daemon stop before recovery fixture failed");
      writeFileSync(source, oldWorkspace);
      writeFileSync(dataConfig, oldConfig);
      writeFileSync(path.join(t.env.data, "config.workspace-transaction"), JSON.stringify({
        workspace_path: source,
        expected_workspace: oldWorkspace,
        next_workspace: nextWorkspace,
        expected_config: [...oldConfig],
        next_config: [...nextConfig],
      }), { mode: 0o600 });
      const started = runGenet(opened.daemon.genet, ["daemon", "start"], opened.daemon.env);
      t.assertions.assert(started.code === 0, "daemon startup did not recover interrupted workspace bundle");
      const recoveredClient = await t.flows.main.openSecondClient(opened, "root-bundle-recovery");
      try {
        const bundle = await recoveredClient.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
        t.assertions.assert(
          Array.isArray(bundle) &&
            JSON.stringify(bundle.find((workspace) => workspace.id === id)?.folders) ===
              JSON.stringify(recovered.folders) &&
            readFileSync(source, "utf8") === nextWorkspace &&
            !existsSync(path.join(t.env.data, "config.workspace-transaction")),
          "restart exposed a mixed workspace/config registration or retained the recovery journal",
        );
      } finally {
        recoveredClient.close();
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
            JSON.stringify(recovered.folders),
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
            JSON.stringify(recovered.folders),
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
