import { fetchPreview } from "../../framework/public.ts";
import { act } from "../../framework/drivers/client.ts";
import type { AccessReport, FileAccessInfo } from "@genehub/proto";
import { mkdir, writeFile, symlink, readFile, readdir, unlink } from "node:fs/promises";
import path from "node:path";
import { AssetPreviewError_, ProtocolError_ } from "@genehub/workbench/client";
import type { PreviewFeedbackOperation } from "@genehub/proto";
import { defineJourney, runGenetAsync, openWorkspacePeer } from "../../framework/public.ts";

defineJourney({
  id: "journey.workspace.machine-file-preview",
  title: "Full connections preview ordinary absolute files and preserve evidence scope",
  oracle: "A real local WASI daemon previews ordinary files outside the workspace registry, merges project/manual roots with CAS, confines registered-root symlinks, and keeps unpublished and retired evidence private",
  catches: ["unregistered file denied to the full connection", "removed project remains in the directory", "one duplicate source revokes another", "CAS overwrites a newer policy", "symlink escapes a registered root", "private data exposed through preview", "feedback still depends on workspace mapping"],
  tags: ["core", "workspace", "filesystem", "authorization", "machine-preview"],
  llm: {default: "none"}, expectedDurationMs: 45_000, timeoutMs: 150_000, requiredRepos: ["cloud"],
  surfaces: ["daemon", "workbench-client", "genet-cli"],
  productInterfaces: ["@genehub/workbench/client", "genet file-access", "preview.feedback"],
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({openRoot: t.openRoot, lease: t.env});
  let peer: Awaited<ReturnType<typeof openWorkspacePeer>> | undefined;
  try {
    const client = opened.client;
    const access = await client.readScope<AccessReport>("access");
    t.assertions.assert(Array.isArray(access.items), "machine permission status did not use the authenticated state view");
    const read = (file: string) => fetchPreview(client, "", file);
    const denied = async (file: string) => {
      let refused = false;
      try { await read(file); } catch (error) { refused = error instanceof AssetPreviewError_ && [403, 404].includes(error.status); }
      t.assertions.assert(refused, "preview did not refuse a private or out-of-scope path");
    };
    const directories = () => client.readScope<FileAccessInfo>("file-access");
    t.assertions.assert(client.identity?.features?.includes("asset.preview.machine-file.v1"), "machine-file capability absent");
    const entry = path.join(opened.workspaceRoot, "entry.txt");
    await writeFile(entry, "exact machine bytes");
    const loaded = await read(entry);
    t.assertions.assert(new TextDecoder().decode(loaded.bytes) === "exact machine bytes" && loaded.metadata.absolutePath === entry, "machine locator returned wrong bytes or identity");
    const old = await fetchPreview(client, opened.workspaceId, `${opened.rootHandle}/entry.txt`);
    t.assertions.assert(old.metadata.version === loaded.metadata.version, "v2 adapter changed file identity");

    const extra = path.join(t.env.root, "extra");
    const similar = `${extra}-private`;
    await mkdir(extra); await mkdir(similar);
    const external = path.join(extra, "outside.txt"), secret = path.join(similar, "secret.txt");
    await writeFile(external, "manual bytes"); await writeFile(secret, "not shared");
    const readText = async (file: string) => new TextDecoder().decode((await read(file)).bytes);
    t.assertions.assert(await readText(external) === "manual bytes" && await readText(secret) === "not shared",
      "full connection could not preview unregistered ordinary files");
    t.assertions.assert(!(await directories()).directories.some(row => [extra, similar].includes(row.absolutePath)),
      "preview added unregistered directories to the share policy");
    const directory = client.watchScope("directory", { query: true });
    const workspaceKey = JSON.stringify(["workspace", opened.workspaceId]);
    const stopDirectory = directory.subscribe(() => {});
    try {
      await directory.ready();
      t.assertions.assert(directory.snapshot()?.has(workspaceKey), "workspace directory did not produce its own object");
      const before = await directories();
      const watched = client.watchScope("file-access");
      const stop = watched.subscribe(() => {});
      try {
        await watched.ready();
        const configured = await act(client, "fileAccess.configure", {
          expectedRevision: before.revision, additionalDirectories: [extra],
        });
        t.assertions.assert(configured.additionalDirectories.includes(extra) && configured.revision !== before.revision,
          "manual directory was not confirmed by the committed policy");
        await t.tools.waitUntil(() => watched.snapshot()?.additionalDirectories.includes(extra) === true, 10_000);
        const currentDirectory = await client.readScope("directory", true);
        t.assertions.assert(currentDirectory.has(workspaceKey), "policy update displaced the associated workspace snapshot");
        await directory.refresh();
        t.assertions.assert(directory.snapshot()?.has(workspaceKey), "ordinary watch refresh did not accept a fresh directory snapshot");
      } finally { stop(); }
      let conflict = false;
      try { await act(client, "fileAccess.configure", {expectedRevision: before.revision, additionalDirectories: []}); }
      catch (error) { conflict = error instanceof ProtocolError_ && error.detail.code === "conflict"; }
      t.assertions.assert(conflict && (await directories()).additionalDirectories.includes(extra), "stale CAS changed policy");
    } finally { stopDirectory(); }
    t.assertions.assert(new TextDecoder().decode((await read(external)).bytes) === "manual bytes", "manual directory did not authorize its file");

    // The WASI product must keep the capability boundary, not merely pass a
    // native helper test while its deployed guest opens an ambient path.
    await symlink(similar, path.join(extra, "escape"), process.platform === "win32" ? "junction" : "dir");
    await denied(path.join(extra, "escape", "secret.txt"));
    const project = await act(client, "workspace.open", {root: extra});
    if (!project) throw new Error("extra project not opened");
    const container = path.join(t.env.root, "container"); await mkdir(container);
    const definition = path.join(container, "shared.code-workspace");
    await writeFile(definition, JSON.stringify({folders: [{path: extra}]}));
    const second = await act(client, "workspace.open", {root: definition});
    if (!second) throw new Error("second registration not opened");
    const origins = (await directories()).directories.find(row => row.absolutePath === extra);
    t.assertions.assert(origins?.additional && origins.workspaceIds.length === 2, "root sources were flattened or lost");
    await act(client, "workspace.lifecycle", { operation: "remove",workspaceId: project.id});
    const current = await directories();
    const removed = await runGenetAsync(opened.daemon.genet,
      ["file-access", "configure", "--expected-revision", current.revision], opened.daemon.env);
    t.assertions.assert(removed.code === 0, "CLI reported failure after the policy write");
    const committed = JSON.parse(removed.stdout) as { schema: string; type: string; data: FileAccessInfo };
    t.assertions.assert(committed.schema === "genet.cli/v1" &&
      committed.type === "file-access.configure" && committed.data.additionalDirectories.length === 0 &&
      committed.data.revision !== current.revision && committed.data.revision === (await directories()).revision,
      "CLI did not return the confirmed policy revision after its successful write");
    t.assertions.assert(new TextDecoder().decode((await read(external)).bytes) === "manual bytes", "removing two sources revoked the remaining project source");
    await act(client, "workspace.lifecycle", { operation: "remove",workspaceId: second.id});
    t.assertions.assert(!(await directories()).directories.some(row => row.absolutePath === extra),
      "removing the last source left its directory registered");
    t.assertions.assert(await readText(external) === "manual bytes", "removal restricted full OS access");

    const info = await act(client, "preview.feedback", {workspaceId: "", operation: {kind: "source", path: entry}});
    if (info.kind !== "source") throw new Error("absolute feedback source absent");
    const draft = await act(client, "preview.feedback", {workspaceId: "", operation: {kind: "open", path: entry, version: loaded.metadata.version, draftId: null}});
    if (draft.kind !== "draft") throw new Error("machine feedback draft absent");
    const records = await readdir(path.join(t.env.data, "preview-feedback", "machine-files", "drafts"));
    t.assertions.assert(records.includes(draft.data.id), "draft was not saved in machine-owned storage");
    const persisted = JSON.parse(await readFile(path.join(t.env.data, "preview-feedback", "machine-files", "drafts", draft.data.id, "draft.json"), "utf8"));
    t.assertions.assert(persisted.data.source.path === entry, "machine feedback lost the absolute identity");
    const submitted = await act(client, "preview.feedback", {workspaceId: "", operation: {kind: "submit", id: draft.data.id, description: "Machine feedback proof", annotationIds: [], bundlePaths: []}});
    if (submitted.kind !== "receipt") throw new Error("machine feedback receipt absent");
    const receiptFile = await read(submitted.data.workspacePath);
    t.assertions.assert(JSON.parse(new TextDecoder().decode(receiptFile.bytes)).id === draft.data.id, "ordinary preview cannot open the returned feedback link");
    await denied(path.join(path.dirname(submitted.data.workspacePath), "draft.json"));
    await denied(path.join(t.env.data, "config.json"));
    await symlink(secret, path.join(path.dirname(submitted.data.workspacePath), "unpublished.txt"));
    await denied(path.join(path.dirname(submitted.data.workspacePath), "unpublished.txt"));
    await unlink(path.join(path.dirname(submitted.data.workspacePath), "unpublished.txt"));
    t.assertions.assert(JSON.parse(await readFile(submitted.data.workspacePath, "utf8")).id === draft.data.id, "receipt points to a retired project path");
    const feedbackCli = await runGenetAsync(opened.daemon.genet, ["preview", "feedback", "show", draft.data.id], opened.daemon.env);
    t.assertions.assert(feedbackCli.code === 0 && feedbackCli.stdout.includes("Machine feedback proof"), "machine feedback CLI still requires a workspace locator");
    // Golden v1 on-disk Draft shape from the pre-migration product. Keep the
    // source directory intact while repeated public reads import it once.
    const legacySource = await act(client, "preview.feedback", {workspaceId: opened.workspaceId, operation: {kind: "source", path: `${opened.rootHandle}/entry.txt`}});
    if (legacySource.kind !== "source") throw new Error("legacy source absent");
    const oldId = `pf_${"1".repeat(32)}`;
    const oldDirectory = path.join(opened.workspaceRoot, ".genethub", "preview-feedback", "drafts", oldId);
    await mkdir(oldDirectory, {recursive: true});
    const oldRecord = JSON.stringify({data: {id: oldId, source: legacySource.data, review: {revision: 0, annotations: []}, bundles: [], receipt: null}, shareId: null, kind: "text", snapshot: "source.txt"});
    await writeFile(path.join(oldDirectory, "draft.json"), oldRecord);
    await writeFile(path.join(oldDirectory, "source.txt"), "exact machine bytes");
    for (let index = 0; index < 2; index++) {
      const restored = await act(client, "preview.feedback", {workspaceId: opened.workspaceId, operation: {kind: "draft", id: oldId}});
      t.assertions.assert(restored.kind === "draft" && restored.data.id === oldId && restored.data.source.version === loaded.metadata.version, "legacy feedback failed idempotent import");
    }
    t.assertions.assert(await readFile(path.join(oldDirectory, "draft.json"), "utf8") === oldRecord, "migration modified the original feedback record");
    const refresh = await runGenetAsync(opened.daemon.genet, ["workspace", "open", definition], opened.daemon.env);
    t.assertions.assert(refresh.code === 0 && refresh.stdout.includes(second.id), "formal registration refresh lost the existing workspace ID");
    const append = await runGenetAsync(opened.daemon.genet, ["workspace", "add-root", second.id, opened.workspaceRoot], opened.daemon.env);
    t.assertions.assert(append.code === 0 && append.stdout.includes(second.id), "formal add-root failed to preserve workspace identity");
    const cli = await runGenetAsync(opened.daemon.genet, ["file-access", "list"], opened.daemon.env);
    t.assertions.assert(cli.code === 0 && cli.stdout.includes("additionalDirectories"), "public directory CLI did not return the policy");
    // A real Cloud workspace route chooses placement for a complete connection.
    // It must retain directory confinement without inventing a project ACL.
    await act(client, "workspace.open", {root: extra});
    const foreign = await read(external);
    const foreignDraft = await act(client, "preview.feedback", {workspaceId: "", operation: {kind: "open", path: external, version: foreign.metadata.version, draftId: null}});
    if (foreignDraft.kind !== "draft") throw new Error("foreign draft absent");
    const foreignId = foreignDraft.data.id;
    peer = await openWorkspacePeer({openRoot: t.openRoot, lease: t.env, client, workspaceId: opened.workspaceId});
    const scoped = peer.client;
    const call = async (operation: PreviewFeedbackOperation) => {
      const reply = await act(scoped, "preview.feedback", {workspaceId: "", operation});
      return reply;
    };
    const refuse = async (action: () => Promise<unknown>) => {
      let rejected = false; try { await action(); } catch { rejected = true; }
      t.assertions.assert(rejected, "file resolver accepted an invalid path after directory revocation or a symlink escape");
    };
    t.assertions.assert(new TextDecoder().decode((await fetchPreview(scoped, "", entry)).bytes) === "exact machine bytes", "scoped absolute preview failed");
    await call({kind: "source", path: entry});
    const scopedDraft = await call({kind: "open", path: entry, version: loaded.metadata.version, draftId: null});
    if (scopedDraft.kind !== "draft") throw new Error("scoped draft absent");
    const scopeId = scopedDraft.data.id;
    const upload = await call({kind: "beginArtifact", id: scopeId, files: [{name: "note.txt", mime: "text/plain", bytes: 4}], metadata: {}});
    if (upload.kind !== "upload") throw new Error("scoped upload absent");
    await call({kind: "chunk", id: scopeId, uploadId: upload.data.uploadId, fileIndex: 0, offset: 0, dataBase64: Buffer.from("note").toString("base64")});
    const bundle = await call({kind: "finishArtifact", id: scopeId, uploadId: upload.data.uploadId});
    if (bundle.kind !== "artifact") throw new Error("scoped bundle absent");
    const scopeReceipt = await call({kind: "submit", id: scopeId, description: "Scoped preview feedback", annotationIds: [], bundlePaths: [bundle.data.workspacePath]});
    if (scopeReceipt.kind !== "receipt") throw new Error("scoped receipt absent");
    await call({kind: "read", id: scopeId});
    t.assertions.assert(new TextDecoder().decode((await fetchPreview(scoped, "", `${bundle.data.workspacePath}/note.txt`)).bytes) === "note", "scoped evidence link failed");
    await fetchPreview(scoped, "", scopeReceipt.data.workspacePath);
    await unlink(`${bundle.data.workspacePath}/note.txt`);
    await symlink(secret, `${bundle.data.workspacePath}/note.txt`);
    await refuse(() => fetchPreview(scoped, "", `${bundle.data.workspacePath}/note.txt`));
    const share = await call({kind: "share", path: entry, ttlSeconds: 3600, resources: []});
    if (share.kind !== "share") throw new Error("scoped share absent");
    await call({kind: "revoke", shareId: share.data.shareId});
    t.assertions.assert(new TextDecoder().decode((await fetchPreview(scoped, "", external)).bytes) === "manual bytes", "workspace locator narrowed a full connection's registered file access");
    t.assertions.assert((await call({kind: "source", path: external})).kind === "source", "full connection could not inspect another project's source");
    const across = await call({kind: "draft", id: foreignId});
    t.assertions.assert(across.kind === "draft" && across.data.id === foreignId, "full connection could not retrieve another project's draft");
    t.assertions.assert((await call({kind: "submit", id: foreignId, description: "cross-project feedback", annotationIds: [], bundlePaths: []})).kind === "receipt", "full connection could not submit another project's feedback");
    const crossShare = await call({kind: "share", path: entry, ttlSeconds: 3600, resources: [external]});
    if (crossShare.kind !== "share") throw new Error("full connection could not select registered resources across projects");
    await call({kind: "revoke", shareId: crossShare.data.shareId});
    const otherShare = await act(client, "preview.feedback", {workspaceId: "", operation: {kind: "share", path: external, ttlSeconds: 3600, resources: []}});
    if (otherShare.kind !== "share") throw new Error("foreign share absent");
    const otherShareId = otherShare.data.shareId;
    t.assertions.assert((await call({kind: "revoke", shareId: otherShareId})).kind === "ack", "full connection could not revoke another project’s share");
    await act(client, "workspace.lifecycle", { operation: "remove",workspaceId: opened.workspaceId});
    await act(client, "workspace.lifecycle", { operation: "remove",workspaceId: second.id});
    await denied(submitted.data.workspacePath);
    await refuse(() => fetchPreview(scoped, "", scopeReceipt.data.workspacePath));
    t.note("Real public Client/CLI with local WASI: v2/v3 file identity, unregistered files for full connections, live source union/removal, CAS, registered-root symlink confinement, cross-project full connection feedback and bounded explicit share manifests. Anonymous share rejection and revocation are exercised independently by specialty.page-experience.preview-sharing.");
  } finally { await peer?.close(); opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
