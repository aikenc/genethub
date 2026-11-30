import { act } from "../../framework/drivers/client.ts";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { ProtocolError_ } from "@genehub/workbench/client";
import { readAllSessions, defineSpecialty } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.daemon.cold-session-read-isolation",
  title: "Opening one cold conversation stays responsive with large unrelated metadata",
  oracle: "While twelve real sidebar queries read unrelated metadata, public session.get opens the selected cold conversation within one second; every list completes and drafts and preview annotations remain readable.",
  catches: ["cold conversation reads enumerate unrelated conversations", "a small session waits for unrelated metadata parsing", "point lookup loses native session identity"],
  tags: ["core", "performance", "session-read"], llm: { default: "none" },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  productInterfaces: ["session.create", "session.get", "session.drafts", "session.previewAnnotations.get"],
  surfaces: ["daemon", "filesystem", "workbench-client"],
  resources: { environments: 1, cpu: 2, memoryMb: 768, io: 2, browser: 0, pool: "standard" },
  expectedDurationMs: 15_000, timeoutMs: 180_000,
}, async t => {
  let opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  try {
    await t.flows.main.configureMockProvider(opened.client, opened.mock);
    const target = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
    const siblings: string[] = [];
    for (let index = 0; index < 64; index++) {
      siblings.push(await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId));
    }
    opened.client.close(); opened.daemon.stop(); await opened.mock.stop();
    opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    // Another compatible writer can add metadata fields. Populate them after
    // startup so the measurement concerns opening a conversation, not recovery.
    const extension = "x".repeat(2 * 1024 * 1024);
    for (const id of siblings) {
      const file = join(t.env.workspace, ".genethub", "sessions", id, "meta.json");
      const meta = JSON.parse(readFileSync(file, "utf8"));
      writeFileSync(file, JSON.stringify({ ...meta, futureExtension: extension }));
    }
    // User navigation competes with other windows and Team observers. Keep
    // those real public reads in flight rather than measuring an idle daemon.
    const background = Array.from({ length: 12 }, () => readAllSessions(opened.client, null, true));
    await new Promise(resolve => setTimeout(resolve, 50));
    const start = performance.now();
    const reply = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: target, recentRounds: 1 });
    const elapsed = performance.now() - start;
    const lists = await Promise.all(background);
    t.note(`coldSessionGetMs=${Math.round(elapsed)} unrelatedMetadataBytes=${64 * extension.length}`);
    t.assertions.assert(lists.every(list => Array.isArray(list) && list.some(session => session.id === target)), "background queries lost the native conversation");
    t.assertions.assert(Boolean(reply?.summary?.id) && reply.summary.id === target, "wrong native conversation opened");
    t.assertions.assert(elapsed < 1000, `small cold conversation took ${Math.round(elapsed)}ms with unrelated metadata`);
    const [drafts, annotations] = await Promise.all([
      opened.client.readScope<import("@genehub/proto").SessionDraft[]>("session.drafts", { sessionId: target }),
      opened.client.readScope<import("@genehub/proto").PreviewReviewDraft>("session.previewAnnotations.get", { sessionId: target }),
    ]);
    t.assertions.assert(Array.isArray(drafts) && Array.isArray(annotations.annotations), "cold read lost auxiliary session data");
  } finally { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});

