import { writeWorkspaceFile } from "../../framework/public.ts";
import { fileTreeFromSync } from "@genehub/workbench/client";
import { mkdirSync, renameSync, writeFileSync } from "node:fs";
import path from "node:path";

import type { DirectoryListing, FileNode } from "@genehub/proto";
import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.workspace.browse-and-edit",
    title: "Files can be browsed and edited through the workspace",
    oracle: "file.tree shows src/ and file.write changes disk; the shallow scope promptly emits external edits and recovers after the watched directory is replaced",
    catches: ["tree from memory", "write ignored", "native watch still attached to the replaced directory"],
    tags: ["core", "workspace", "filesystem", "parity"],
    expectedDurationMs: 20_000,
    timeoutMs: 60_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["genet-cli", "@genehub/workbench/client"],
  },
  async (t) => {
    mkdirSync(path.join(t.env.workspace, "src"), { recursive: true });
    writeFileSync(path.join(t.env.workspace, "src/main.rs"), "fn main() {}");
    writeFileSync(path.join(t.env.workspace, "README.md"), "# hi");
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    let directory: FileNode | undefined;
    let observationError: string | undefined;
    let resumed: FileNode | undefined;
    let stopResumed: (() => void) | undefined;
    const stop = opened.client.watchScope("file-tree", {
      query: { workspaceId: opened.workspaceId, path: `${opened.rootHandle}/src`, depth: 1 },
      onError: message => { observationError = message; },
    }).subscribe(objects => { directory = fileTreeFromSync(objects); });
    try {
      const listing = await opened.client.readScope<DirectoryListing>("directory.list", { path: t.env.workspace });
      t.assertions.assert(listing.directories.some(entry => entry.name === "src"), "directory picker did not list src");
      await t.assertions.expectProtocolCode(() => opened.client.readScope("directory.list", { path: [] }), "badRequest");
      const tree = fileTreeFromSync(await opened.client.readScope("file-tree", { workspaceId: opened.workspaceId, path: null, depth: 3 }));
      await t.tools.waitUntil(() => directory?.children?.some(node => node.name === "main.rs") ?? false, 10000);
      const scopedTree = fileTreeFromSync(await opened.client.readScope("file-tree", {
        workspaceId: opened.workspaceId, path: `${opened.rootHandle}/src`, depth: 1,
      }));
      t.assertions.assert(scopedTree.children?.some(node => node.name === "main.rs"),
        "one-shot read of an actively watched file scope returned a different tree");
      const children = tree.children ?? [];
      t.assertions.assert(
        children.some((node) => node.name === "src" && node.isDir),
        "src directory missing from file.tree",
      );
      await writeWorkspaceFile(opened.client, opened.workspaceId, `${opened.rootHandle}/src/main.rs`, 'fn main() { println!("edited"); }');
      t.assertions.fileEquals(opened.workspaceRoot, "src/main.rs", 'fn main() { println!("edited"); }');
      const bytes = Buffer.byteLength('fn main() { println!("edited"); }');
      await t.tools.waitUntil(() => directory?.children?.some(node => node.name === "main.rs" && node.size === bytes) ?? false, 10000);
      const externalAt = performance.now();
      writeFileSync(path.join(t.env.workspace, "src/external.rs"), "pub fn fresh() {}");
      const fresh = fileTreeFromSync(await opened.client.readScope("file-tree", {
        workspaceId: opened.workspaceId, path: `${opened.rootHandle}/src`, depth: 1,
      }));
      t.assertions.assert(fresh.children?.some(node => node.name === "external.rs"),
        "finite read relied on the previous confirmed file tree");
      await t.tools.waitUntil(() => directory?.children?.some(node => node.name === "external.rs") ?? false, 3000);
      t.note(JSON.stringify({ externalChangeMs: Math.round(performance.now() - externalAt) }));
      t.assertions.assert(!observationError, "workspace file observation reported an error");
      renameSync(path.join(t.env.workspace, "src"), path.join(t.env.workspace, "old-src"));
      await t.tools.waitUntil(() => typeof observationError === "string", 3000);
      observationError = undefined;
      mkdirSync(path.join(t.env.workspace, "src"));
      writeFileSync(path.join(t.env.workspace, "src/new.rs"), "fn replacement() {}");
      await t.tools.waitUntil(() => directory?.children?.some(node => node.name === "new.rs") ?? false, 3000);
      const lastSeen = directory;
      stop();
      writeFileSync(path.join(t.env.workspace, "src/while-closed.rs"), "fn closed() {}");
      stopResumed = opened.client.watchScope("file-tree", {
        query: { workspaceId: opened.workspaceId, path: `${opened.rootHandle}/src`, depth: 1 },
        onError: error => { observationError = error; },
      }).subscribe(objects => { resumed = fileTreeFromSync(objects); });
      await t.tools.waitUntil(() => resumed?.children?.some(node => node.name === "while-closed.rs") ?? false, 10000);
      t.assertions.assert(directory === lastSeen, "closed observation received a later update");
      t.assertions.assert(!observationError, "reopened file observation reported an error");
    } finally {
      stopResumed?.();
      stop();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
