import { act } from "../../framework/drivers/client.ts";
import { readAllSessions } from "../../framework/public.ts";
import type { SessionPageResult } from "@genehub/proto";
import { createHash } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { WebSocket } from "ws";
import { MachineConnections, MachineSummaryDirectory, type WebSocketLike } from "@genehub/workbench/client";
import {
  createLease, daemonEndpoint, defineSpecialty, openWorkbenchPage,
  releaseLease, startSharedBottleneck, type CaseContext, type ClientDiagnosticEvent,
} from "../../framework/public.ts";

type Layout = {
  workspaces: Array<[parent: number | null, size: number, git: boolean]>;
  history: Array<[workspace: number, size: number, active: boolean]>;
  active_outside_history: Array<[workspace: number, size: number]>;
};

function padding(key: string, length: number): string {
  let value = "";
  for (let block = 0; value.length < length; block++) {
    value += createHash("sha256").update(key).update(String(block)).digest("base64url");
  }
  return value.slice(0, length);
}

type FleetFixtures = {
  daemons: Array<Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>>;
  links: Array<Awaited<ReturnType<typeof startSharedBottleneck>>>;
  epoch: number;
};

function newFleetFixtures(): FleetFixtures {
  return { daemons: [], links: [], epoch: Date.now() };
}

async function closeFleetFixtures({ daemons, links }: FleetFixtures) {
  try {
    await Promise.all(links.map(link => link.stop()));
  } finally {
    await Promise.all(daemons.map(async ({ client, daemon, mock }) => {
      client.close();
      daemon.stop();
      await mock.stop();
    }));
  }
}

