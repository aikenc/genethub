import { fileTreeFromSync } from "@genehub/workbench/client";
import { mkdir, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";

import {
  connectProductClient, daemonEndpoint, defineSpecialty, startFaultLink,
} from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.filesystem.multipart-file-view-recovers",
  title: "An interrupted large file tree publishes only complete versions",
  oracle: "Two observers share one large file tree publication from a real daemon. A cut hides incomplete parts, recovery reflects an external rename, and removing one observer leaves the other receiving live updates.",
  catches: ["large views outside the directory require one frame", "a partial publication becomes visible", "a reconnect resurrects a renamed file", "a live update does not use the last confirmed base", "same-scope observers duplicate the stream or release it too soon"],
  tags: ["core", "filesystem", "sync-kernel-gate"],
  llm: { default: "none" },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 2, browser: 0 },
  surfaces: ["daemon", "workbench-client", "filesystem", "tcp"],
  productInterfaces: ["@genehub/workbench/client Client.watchScope", "sync"],
  expectedDurationMs: 12000,
  timeoutMs: 90000,
  retention: true,
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const fault = await startFaultLink(daemonEndpoint(opened.daemon).url);
  let peer: Awaited<ReturnType<typeof connectProductClient>> | undefined;
  let stop = () => {};
  let stopSecond = () => {};
  try {
    const directory = join(opened.workspaceRoot, "fixture");
    await mkdir(directory);
    const names = Array.from({ length: 1300 }, (_, i) => `file-${i}-${"名".repeat(60)}.txt`);
    for (const name of names) await writeFile(join(directory, name), "");
    const frames: Array<{ version: string; base: string | null; complete: boolean; bytes: number }> = [];
    const snapshots: Array<Set<string>> = [];
    const second: Array<Set<string>> = [];
    const dial = () => {
      const endpoint = daemonEndpoint(opened.daemon);
      return { ...endpoint, url: fault.urlFor(endpoint.url) };
    };
    peer = await connectProductClient({
      ...dial(),
      redial: async () => dial(),
      onDiagnostic({ detail }) {
        if (detail.operation !== "sync.receive" || detail.scope !== "file-tree") return;
        frames.push({
          version: String(detail.version), base: detail.baseVersion == null ? null : String(detail.baseVersion),
          complete: Boolean(detail.complete), bytes: Number(detail.responseBytes),
        });
      },
    });
    fault.blackholeAfterServerBytes(420000);
    const query = { workspaceId: opened.workspaceId, path: `${opened.rootHandle}/fixture`, depth: 1 };
    stop = peer.watchScope("file-tree", { query }).subscribe(objects => {
      snapshots.push(new Set(fileTreeFromSync(objects).children?.map(node => node.name)));
    });
    stopSecond = peer.watchScope("file-tree", { query }).subscribe(objects => {
      second.push(new Set(fileTreeFromSync(objects).children?.map(node => node.name)));
    });
    await t.tools.waitUntil(() => fault.heldBytes().server > 0 && frames.some(frame => !frame.complete), 15000);
    t.assertions.assert(snapshots.length === 0 && second.length === 0, "an incomplete file tree was visible");
    const interruptedVersion = frames[0]!.version;
    fault.block();
    await rename(join(directory, names[0]!), join(directory, "file-changed-while-cut.txt"));
    const recoveryStart = frames.length;
    fault.clearBlackhole();
    fault.unblock();
    await t.tools.waitUntil(() => [snapshots, second].every(rows =>
      rows.at(-1)?.has("file-changed-while-cut.txt") === true), 20000);
    const repaired = snapshots.at(-1)!;
    const recovery = frames.slice(recoveryStart);
    const recoveredVersion = recovery.at(-1)?.version;
    t.assertions.assert(repaired.size === names.length && !repaired.has(names[0]!)
      && names.slice(1).every(name => repaired.has(name)), "reconnect returned a stale or incomplete file tree");
    t.assertions.assert(recovery.length > 1 && recoveredVersion !== interruptedVersion
      && recovery.every(frame => frame.version === recoveredVersion && frame.base === null && frame.bytes <= 2900000)
      && recovery.slice(0, -1).every(frame => !frame.complete) && recovery.at(-1)?.complete,
    "repaired snapshot did not use one complete, bounded publication");

    stop();
    const liveStart = frames.length;
    await rename(join(directory, names[1]!), join(directory, "file-changed-live.txt"));
    await t.tools.waitUntil(() => second.at(-1)?.has("file-changed-live.txt") === true, 10000);
    t.assertions.assert(snapshots.at(-1) === repaired && !second.at(-1)?.has(names[1]!) && second.at(-1)?.size === names.length
      && frames.slice(liveStart).some(frame => frame.complete && frame.base === recoveredVersion),
    "live rename did not converge from the completed base");
    t.note(JSON.stringify({ files: names.length, recoveryParts: recovery.length,
      recoveredBytes: recovery.reduce((sum, frame) => sum + frame.bytes, 0),
      interruptedVersionReplaced: true, liveBaseConfirmed: true }));
  } finally {
    stop();
    stopSecond();
    peer?.close();
    await fault.stop();
    opened.client.close();
    opened.daemon.stop();
    await opened.mock.stop();
  }
});

