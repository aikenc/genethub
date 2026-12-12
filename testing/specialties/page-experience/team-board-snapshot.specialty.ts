import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync, unlinkSync } from "node:fs";
import { createServer, type ServerResponse } from "node:http";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { daemonEndpoint, defineSpecialty, openBrowser, openPreviewBrowser } from "../../framework/public.ts";

function generateBoard(root: string, openRoot: string, env: NodeJS.ProcessEnv, mode = "--once") {
  mkdirSync(join(root, "datas/releases/review"), { recursive: true });
  writeFileSync(join(root, "agent-space.genet.json"), JSON.stringify({ schema: "agent-space.v1", name: "board-snapshot-fixture", folders: [{ path: "." }] }));
  writeFileSync(join(root, "datas/releases/review/index.html"), "<!doctype html><title>Review candidate</title><h1>Review candidate</h1>");
  const result = spawnSync(process.env.GENEHUB_PYTHON!, [join(openRoot, "apps/daemon/builtin-skills/genehub/references/team-template/tools/pm_board_server.py"), mode, "--team-root", root], { env, encoding: "utf8", timeout: 60_000 });
  if (result.status !== 0) throw new Error(`Board CLI failed: ${result.stderr}`);
  const file = join(root, "datas/board/live.json");
  return { file, snapshot: JSON.parse(readFileSync(file, "utf8")) };
}

const metadata = {
  tags: ["page-experience", "team-board"], runner: "playwright" as const, llm: { default: "none" as const },
  resources: { environments: 1, cpu: 2, memoryMb: 1536, io: 1, browser: 1, pool: "browser" as const },
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
  requirements: [{ kind: "python" as const, env: "GENEHUB_PYTHON", minVersion: [3, 7] as [number, number], modules: [] }],
  surfaces: ["team-template", "workbench-ui", "asset-preview", "daemon"],
  productInterfaces: ["pm_board_server.py --once", "@genehub/workbench", "asset.preview"],
  expectedDurationMs: 30_000, timeoutMs: 180_000,
};