async function seed<Label extends string>(t: CaseContext, fixtures: FleetFixtures, layout: Layout, label: Label,
  lease: ReturnType<typeof createLease>, sessionKey: string = label) {
  const { daemons, links, epoch } = fixtures;
  const daemon = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease });
  daemons.push(daemon);
  const foreground = await t.flows.main.createBuiltinSession(daemon.client, daemon.workspaceId);
  const title = `Beta ${label} foreground`;
  await daemon.client.call({ type: "session.updateMeta", payload: { sessionId: foreground, title } });
  const example = JSON.parse(await readFile(join(lease.workspace, ".genethub/sessions", foreground, "meta.json"), "utf8"));
  const nameOf = (index: number) => `Beta-${label}-${String(index).padStart(3, "0")}`;
  const roots = new Map<number, string>();
  function directory(index: number): string {
    const root = roots.get(index);
    if (root) return root;
    const parent = layout.workspaces[index]![0];
    const path = join(parent === null ? lease.workspace : directory(parent), "spaces", nameOf(index));
    roots.set(index, path);
    return path;
  }
  for (const [index, [parent, size, git]] of layout.workspaces.entries()) {
    if (parent === index) throw Error("fixture contains a self-parent");
    const root = directory(index);
    await mkdir(root, { recursive: true });
    await writeFile(join(root, "agent-space.genet.json"), JSON.stringify({
      schema: "agent-space.v1", name: nameOf(index), folders: [{ path: "." }],
      description: padding(nameOf(index), Math.max(60, size - 690)),
      agents: [], skills: [], skillProviders: [],
    }));
    // The real worktree reader only needs Git metadata for the workspace
    // indicator. These data-only fixtures never run a Git command.
    if (git) {
      await mkdir(join(root, ".git"), { recursive: true });
      await writeFile(join(root, ".git/HEAD"), "ref: refs/heads/main\n");
    }
  }

  const history = [...layout.history, ...layout.active_outside_history.map(([workspace, size]) => [workspace, size, true] as const)];
  const activity = new Map<number, Record<string, unknown>>();
  const seeded = history.map(([workspace, size, active], index) => {
    const updated = epoch - (index + 1) * 2000;
    const id = `s_${sessionKey.toLowerCase()}eta${String(index).padStart(8, "0")}`;
    const heading = `Beta ${label} history ${String(index).padStart(4, "0")}`;
    return { workspace, size, active, updated, id, heading };
  });
  for (const row of seeded) {
    const root = directory(row.workspace);
    const sessionDir = join(root, ".genethub/sessions", row.id);
    await mkdir(sessionDir, { recursive: true });
    const length = Math.max(40, row.size - 600 - (row.active ? 140 : 0));
    await writeFile(join(sessionDir, "meta.json"), JSON.stringify({
      ...example, id: row.id, cwd: root, projectKey: "folder",
      title: row.heading, titleLocked: true, createdAtMs: row.updated, updatedAtMs: row.updated,
      description: padding(row.id, Math.min(300, Math.max(0, length - 160))),
      messagePreview: { itemId: "seed-message", atMs: row.updated, text: padding(row.heading, Math.min(length, 160)) },
    }));
    if (row.active) {
      let sessions = activity.get(row.workspace);
      if (!sessions) activity.set(row.workspace, sessions = {});
      sessions[row.id] = { source: "beta-layout", active: true, pending: 1, ready: 0, unknown: 0, updatedAtMs: epoch };
    }
  }
  const renewActivity = () => Promise.all([...activity].map(([index, sessions]) => writeFile(
    join(directory(index), ".genethub/session-coordination.json"),
    JSON.stringify({ version: 1, updatedAtMs: Date.now(), sessions }),
  )));
  await renewActivity();
  for (const [index, [parent]] of layout.workspaces.entries()) {
    if (parent !== null) continue;
    const opened = await act(daemon.client, "workspace.open", { root: directory(index) });
    t.assertions.assert(Boolean(opened), `opening sampled project ${label}/${index} failed`);
  }
  await renewActivity();
  const projects = await daemon.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
  if (!Array.isArray(projects)) throw Error("missing workspace catalog");
  const byName = new Map(projects.map(project => [project.name, project]));
  for (const [index, [parent]] of layout.workspaces.entries()) {
    const item = byName.get(nameOf(index));
    t.assertions.assert(Boolean(item) && (item?.agentSpace?.parentWorkspaceId ?? null) === (parent === null ? null : byName.get(nameOf(parent))?.id),
      `source ${label} changed the recorded workspace hierarchy at ${index}`);
  }
  const listed = await readAllSessions(daemon.client, null, true);
  t.assertions.assert(Array.isArray(listed) && listed.length === seeded.length + 1,
    `source ${label} did not expose its exact seeded history plus one foreground conversation`);
  const active = await daemon.client.readObject<SessionPageResult[]>("session.page", {
    requests: [{ workspaceId: null, limit: 100, cursor: null, activeOnly: true }], includeArchived: false,
  });
  if (!Array.isArray(active) || active[0]?.error || active[0]?.nextCursor) {
    throw Error(`source ${label} did not expose its sampled active page`);
  }
  const activeIds = new Set(active[0]?.sessions.map(row => row.id));
  t.assertions.assert(seeded.every(row => activeIds.has(row.id) === row.active), `source ${label} changed the active cohort`);
  const proof = daemonEndpoint(daemon.daemon);
  const link = await startSharedBottleneck(proof.url, { bandwidthMbps: 5, rttMs: 200 });
  links.push(link);
  const endpoint = () => {
    const current = daemonEndpoint(daemon.daemon);
    return { ...current, url: link.urlFor(current.url) };
  };
  const id = daemon.client.identity!.machineId;
  return { label, id, title, foreground, daemon, link, endpoint, seeded,
    target: { id, deviceHandle: id, fingerprint: proof.localServerProof.fingerprint, label: `Beta ${label}`, kind: "remote" as const, online: true } };
}