defineSpecialty({
  id: "specialty.daemon.cold-session-read-boundaries",
  title: "Cold lookup retains project identity, future-format refusal and deletion fences",
  oracle: "After persistent copies are written while stopped, a real restart selects the newest correctly owned native ID, ignores a newer foreign-project-key copy, retains the destination's own conversation, and refuses a future layout, deleted leftover and path traversal.",
  catches: ["point lookup chooses a different project than the catalog", "a deleted directory resurrects", "an unsupported layout opens", "a session ID becomes a filesystem path", "a warm session remains readable from a removed project"],
  tags: ["core", "session-read", "recovery-depth"], llm: { default: "none" },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  productInterfaces: ["workspace.open", "session.create", "session.get", "session.delete", "session.list"],
  surfaces: ["daemon", "filesystem", "workbench-client"], expectedDurationMs: 10_000, timeoutMs: 120_000,
}, async t => {
  let o = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  try {
    await t.flows.main.configureMockProvider(o.client, o.mock);
    const target = await t.flows.main.createBuiltinSession(o.client, o.workspaceId);
    const foreign = await t.flows.main.createBuiltinSession(o.client, o.workspaceId);
    const future = await t.flows.main.createBuiltinSession(o.client, o.workspaceId);
    const deleted = await t.flows.main.createBuiltinSession(o.client, o.workspaceId);
    const metaPath = (root: string, id: string) => join(root, ".genethub", "sessions", id, "meta.json");
    const removed = readFileSync(metaPath(t.env.workspace, deleted), "utf8");
    await act(o.client, "session.delete", { sessionId: deleted });
    const otherRoot = join(t.env.root, "copied-project"); mkdirSync(otherRoot);
    const opened = await act(o.client, "workspace.open", { root: otherRoot });
    if (!opened) throw new Error("second project missing");
    const other = await t.flows.main.createBuiltinSession(o.client, opened.id);
    o.client.close(); o.daemon.stop(); await o.mock.stop();
    // Prepare external persistent state while stopped so startup, rather than
    // a background reconciliation race, owns this cold-lookup scenario.
    // Exercise externally written persistent state through the same disk format
    // used by real project copies and later compatible installations.
    const copy = JSON.parse(readFileSync(metaPath(t.env.workspace, target), "utf8"));
    copy.title = "newer project copy"; copy.updatedAtMs += 10_000;
    const destination = JSON.parse(readFileSync(metaPath(otherRoot, other), "utf8"));
    copy.projectKey = destination.projectKey; // valid destination ownership
    const wrongOwner = JSON.parse(readFileSync(metaPath(t.env.workspace, foreign), "utf8"));
    wrongOwner.title = "foreign-key copy must not move the original"; wrongOwner.updatedAtMs += 20_000;
    // Plain folders legitimately share the "folder" view key across physical
    // homes. Use an actually unclaimed view key for the ownership refusal.
    wrongOwner.projectKey = "unregistered-project-view";
    mkdirSync(join(otherRoot, ".genethub", "sessions", foreign), { recursive: true });
    writeFileSync(metaPath(otherRoot, foreign), JSON.stringify(wrongOwner));
    mkdirSync(join(otherRoot, ".genethub", "sessions", target), { recursive: true });
    writeFileSync(metaPath(otherRoot, target), JSON.stringify(copy));
    const newer = JSON.parse(readFileSync(metaPath(t.env.workspace, future), "utf8"));
    newer.format += 100; writeFileSync(metaPath(t.env.workspace, future), JSON.stringify(newer));
    mkdirSync(join(t.env.workspace, ".genethub", "sessions", deleted), { recursive: true });
    writeFileSync(metaPath(t.env.workspace, deleted), removed);
    o = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const selected = await o.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: target });
    t.assertions.assert(Boolean(selected?.summary?.id) && selected.summary.workspaceId === opened.id && selected.summary.title === copy.title, "cold lookup changed the newest copied conversation's project");
    const retained = await o.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: foreign });
    t.assertions.assert(Boolean(retained?.summary?.id) && retained.summary.workspaceId === o.workspaceId && retained.summary.title !== wrongOwner.title, `foreign project key moved the original conversation: ${JSON.stringify({sessionId:retained?.summary.id, source:o.workspaceId, destination:opened.id, actual:Boolean(retained?.summary?.id) ? retained.summary.workspaceId : null, foreignTitle:Boolean(retained?.summary?.id) && retained.summary.title === wrongOwner.title, distinctKeys:wrongOwner.projectKey !== destination.projectKey, sourceKeyPresent:typeof wrongOwner.projectKey === "string"})}`);
    const second = await o.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: other });
    t.assertions.assert(Boolean(second?.summary?.id) && second.summary.workspaceId === opened.id, "second project's own conversation was lost");
    for (const id of [future, deleted, "../outside", "..", "\\outside"]) {
      let refused = false;
      try { await o.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: id }); }
      catch (error) { refused = error instanceof ProtocolError_; }
      t.assertions.assert(refused, "invalid, deleted or unsupported conversation did not return a public protocol refusal");
    }
    for (const scope of ["session.drafts", "session.previewAnnotations.get"] as const) {
      for (const id of [future, deleted]) {
        let refused = false;
        try { await o.client.readScope(scope, { sessionId: id }); }
        catch (error) { refused = error instanceof ProtocolError_; }
        t.assertions.assert(refused, `${scope} exposed a deleted or unsupported conversation`);
      }
    }
    const catalog = await readAllSessions(o.client, null, true);
    t.assertions.assert(Array.isArray(catalog) && catalog.some(s => s.id === future && Boolean(s.unsupported)) && !catalog.some(s => s.id === deleted), "catalog lost future-format visibility or deletion fence");
    t.assertions.assert(Array.isArray(catalog) && catalog.find(row => row.id === target)?.workspaceId === opened.id && catalog.find(row => row.id === target)?.title === copy.title, "cold point lookup and catalog disagreed on copied conversation ownership");

    // All reads above left this idle session in memory. Removing its project
    // retires that binding for new reads even without stopping idle runners.
    const detached = await act(o.client, "workspace.lifecycle", { operation: "remove", workspaceId: opened.id });
    t.assertions.assert(detached.includes(opened.id), "the idle project's removal was not confirmed");
    for (const scope of ["session.summary", "session.history", "session.drafts"] as const) {
      let refused = false;
      try { await o.client.readScope(scope, { sessionId: other }); }
      catch (error) { refused = error instanceof ProtocolError_ && error.detail.code === "notFound"; }
      t.assertions.assert(refused, `${scope} served a warm session from a removed project`);
    }
    const stillRegistered = await o.client.readScope("session.summary", { sessionId: foreign });
    t.assertions.assert(stillRegistered?.workspaceId === o.workspaceId, "removal retired an unrelated session");
    const reopened = await act(o.client, "workspace.open", { root: otherRoot });
    const restored = await o.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: other });
    t.assertions.assert(reopened?.id === opened.id && restored?.summary?.workspaceId === opened.id,
      "reopening the project did not restore its original session");
  } finally { o.client.close(); o.daemon.stop(); await o.mock.stop(); }
});
