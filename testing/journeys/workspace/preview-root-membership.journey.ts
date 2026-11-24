import { fetchPreview } from "../../framework/public.ts";
import { act } from "../../framework/drivers/client.ts";
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

import { AssetPreviewError_ } from "@genehub/workbench/client";

import { defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.workspace.preview-root-membership",
    title: "Preview accepts only root handles owned by its workspace",
    oracle: "member-qualified preview succeeds; rootless and foreign-root locators are 403",
    catches: ["single-root fallback bypasses membership", "foreign root substitutes local bytes"],
    tags: ["core", "workspace", "filesystem", "authorization", "parity"],
    expectedDurationMs: 20_000,
    timeoutMs: 60_000,
    surfaces: ["daemon", "workbench-client"],
    requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    writeFileSync(path.join(t.env.workspace, "guide.txt"), "member bytes");
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const member = await fetchPreview(opened.client,
        opened.workspaceId,
        `${opened.rootHandle}/guide.txt`,
      );
      t.assertions.assert(
        new TextDecoder().decode(member.bytes) === "member bytes",
        "member-qualified preview returned the wrong bytes",
      );

      const foreignRoot = path.join(t.env.root, "foreign-workspace");
      mkdirSync(foreignRoot, { recursive: true });
      writeFileSync(path.join(foreignRoot, "guide.txt"), "foreign bytes");
      const foreign = await act(opened.client, "workspace.open", { root: foreignRoot });
      t.assertions.assert(Boolean(foreign?.id), "no workspace identity in the action result");
      if (!foreign) throw new Error("foreign workspace.open failed");
      const foreignHandle = foreign.folders[0]?.rootHandle;
      t.assertions.assert(Boolean(foreignHandle), "foreign workspace has no rootHandle");
      if (!foreignHandle) throw new Error("foreign workspace has no rootHandle");

      mkdirSync(path.join(opened.workspaceRoot, foreignHandle), { recursive: true });
      writeFileSync(
        path.join(opened.workspaceRoot, foreignHandle, "guide.txt"),
        "decoy bytes",
      );

      for (const locator of ["guide.txt", `${foreignHandle}/guide.txt`]) {
        try {
          await fetchPreview(opened.client, opened.workspaceId, locator);
          t.assertions.assert(false, `preview accepted non-member locator ${locator}`);
        } catch (error) {
          t.assertions.assert(
            error instanceof AssetPreviewError_,
            `preview failed as ${String(error)}`,
          );
          if (!(error instanceof AssetPreviewError_)) throw error;
          t.assertions.assert(
            error.status === 403,
            `preview accepted or misclassified ${locator}: ${error.status}`,
          );
        }
      }
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