defineSpecialty({
  id: "specialty.page-experience.beta-shaped-sync",
  title: "Two real Workbenches recover independent sources with the Beta B and D directory layouts",
  oracle: "Two browser profiles see both authoritative sources with their sampled workspace membership and active obligations. Unchanged warm recovery confirms known content, offline edits repair by key, and one unreachable source does not block use of the other.",
  catches: ["the Beta hierarchy collapses to one workspace", "active obligations outside history disappear", "cold and warm recovery send the same directory", "a slow source blocks the current conversation", "an offline edit requires a retained browser sequence"],
  tags: ["sync-kernel-gate", "page-experience", "beta-shape", "catalog-sync"], runner: "playwright", llm: { default: "none" },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  surfaces: ["workbench-ui", "daemon", "filesystem", "tcp", "browser-storage"],
  productInterfaces: ["workspace.open", "workspace.list", "session.page", "session.updateMeta", "session.delete", "sync", "session-coordination.json"],
  resources: { environments: 2, cpu: 4, memoryMb: 4096, io: 2, browser: 2, pool: "browser" },
  expectedDurationMs: 150000, timeoutMs: 480000, retention: true,
}, async t => {
  const layouts = JSON.parse(await readFile(join(t.openRoot, "docs/proposals/sync-kernel-prototypes/beta-layouts.json"), "utf8")) as Record<"B" | "D", Layout>;
  const second = createLease("beta-shaped-d-");
  const fixtures = newFleetFixtures();
  const browsers: Array<Awaited<ReturnType<typeof openWorkbenchPage>>> = [];

  try {
    const sources = await Promise.all([seed(t, fixtures, layouts.B, "B", t.env), seed(t, fixtures, layouts.D, "D", second)]);
    const [b, d] = sources;
    t.note(JSON.stringify({ seeded: sources.map(source => ({ label: source.label, sessions: source.seeded.length })) }));
    let dUnavailable = false;
    const metrics: Array<{ phase: string; browser: string; event: ClientDiagnosticEvent }> = [];
    let phase = "cold";
    const endpoint = (id: string) => {
      const source = sources.find(source => source.id === id);
      if (!source || source === d && dUnavailable) throw Error("source unavailable");
      return source.endpoint();
    };
    const sizes = () => Object.fromEntries(sources.map(source => [source.label, source.link.stats().forwardedBytes]));
    const totals = (current: string) => metrics.filter(row => row.phase === current && row.event.kind === "operation").reduce((sum, row) => {
      const event = row.event.detail;
      if (event.operation === "catalog.receive") {
        sum.directoryBytes += Number(event.responseBytes ?? 0);
        sum.changed += Number(event.summaryRows ?? 0);
        sum.removed += Number(event.removedRows ?? 0);
      }
      if (event.operation === "catalog.sync" && event.phase === "start") sum.requests++;
      return sum;
    }, { directoryBytes: 0, changed: 0, removed: 0, requests: 0 });
    const pages: Array<{
      browser: Awaited<ReturnType<typeof openWorkbenchPage>>;
      source: (typeof sources)[number];
      ready(): Promise<void>;
      initialForegroundMs: number;
    }> = [];
    for (const [index, source] of sources.entries()) {
      const started = performance.now();
      const browser = await openWorkbenchPage(t.openRoot, source.endpoint, source.daemon.workspaceId, source.foreground,
        { viewport: { width: index === 0 ? 390 : 1280, height: 900 }, hasTouch: index === 0 },
        { trace: false, clientDiagnostics: true, profileDir: join(t.env.root, `beta-profile-${source.label}`),
          beforeNavigate: async page => {
            await page.exposeFunction("betaDiagnostic", (event: ClientDiagnosticEvent) => { metrics.push({ phase, browser: source.label, event }); });
            await page.addInitScript(() => window.addEventListener("genehub-test-client-diagnostic", event => {
              void (window as unknown as { betaDiagnostic(event: unknown): Promise<void> }).betaDiagnostic((event as CustomEvent).detail);
            }));
          },
        }, { targets: () => sources.map(machine => machine.target), endpoint, cacheScope: () => `beta-shape-${source.label}` });
      browsers.push(browser);
      const ready = () => browser.page.getByRole("heading", { name: source.title, exact: true }).waitFor({ timeout: 60000 });
      await ready();
      const initialForegroundMs = Math.round(performance.now() - started);
      pages.push({ browser, source, ready, initialForegroundMs });
      t.note(JSON.stringify({ foregroundReady: source.label, ms: initialForegroundMs }));
    }
    const member = (page: typeof pages[number], title: string) => page.browser.page.getByRole("button", { name: new RegExp(title), includeHidden: true });
    const outside = d.seeded.at(-1)!;
    const changedRow = d.seeded[0]!;
    await Promise.all(pages.map(page => member(page, "Beta D history 0000").waitFor({ state: "attached", timeout: 60000 })));
    await t.tools.waitUntil(() => Promise.all(pages.map(page => page.browser.page.evaluate(async ({ activeId, historyIds }) => {
      const db = await new Promise<IDBDatabase>((resolve, reject) => {
        const request = indexedDB.open("genehub-directory-v1");
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
      });
      try {
        const rows = await new Promise<Array<{ row: { activeSessions?: Array<{ id: string }>; sessions: Array<{ id: string }> } }>>((resolve, reject) => {
          const request = db.transaction("sources").objectStore("sources").getAll();
          request.onsuccess = () => resolve(request.result);
          request.onerror = () => reject(request.error);
        });
        return rows.some(entry => entry.row.activeSessions?.some(row => row.id === activeId)) &&
          historyIds.every(id => rows.some(entry => entry.row.sessions.some(row => row.id === id)));
      } finally { db.close(); }
    }, { activeId: outside.id, historyIds: sources.map(source => source.seeded[0]!.id) }))).then(results => results.every(Boolean)).catch(() => false), 20000);
    const cold = { wire: sizes(), totals: totals("cold"), firstUsableMs: pages.map(({ initialForegroundMs }) => initialForegroundMs) };
    t.note(JSON.stringify({ cold }));
    for (const source of sources) source.link.resetTrafficStats();

    phase = "quiet";
    const quietAt = performance.now();
    for (const page of pages) await page.browser.restart();
    await Promise.all(pages.map(page => page.ready()));
    await Promise.all(pages.map(page => member(page, "Beta D history 0000").waitFor({ state: "attached", timeout: 60000 })));
    await t.tools.waitUntil(() => pages.every(page => {
      const confirmations = metrics.filter(row => row.phase === "quiet" && row.browser === page.source.label &&
        row.event.detail.operation === "catalog.receive" && row.event.detail.snapshot === true && row.event.detail.complete === true);
      return new Set(confirmations.map(row => row.event.detail.requestId)).size >= sources.length;
    }), 20000);
    const quiet = { wire: sizes(), totals: totals(phase), twoFrontendsMs: Math.round(performance.now() - quietAt) };
    t.note(JSON.stringify({ quiet }));
    t.assertions.assert(quiet.totals.changed === 0 && quiet.totals.directoryBytes < cold.totals.directoryBytes / 4,
      "unchanged warm recovery retransmitted directory objects");

    phase = "sparse";
    for (const source of sources) source.link.resetTrafficStats();
    const sparseAt = performance.now();
    const key = "Beta D history updated while closed";
    const first = pages[0]!;
    await first.browser.restart(async () => {
      const changed = await d.daemon.client.call({ type: "session.updateMeta", payload: { sessionId: changedRow.id, title: key } });
      t.assertions.assert(changed?.type === "session", "editing Beta D did not update the source");
      await d.daemon.client.call({ type: "session.delete", payload: { sessionId: d.seeded[1]!.id } });
    });
    await Promise.all(pages.map(page => member(page, key).waitFor({ state: "attached", timeout: 60000 })));
    await Promise.all(pages.map(page => member(page, d.seeded[1]!.heading).waitFor({ state: "detached", timeout: 60000 })));
    const sparse = { wire: sizes(), totals: totals(phase), repairMs: Math.round(performance.now() - sparseAt) };
    t.note(JSON.stringify({ sparse }));
    t.assertions.assert(sparse.totals.removed >= 1, "offline delete did not remove its old cached object");

    phase = "source-offline";
    dUnavailable = true;
    for (const flow of d.link.connections()) if (!flow.closed) d.link.cutConnection(flow.id);
    await first.browser.restart();
    await first.ready();
    const freshTitle = "Beta B still writable during D outage";
    const result = await b.daemon.client.call({ type: "session.updateMeta", payload: { sessionId: b.foreground, title: freshTitle } });
    t.assertions.assert(result?.type === "session", "healthy source could not commit");
    await first.browser.page.getByRole("heading", { name: freshTitle, exact: true }).waitFor({ timeout: 30000 });
    t.note(JSON.stringify({ layouts: sources.map(({label, seeded}) => ({ label, workspaces: layouts[label].workspaces.length, history: seeded.length, active: seeded.filter(row => row.active).length })),
      rttMs: 200, bandwidthMbps: 5, cold, quiet, sparse, healthySourceDuringOutage: true }));
  } finally {
    for (const browser of browsers.reverse()) await browser.close();
    try { await closeFleetFixtures(fixtures); } finally { releaseLease(second); }
  }
});