defineSpecialty({
  ...metadata,
  id: "specialty.page-experience.team-board-on-demand",
  title: "The Team board serve command produces a standalone snapshot and exits",
  oracle: "The CLI produces matching entry and JSON files, can refresh the latter, and a closed browser can open the entry directly from disk",
  catches: ["serve depends on a resident process", "entry needs a local HTTP server", "HTML injection through collected display values"],
  productInterfaces: ["pm_board_server.py --serve", "datas/board/index.html", "datas/board/live.json"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let browser: Awaited<ReturnType<typeof openBrowser>> | undefined;
  try {
    const root = t.env.workspace, env = { ...opened.daemon.env, GENEHUB_CLI: opened.daemon.genet };
    const tool = join(t.openRoot, "apps/daemon/builtin-skills/genehub/references/team-template/tools/pm_board_server.py");
    const entry = join(root, "datas/board/index.html");
    const snapshot = join(root, "datas/board/live.json");
    const serviceState = join(root, ".genethub/team/board-service.json");
    const offline = { ...env, GENEHUB_CLI: "" };
    const ensure = spawnSync(process.env.GENEHUB_PYTHON!, [tool, "--team-root", root, "ensure"], {
      env: offline, encoding: "utf8", timeout: 10_000,
    });
    t.assertions.assert(ensure.status === 0 && existsSync(entry), `Board preparation required the daemon: ${ensure.stderr}`);
    t.assertions.assert(!existsSync(snapshot) && !existsSync(serviceState), "Board preparation collected data or started a service");
    const board = generateBoard(root, t.openRoot, env, "--serve");
    t.assertions.assert(board.snapshot.teamName === "board-snapshot-fixture", "CLI did not collect the real team");
    t.assertions.assert(!existsSync(serviceState), "Snapshot left a service registration");
    const original = readFileSync(snapshot, "utf8");
    const failed = spawnSync(process.env.GENEHUB_PYTHON!, [tool, "--team-root", root, "sync"], {
      env: offline, encoding: "utf8", timeout: 10_000,
    });
    t.assertions.assert(failed.status !== 0 && readFileSync(snapshot, "utf8") === original, "Failed collection replaced the last snapshot");
    const description = '</script><script>document.body.dataset.injected = "yes"</script>';
    writeFileSync(join(root, "agent-space.genet.json"), JSON.stringify({
      schema: "agent-space.v1", name: "board-refresh-fixture", description, folders: [{ path: "." }],
    }));
    const result = spawnSync(process.env.GENEHUB_PYTHON!, [
      join(t.openRoot, "apps/daemon/builtin-skills/genehub/references/team-template/tools/pm_board_server.py"),
      "--team-root", root, "sync",
    ], { env, encoding: "utf8", timeout: 60_000 });
    t.assertions.assert(result.status === 0, `Board sync failed: ${result.stderr}`);
    browser = await openBrowser({}, { trace: false });
    await browser.page.goto(pathToFileURL(entry).href);
    await browser.page.locator("#team-title").getByText(/board-refresh-fixture/).waitFor();
    t.assertions.assert(await browser.page.locator("#team-desc").innerText() === description, "Local entry lost snapshot data");
    t.assertions.assert(await browser.page.locator("body").getAttribute("data-injected") === null, "Snapshot executed embedded markup");
    const previousEntry = readFileSync(entry, "utf8").replace("<time id=", '<button id="refresh">立即刷新</button><time id=');
    writeFileSync(entry, previousEntry);
    const migrate = spawnSync(process.env.GENEHUB_PYTHON!, [tool, "--team-root", root, "ensure"], {
      env: offline, encoding: "utf8", timeout: 10_000,
    });
    t.assertions.assert(migrate.status === 0 && !readFileSync(entry, "utf8").includes('id="refresh"'), "Prepared entry retained the previous refresh button");
    const custom = "<!doctype html><title>Custom Team board</title>";
    writeFileSync(entry, custom);
    const customRefresh = spawnSync(process.env.GENEHUB_PYTHON!, [tool, "--team-root", root, "sync"], {
      env, encoding: "utf8", timeout: 60_000,
    });
    t.assertions.assert(customRefresh.status === 0 && readFileSync(entry, "utf8") === custom, "Refreshing replaced a custom board entry");
  } finally { await browser?.close(); opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});

defineSpecialty({
  ...metadata,
  id: "specialty.page-experience.team-board-snapshot",
  title: "Team board reads the latest saved snapshot when reopened in Preview",
  oracle: "The native Preview displays the latest saved snapshot on open. Switching visibility leaves the open page unchanged, and reopening with a missing file displays the embedded snapshot and a read error",
  catches: ["old disk data presented as live", "an open board reads on visibility change", "missing file discards the embedded snapshot", "a reopen misses the updated snapshot"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let browser: Awaited<ReturnType<typeof openBrowser>> | undefined;
  let consumer: Awaited<ReturnType<typeof openPreviewBrowser>> | undefined;
  try {
    const board = generateBoard(t.env.workspace, t.openRoot, { ...opened.daemon.env, GENEHUB_CLI: opened.daemon.genet });
    board.snapshot.updatedAtMs = Date.now() - 3 * 60 * 60_000;
    board.snapshot.updatedAt = "three hours ago";
    board.snapshot.service = { running: false };
    writeFileSync(board.file, JSON.stringify(board.snapshot));
    browser = await openBrowser({}, { trace: false });
    consumer = await openPreviewBrowser({
      openRoot: t.openRoot, lease: t.env, page: browser.page,
      endpoint: daemonEndpoint(opened.daemon), refreshEndpoint: () => daemonEndpoint(opened.daemon),
      workspaceId: "", entryPath: join(t.env.workspace, "datas/board/index.html"),
    });
    const frame = browser.page.frameLocator('iframe[title="HTML 文件预览"]');
    await t.tools.waitUntil(async () => /过期/.test(await frame.locator("#service-text").innerText()), 15_000);
    const old = await frame.locator("#service-text").innerText();
    t.assertions.assert(/快照/.test(old) && /过期/.test(old) && !/自动同步|在线/.test(old), `Stopped stale snapshot claimed live freshness: ${old}`);
    t.assertions.assert(await frame.getByRole("button", { name: /刷新/ }).count() === 0, "Board still exposes a refresh button");
    board.snapshot.updatedAtMs = Date.now();
    board.snapshot.updatedAt = "fresh file update";
    const initialDescription = await frame.locator("#team-desc").innerText();
    board.snapshot.description = "Fresh artifact from the same Team";
    writeFileSync(board.file, JSON.stringify(board.snapshot));
    await frame.locator("body").evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    t.assertions.assert(await frame.locator("#team-desc").innerText() === initialDescription, "Visibility change refreshed the open board");
    await browser.page.reload({ waitUntil: "domcontentloaded" });
    await t.tools.waitUntil(async () => await frame.locator("#team-desc").innerText() === board.snapshot.description, 15_000);
    const fresh = await frame.locator("#service-text").innerText();
    t.assertions.assert(/快照/.test(fresh) && !/过期|在线/.test(fresh), `Fresh static file misrepresented: ${fresh}`);
    unlinkSync(board.file);
    await browser.page.reload({ waitUntil: "domcontentloaded" });
    await t.tools.waitUntil(async () => /读取失败/.test(await frame.locator("#service-text").innerText()), 30_000);
    t.assertions.assert(await frame.locator("#team-desc").innerText() === initialDescription, "Failed read discarded the embedded data");
    board.snapshot.updatedAtMs = Date.now();
    board.snapshot.description = "Recovered artifact after reopening";
    writeFileSync(board.file, JSON.stringify(board.snapshot));
    await browser.page.reload({ waitUntil: "domcontentloaded" });
    await t.tools.waitUntil(async () => await frame.locator("#team-desc").innerText() === board.snapshot.description, 15_000);
    t.assertions.assert(!/读取失败/.test(await frame.locator("#service-text").innerText()), "Recovered file retained failure status");
    t.note("Native Preview displayed stale and fresh files, retained embedded data on a missing read, and recovered on the next open.");
  } finally { await consumer?.close(); await browser?.close(); opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});

defineSpecialty({
  ...metadata,
  id: "specialty.page-experience.team-board-refresh-pressure",
  title: "Board page sends one request per open and aborts a stalled read",
  oracle: "An ordinary browser reads once through an owned file server. The stalled request closes on timeout, visibility changes and an idle page do not create requests, and reopening reads the next saved snapshot",
  catches: ["an open board polls for data", "visibility change repeats the read", "timeout leaves transport open", "a new open cannot recover"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let browser: Awaited<ReturnType<typeof openBrowser>> | undefined;
  let hold = true, active = 0, maximum = 0, requests = 0, cancelled = 0;
  const pending: ServerResponse[] = [];
  const board = generateBoard(t.env.workspace, t.openRoot, { ...opened.daemon.env, GENEHUB_CLI: opened.daemon.genet });
  const sendFile = (response: ServerResponse) => {
    if (response.destroyed) return;
    response.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" });
    response.end(readFileSync(board.file));
  };
  // A real ordinary file transport, not a replacement GeneHub API. Holding its
  // socket is the network fault; all successful bytes come from the CLI artifact.
  const server = createServer((request, response) => {
    const path = new URL(request.url!, "http://localhost").pathname;
    if (path === "/board/index.html") { response.writeHead(200, { "content-type": "text/html" }); response.end(readFileSync(join(t.env.workspace, "datas/board/index.html"))); return; }
    if (path !== "/board/live.json") { response.writeHead(404); response.end(); return; }
    requests++; active++; maximum = Math.max(maximum, active);
    response.once("close", () => { active--; if (!response.writableFinished) cancelled++; });
    if (hold) pending.push(response); else sendFile(response);
  });
  try {
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    const address = server.address(); if (!address || typeof address === "string") throw new Error("No owned HTTP endpoint");
    browser = await openBrowser({}, { trace: false });
    await browser.page.goto(`http://127.0.0.1:${address.port}/board/index.html`);
    await t.tools.waitUntil(() => active > 0, 5_000);
    await browser.page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    await t.tools.waitUntil(() => cancelled > 0, 15_000);
    await browser.page.getByText(/读取失败 · 显示上次快照/).waitFor({ timeout: 5_000 });
    t.assertions.assert(requests === 1, `The first open sent ${requests} requests`);
    hold = false; for (const response of pending.splice(0)) sendFile(response);
    board.snapshot.description = "Recovered after real transport timeout";
    board.snapshot.updatedAtMs = Date.now(); writeFileSync(board.file, JSON.stringify(board.snapshot));
    await browser.page.reload();
    await t.tools.waitUntil(async () => await browser!.page.locator("#team-desc").innerText() === board.snapshot.description, 15_000);
    await browser.page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    // Cross the interval used by the previously released board.
    await new Promise(resolve => setTimeout(resolve, 10_500));
    t.assertions.assert(maximum === 1 && requests === 2 && cancelled === 1, `Unexpected board transport counts: ${JSON.stringify({ maximum, requests, cancelled })}`);
    t.note(JSON.stringify({ maximumInFlight: maximum, requests, cancelled, reopenedSuccessfully: true }));
  } finally { await browser?.close(); for (const response of pending) response.destroy(); server.closeAllConnections(); await new Promise<void>(resolve => server.close(() => resolve())); opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
