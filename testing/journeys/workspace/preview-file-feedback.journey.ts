import { fetchPreview } from "../../framework/public.ts";
import { act } from "../../framework/drivers/client.ts";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { existsSync } from "node:fs";
import type { PreviewFeedbackOperation, PreviewFeedbackResponse } from "@genehub/proto";
import { defineJourney, runGenetAsync } from "../../framework/public.ts";

defineJourney({
  id: "journey.workspace.preview-file-feedback",
  title: "Preview feedback belongs to a named root and immutable file version",
  oracle: "Second-root metadata names the project, root and owning machine; notes and bounded log uploads survive reload, receipts are immutable and readable through the public CLI",
  catches: ["opaque root path in info", "feedback bound to a session", "duplicate upload after retry", "submitted feedback remains writable", "different version resumes old evidence"],
  tags: ["core", "workspace", "filesystem", "preview-feedback"],
  llm: { default: "none" }, expectedDurationMs: 20_000, timeoutMs: 60_000,
  surfaces: ["daemon", "asset-preview", "genet-cli"],
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  productInterfaces: ["preview.feedback.write", "genet preview feedback show"],
}, async t => {
  const secondary = path.join(t.env.root, "secondary");
  await mkdir(secondary);
  await writeFile(path.join(secondary, "notes.md"), "# Original\n\nReview this line.\n");
  const config = path.join(t.env.workspace, "Friendly project.code-workspace");
  await writeFile(config, JSON.stringify({ folders: [{ name: "Primary", path: "." }, { name: "Assets", path: secondary }] }));
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  try {
    const ws = await act(opened.client, "workspace.open", { root: config });
    if (!ws) throw new Error("workspace.open did not return multi-root workspace");
    const workspaceId = ws.id;
    await act(opened.client, "workspace.rename", {workspaceId, name: "Friendly project"});
    const sourcePath = `${ws.folders[1]!.rootHandle}/notes.md`;
    const call = async (operation: PreviewFeedbackOperation): Promise<PreviewFeedbackResponse> => {
      const reply = await act(opened.client, "preview.feedback.write", { workspaceId, operation });
      return reply;
    };
    const hadFeedbackHome = existsSync(path.join(opened.workspaceRoot, ".genethub/preview-feedback"));
    const source = await opened.client.readScope("preview.feedback.source", {workspaceId, path: sourcePath});
    t.assertions.assert(existsSync(path.join(opened.workspaceRoot, ".genethub/preview-feedback")) === hadFeedbackHome, "metadata read initialized feedback storage");
    t.assertions.assert(source.rootName === "Assets" && source.displayPath.includes("Friendly project") && !source.displayPath.includes("r_"), `info still exposes the root handle instead of names: ${JSON.stringify(source)}`);
    t.assertions.assert(Boolean(source.machineName) && source.absolutePath === path.join(secondary, "notes.md"), "info omitted machine or owning absolute path");
    const created = await call({ kind: "open", path: sourcePath, version: source.version });
    if (created.kind !== "draft") throw new Error("missing feedback draft");
    t.assertions.assert(!existsSync(path.join(opened.workspaceRoot, ".genethub/preview-feedback")), "new feedback still writes into the project");
    const id = created.data.id;
    const annotation = { id: "ann-file-review", source: { root: { kind: "primary" as const }, relativePath: sourcePath, contentVersion: source.version }, target: { kind: "markdownLines" as const, startLine: 3, endLine: 3, excerpt: "Review this line." }, comment: "Keep the example", createdAtMs: Date.now() };
    await call({ kind: "upsert", id, annotation, expectedRevision: 0 });
    const retry = await call({ kind: "upsert", id, annotation, expectedRevision: 0 });
    t.assertions.assert(retry.kind === "draft" && retry.data.review.annotations.length === 1 && retry.data.review.revision === 1, "annotation retry duplicated evidence");
    const logs = Buffer.from('{"level":"error","message":"visitor log"}\n');
    const begun = await call({ kind: "beginArtifact", id, files: [{ name: "events.jsonl", mime: "application/x-ndjson", bytes: logs.length }], metadata: { purpose: "preview feedback" } });
    if (begun.kind !== "upload") throw new Error("missing artifact upload");
    const chunk = { kind: "chunk" as const, id, uploadId: begun.data.uploadId, fileIndex: 0, offset: 0, dataBase64: logs.toString("base64") };
    await call(chunk); await call(chunk);
    const bundle = await call({ kind: "finishArtifact", id, uploadId: begun.data.uploadId });
    if (bundle.kind !== "artifact") throw new Error("missing artifact bundle");
    await call({ kind: "finishArtifact", id, uploadId: begun.data.uploadId });
    const submit = { kind: "submit" as const, id, description: "Visitor feedback", annotationIds: [annotation.id], bundlePaths: [bundle.data.workspacePath] };
    const receipt = await call(submit);
    const repeated = await call(submit);
    t.assertions.assert(receipt.kind === "receipt" && JSON.stringify(receipt) === JSON.stringify(repeated), "submission retry changed receipt");
    if (receipt.kind !== "receipt") throw new Error("receipt absent");
    const record = await fetchPreview(opened.client, "", receipt.data.workspacePath);
    const manifest = await fetchPreview(opened.client, "", bundle.data.manifestPath);
    const evidence = await fetchPreview(opened.client, "", `${bundle.data.workspacePath}/events.jsonl`);
    t.assertions.assert(JSON.parse(new TextDecoder().decode(record.bytes)).id === id && JSON.parse(new TextDecoder().decode(manifest.bytes)).files.length === 1 && Buffer.from(evidence.bytes).equals(logs), "returned receipt or attachment link cannot be read by the real preview client");
    const restored = await opened.client.readScope("preview.feedback.draft", {workspaceId, id, source: {path: sourcePath, version: source.version}});
    t.assertions.assert(restored.receipt?.id === id && restored.bundles.length === 1, "reload lost receipt or duplicated logs");
    const resumed = await opened.client.readScope("preview.feedback.draft", {workspaceId, id});
    t.assertions.assert(JSON.stringify(resumed) === JSON.stringify(restored), "direct draft read and versioned reopen disagree");
    const rejected = [
      () => call({ kind: "upsert", id, annotation: { ...annotation, comment: "Changed" }, expectedRevision: 1 }),
      () => call({ ...submit, description: "Changed" }),
      () => opened.client.readScope("preview.feedback.draft", {workspaceId, id, source: {path: sourcePath, version: "other-version"}}),
    ];
    for (const action of rejected) {
      let denied = false;
      try { await action(); } catch { denied = true; }
      t.assertions.assert(denied, "accepted changed feedback or a foreign source version after submission");
    }
    const cli = await runGenetAsync(opened.daemon.genet, ["preview", "feedback", "show", id, "--workspace", workspaceId], opened.daemon.env);
    t.assertions.assert(cli.code === 0 && cli.stdout.includes("Visitor feedback") && cli.stdout.includes("visitor log") === false, "public feedback CLI did not retrieve the record with evidence references");
    t.note("Real daemon: named multi-root metadata, file/version notes, chunk/finish/submit retries, persisted receipt, immutable submission and public CLI retrieval.");
  } finally { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