defineSpecialty({
  id: "specialty.page-experience.beta-shaped-directory-fleet",
  title: "The Workbench directory gives priority to a foreground session across 15 Beta-shaped sources",
  oracle: "Fifteen authenticated Wasm guests expose more than 20,000 histories. A foreground body is usable while the directory fills progressively with four connections. Retired sources display cached state, and focusing a retired source sends less downstream traffic than its cold read and repairs the change without crossing sources with equal keys.",
  catches: ["all histories are fetched to build the directory", "foreground waits for an entire fleet", "retired data is marked current", "sparse wake downloads the cold directory again", "local session keys leak between sources"],
  tags: ["sync-kernel-gate", "beta-shape", "catalog-sync", "team-scale"], llm: { default: "none" },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  surfaces: ["workbench-client", "daemon", "filesystem", "tcp"],
  productInterfaces: ["@genehub/workbench/client MachineConnections", "@genehub/workbench/client MachineSummaryDirectory", "session.get", "session.updateMeta", "sync"],
  resources: { environments: 1, cpu: 12, memoryMb: 18432, io: 2, browser: 0, pool: "exclusive" },
  expectedDurationMs: 300000, timeoutMs: 720000, retention: true,
}, async t => {
  const layouts = JSON.parse(await readFile(join(t.openRoot, "docs/proposals/sync-kernel-prototypes/beta-layouts.json"), "utf8")) as Record<"B" | "D", Layout>;
  const profiles = ["B", "D", ...Array<"D">(11).fill("D"), "B", "B"] as const;
  const extra = profiles.slice(1).map(() => createLease("beta-directory-fleet-"));
  const leases = [t.env, ...extra];
  const fixtures = newFleetFixtures();
  const sources: Array<Awaited<ReturnType<typeof seed>>> = [];
  const sockets = new Set<WebSocket>();
  let peak = 0, received = 0, objects = 0;
  let pool: MachineConnections | undefined;
  let directory: MachineSummaryDirectory | undefined;
  try {
    // Keep provisioning bounded independently of the Workbench's admission.
    for (let offset = 0; offset < profiles.length; offset += 3) {
      const batch = await Promise.allSettled(profiles.slice(offset, offset + 3).map((key, index) =>
        seed(t, fixtures, layouts[key], `${key}${offset + index}`, leases[offset + index]!, key)));
      for (const result of batch) {
        if (result.status === "rejected") throw result.reason;
        sources.push(result.value);
      }
      t.note(JSON.stringify({ provisioned: sources.length, histories: sources.reduce((count, source) => count + source.seeded.length, 0) }));
    }
    const targets = sources.map(source => source.target);
    const histories = sources.reduce((count, source) => count + source.seeded.length, 0);
    t.assertions.assert(targets.length === 15 && new Set(targets.map(target => target.id)).size === 15 && histories >= 20_000,
      "the dataset must have 15 distinct, authenticated identities and more than 20,000 histories");
    pool = new MachineConnections({
      targets: async () => targets,
      openTarget: async id => {
        const source = sources.find(item => item.id === id);
        if (!source) throw Error("unknown fixture source");
        return { ...source.endpoint(), via: "loopback", label: source.target.label };
      },
    }, {
      rtcEnabled: false,
      socketFactory: url => {
        const socket = new WebSocket(url);
        sockets.add(socket);
        socket.on("open", () => { peak = Math.max(peak, [...sockets].filter(peer => peer.readyState === WebSocket.OPEN).length); });
        socket.on("close", () => sockets.delete(socket));
        return socket as unknown as WebSocketLike;
      },
      onDiagnostic: ({ detail }) => {
        if (detail.operation !== "catalog.receive") return;
        received += Number(detail.responseBytes ?? 0);
        objects += Number(detail.summaryRows ?? 0);
      },
    });
    directory = new MachineSummaryDirectory(pool);
    const wire = () => sources.reduce(([up, down], source) => {
      const [outbound, inbound] = source.link.stats().forwardedBytes;
      return [up! + outbound!, down! + inbound!];
    }, [0, 0]);
    const focus = sources[0]!;
    directory.prefer([focus.id]);
    const started = performance.now();
    const foreground = await pool.acquire(focus.target, { foreground: true });
    try {
      const refresh = directory.refresh();
      const body = await foreground.client.readObject<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: focus.foreground, recentRounds: 1 });
      const foregroundMs = Math.round(performance.now() - started);
      const checkedAtForeground = directory.value.checked;
      t.assertions.assert(Boolean(body?.summary?.id) && body.summary?.id === focus.foreground
        && foregroundMs < 4000 && checkedAtForeground < sources.length,
        `focus did not produce the authoritative body within 4 seconds (${foregroundMs} ms)`);
      const cold = await refresh;
      const coldMs = Math.round(performance.now() - started);
      t.assertions.assert(cold.sources.length === sources.length && !cold.complete && coldMs < 45_000 && cold.sources.every(row =>
        row.state === "partial" && row.updatedAt && row.sessions.length >= 100 && row.sessions.length < 400),
      "the 15 directory heads were not served with bounded history and partial coverage");
      const initial = { ms: coldMs, foregroundMs, checkedAtForeground, objects, directoryBytes: received, wireBytes: wire(), peakSockets: peak,
        cachedSources: cold.sources.filter(row => row.cached).length };
      const focusedRow = cold.sources.find(row => row.target.id === focus.id);
      const retired = cold.sources.find(row => row.cached && row.target.label.startsWith("Beta D"));
      t.assertions.assert(initial.cachedSources >= 11 && peak <= 4 && !focusedRow?.cached && focusedRow?.activityComplete
        && retired && !retired.refreshing && !retired.activityComplete, "connection retirement lost focus or presented unchecked data as live");
      if (!retired) throw Error("missing retired D source");
      const source = sources.find(item => item.id === retired.target.id)!;
      const coldSourceWire = source.link.stats().forwardedBytes;
      const duplicate = source.seeded[0]!;
      const changedTitle = "Focused source history repaired after eviction";
      const changed = await source.daemon.client.call({ type: "session.updateMeta", payload: { sessionId: duplicate.id, title: changedTitle } });
      t.assertions.assert(changed?.type === "session", "failed to edit retired source");
      for (const item of sources) item.link.resetTrafficStats();
      received = 0;
      objects = 0;
      const wakeStarted = performance.now();
      directory.prefer([focus.id, source.id]);
      const repaired = await directory.refresh(undefined, undefined, new Set([source.id]), true);
      const row = repaired.sources.find(item => item.target.id === source.id);
      const wake = { ms: Math.round(performance.now() - wakeStarted), objects, directoryBytes: received, wireBytes: wire() };
      t.assertions.assert(row && !row.cached && row.activityComplete && row.sessions.some(session => session.id === duplicate.id && session.title === changedTitle),
        "a newly selected source did not confirm and repair its retained history");
      t.assertions.assert(repaired.sources.some(item => item.target.id !== source.id && item.sessions.some(s => s.id === duplicate.id))
        && repaired.sources.every(item => item.target.id === source.id || item.sessions.every(s => s.title !== changedTitle)),
      "a local key from one source modified another source's history");
      t.assertions.assert(wake.ms < 4000 && wake.objects === 1 && peak <= 4,
        "wake exceeded its latency or changed-object budget");
      const wakeSourceWire = source.link.stats().forwardedBytes;
      t.assertions.assert(wakeSourceWire[1]! > 0 && wakeSourceWire[1]! < coldSourceWire[1]!,
        `sparse wake downstream ${wakeSourceWire[1]} B did not beat the same source's cold ${coldSourceWire[1]} B`);
      t.note(JSON.stringify({ sources: sources.length, histories, rttMs: 200, bandwidthMbpsPerLink: 5, cold: initial, wake,
        selectedSourceWireBytes: { cold: coldSourceWire, wake: wakeSourceWire },
        peakSockets: peak, sameLocalKeyIsolated: true }));
    } finally {
      foreground.release();
    }
  } finally {
    directory?.close();
    pool?.close();
    try { await closeFleetFixtures(fixtures); } finally { extra.forEach(releaseLease); }
  }
});
