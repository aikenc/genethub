import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { randomBytes } from "node:crypto";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { act, allocatePort, createLease, releaseLease, defineSpecialty, openBrowser, startHub, startRelay } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.page-experience.hosted-machine-connections",
  title: "The actual signed-in Console keeps the shared machine pool across navigation",
  oracle: "Two native daemons enroll through real Hub pairing; the built Console opens both sources without additional connect requests on a conversation jump, then reloads the selected remote conversation correctly",
  catches: ["Console reconstructs Host on every address change", "a remote jump remints connection tickets", "reload returns to the initial machine"],
  tags: ["machine-connections", "page-experience", "cloud-console"], runner: "playwright", requiredRepos: ["cloud"], llm: { default: "none" },
  expectedDurationMs: 75_000, timeoutMs: 180_000,
  resources: { environments: 1, cpu: 3, memoryMb: 3072, browser: 1, io: 1, pool: "browser" },
  surfaces: ["cloud-console", "cloud-server", "relay", "daemon", "workbench-ui"],
  productInterfaces: ["@genehub/workbench", "hub.pair", "hub-http", "session.page"],
}, async t => {
  const other = createLease("hosted-machine-");
  const cloud = process.env.TESTCTL_CLOUD_ROOT!;
  const consoleDir = join(t.env.root, "console"), consoleRoot = join(cloud, "console");
  await promisify(execFile)(process.execPath, [join(consoleRoot, "node_modules/vite/bin/vite.js"), "build", "--base", "/", "--outDir", consoleDir],
    { cwd: consoleRoot, env: { ...process.env, VITE_GENEHUB_SUBPATH: "" }, timeout: 60_000, maxBuffer: 4 * 1024 * 1024 });
  const port = await allocatePort(), token = randomBytes(24).toString("hex");
  const hub = await startHub({ databasePath: join(t.env.root, "hosted.sqlite"), relayOrigin: `http://127.0.0.1:${port}`, relayToken: token, consoleDir });
  let relay: Awaited<ReturnType<typeof startRelay>> | undefined;
  let a: Awaited<ReturnType<typeof t.flows.main.openWorkspace>> | undefined, b: typeof a;
  let browser: Awaited<ReturnType<typeof openBrowser>> | undefined;
  let phase="bootstrap";
  try {
    relay = await startRelay({ openRoot: t.openRoot, port, control: { origin: hub.origin, token } });
    t.env.env.GENEHUB_LOCAL_HUB_URL = hub.origin; other.env.GENEHUB_LOCAL_HUB_URL = hub.origin;
    a = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    b = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: other });
    const account = hub.browser(); await hub.signInOwner(account);
    for (const [opened, title] of [[a,"Hosted A"],[b,"Hosted B"]] as const) {
      const pairing = await act(opened.client, "hub.pair", { hubUrl: hub.origin, displayName: title });
      if (pairing.state !== "pairing") throw new Error("pairing did not start");
      await hub.approvePairing(account, pairing.userCode);
    }
    await t.tools.waitUntil(async () => {
      const me = await account.json<{ machines: { online: boolean }[] }>("/app/me");
      return me.machines.filter(machine => machine.online).length === 2;
    }, 45_000);
    const first = await t.flows.main.createBuiltinSession(a.client, a.workspaceId), second = await t.flows.main.createBuiltinSession(b.client, b.workspaceId);
    for (const [opened, id, title] of [[a, first, "Hosted A"], [b, second, "Hosted B"]] as const) {
      await act(opened.client, "session.updateMeta", { sessionId: id, title: `${title} session` });
      await act(opened.client, "workspace.rename", { workspaceId: opened.workspaceId, name: `${title} project` });
    }
    // A project explicitly composes an identically named local/remote Space.
    // The actual owning daemon remains the independent oracle for navigation.
    const childRoot=join(a.workspaceRoot,"spaces","shared"); mkdirSync(childRoot,{recursive:true});
    writeFileSync(join(childRoot,"agent-space.genet.json"),JSON.stringify({name:"共享验证",folders:[{path:"."}]}));
    const child=await act(a.client, "workspace.open", {root:childRoot});
    if(!child)throw new Error("local Space missing");
    await act(a.client, "agentSpace.configure", {workspaceId:a.workspaceId,expectedRevision:0,operation:{kind:"setLifecycle",lifecycle:"persistent"}});
    await act(a.client, "agentSpace.configure", {workspaceId:child.id,expectedRevision:0,operation:{kind:"setParent",parentWorkspaceId:a.workspaceId}});
    const local=await t.flows.main.createBuiltinSession(a.client,child.id);
    await act(a.client, "session.updateMeta", {sessionId:local,title:"Local same-name Space"});
    await act(b.client, "workspace.rename", {workspaceId:b.workspaceId,name:"共享验证"});
    writeFileSync(join(a.workspaceRoot,"agent-space.genet.json"),JSON.stringify({name:"Hosted A project",folders:[{path:"."}],members:[
      {machineId:b.client.identity!.machineId,workspaceId:b.workspaceId,name:"共享验证"},
      {machineId:"m_unavailable",workspaceId:"w_unknown",name:"离线岗位"},
    ]}));
    await t.tools.waitUntil(async () => {
      const directory = await account.json<{ workspaces: Array<{ name: string }> }>("/app/workspaces");
      return directory.workspaces.some(workspace => workspace.name === "共享验证");
    }, 15_000);
    // An in-place edit from outside the daemon reaches the unscoped catalog
    // within its 30s cold look, not on the next call.
    await t.tools.waitUntil(async()=>{
      const catalog=await a!.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      return Array.isArray(catalog)&&catalog.find(w=>w.id===a!.workspaceId)?.agentSpace?.members?.[0]?.workspaceId===b!.workspaceId;
    },35_000).catch(()=>{throw new Error("descriptor references were not projected through workspace.list within 35s");});
    browser = await openBrowser({ viewport: { width: 1280, height: 900 } }, { trace: false });
    const cookies = (account.cookie() ?? "").split(";").map(part => {
      const at = part.indexOf("="); return { name: part.slice(0,at).trim(), value: part.slice(at+1), url: hub.origin, httpOnly: true, sameSite: "Lax" as const };
    }).filter(cookie => cookie.name);
    await browser.context.addCookies(cookies);
    const page = browser.page; let connects = 0;
    await page.addInitScript(() => {
      const roster = new Set<EventSource>();
      const native = window.EventSource;
      window.EventSource = class extends native {
        constructor(url: string | URL, options?: EventSourceInit) {
          super(url, options);
          if (new URL(url, location.href).pathname === "/app/machines") roster.add(this);
        }
        override close() { roster.delete(this); super.close(); }
      };
      document.addEventListener("test-close-machine-roster", () => {
        for (const source of roster) {
          source.close();
          source.dispatchEvent(new Event("error"));
        }
      });
    });
    page.on("pageerror", error => t.note(`Browser error: ${error.message}`));
    page.on("request", request => { if (request.method() === "POST" && /\/app\/machines\/[^/]+\/connect$/.test(new URL(request.url()).pathname)) connects++; });
    await page.goto(`${hub.origin}/d/${a.client.identity!.machineId}/w/${a.workspaceId}/s/${first}`);
    await page.getByRole("heading", { name: "Hosted A session", exact: true }).waitFor();
    const list = page.getByRole("complementary", { name: "会话列表", exact: true });
    await list.getByRole("button",{name:/Hosted A session/}).waitFor();
    await list.getByRole("button",{name:/Hosted B session/}).waitFor();
    t.assertions.assert(await list.getByRole("button",{name:/Local same-name Space/}).count()===0,
      "internal child history leaked into the flat root list");
    const navigation=page.getByRole("navigation",{name:"工作台导航",exact:true});
    await navigation.getByRole("button",{name:"项目",exact:true}).click();
    const projects=page.getByRole("complementary",{name:"项目列表面板",exact:true});
    const group=projects.getByRole("region",{name:"项目 Hosted A project",exact:true});
    await group.getByRole("button",{name:"展开成员 Hosted A project",exact:true}).click();
    const members=group.getByRole("list",{name:"Hosted A project 成员",exact:true});
    const localMember=members.getByRole("button",{name:"打开成员 共享验证",exact:true}).filter({hasText:"Hosted A"});
    const remoteMember=members.getByRole("button",{name:"打开成员 共享验证",exact:true}).filter({hasText:"Hosted B"});
    await localMember.waitFor(); await remoteMember.waitFor();
    t.assertions.assert(await members.getByRole("button").count()===3 &&
      await members.getByRole("button",{name:"打开成员 离线岗位",exact:true}).isDisabled(),
      "machine-qualified members or the unavailable member state disappeared");
    const beforeMember=connects;
    await remoteMember.click();
    const project=page.getByRole("region",{name:"项目页面",exact:true});
    await project.getByRole("heading",{name:"共享验证",exact:true}).waitFor();
    await project.getByRole("button",{name:/Hosted B session/}).waitFor();
    t.assertions.assert(await project.getByRole("button",{name:/Local same-name Space/}).count()===0,
      "remote member opened its same-name local sibling");
    t.assertions.assert(connects===beforeMember,"opening the member rebuilt an already pooled source");
    await navigation.getByRole("button",{name:"会话",exact:true}).click();
    await list.getByRole("button",{name:/Hosted A session/}).click();
    await page.getByRole("heading",{name:"Hosted A session",exact:true}).waitFor();
    await list.getByRole("button",{name:"机器筛选",exact:true}).click();
    await list.getByRole("menuitemradio",{name:/全部机器.*2\/2 在线/}).waitFor();
    await page.keyboard.press("Escape");
    await list.getByRole("button",{name:"机器筛选",exact:true}).click();
    await list.getByRole("menuitemradio",{name:/Hosted B.*在线/}).click();
    await list.getByRole("button",{name:/Hosted B session/}).waitFor();
    t.assertions.assert(await list.getByRole("button",{name:/Hosted A session/}).count()===0,
      "machine filter retained a front on the other machine");
    t.assertions.assert(await page.getByRole("heading",{name:"Hosted A session",exact:true}).isVisible(),
      "filter changed the active source conversation");
    await list.getByRole("button",{name:"机器筛选",exact:true}).click();
    await list.getByRole("menuitemradio",{name:/全部机器/}).click();
    const beforeJump = connects;
    phase="jump";
    await list.getByRole("button", { name: /Hosted B session/ }).click();
    await page.getByRole("heading", { name: "Hosted B session", exact: true }).waitFor();
    t.assertions.assert(connects === beforeJump, `Console rebuilt or reminted on a pooled jump: ${beforeJump} -> ${connects}`);
    await page.waitForURL(url=>url.pathname.includes(b!.client.identity!.machineId.slice(2,10)) && url.pathname.includes(second.slice(2,10)));
    phase="reload";
    await page.reload();
    await page.getByRole("heading", { name: "Hosted B session", exact: true }).waitFor();
    t.assertions.assert(page.url().includes(b.client.identity!.machineId.slice(2,10)), "reload did not preserve the selected source URL");
    phase = "confirmed roster delta";
    const rosterRead = (request: import("playwright").Request) =>
      new URL(request.url()).pathname === "/app/machines" && !request.headers().accept?.includes("text/event-stream");
    const named = await account.json<{ machines: Array<{ id: string; name: string }> }>("/app/me");
    const hostedB = named.machines.find(machine => machine.name === "Hosted B");
    if (!hostedB) throw new Error("Hosted B is missing from the account");
    const restReads: string[] = [];
    const recordRosterRead = (request: import("playwright").Request) => {
      if (rosterRead(request)) restReads.push(request.url());
    };
    page.on("request", recordRosterRead);
    try {
      const rename = await account.fetch(`/app/machines/${hostedB.id}/rename`, {
        method: "POST", body: JSON.stringify({ name: "Renamed Hosted B" }),
      });
      t.assertions.assert(rename.ok, "account machine rename failed");
      await list.getByRole("button", { name: "机器筛选", exact: true }).click();
      await list.getByRole("menuitemradio", { name: /Renamed Hosted B.*在线/ }).waitFor();
      await page.keyboard.press("Escape");
      t.assertions.assert(restReads.length === 0, "confirmed roster delta triggered a full REST read");
    } finally {
      page.off("request", recordRosterRead);
    }
    phase="superseded history lookup";
    const latest = await t.flows.main.createBuiltinSession(b.client, b.workspaceId);
    await act(b.client, "session.updateMeta", { sessionId: latest, title: "Latest Hosted B session" });
    const latestRow = list.getByRole("button", { name: /Latest Hosted B session/ });
    await latestRow.waitFor();
    let releaseLookup!: () => void;
    let acknowledgeLookup!: () => void;
    const held = new Promise<void>(resolve => { releaseLookup = resolve; });
    const arrived = new Promise<void>(resolve => { acknowledgeLookup = resolve; });
    const holdFirst = async (route: import("playwright").Route) => {
      if (!rosterRead(route.request())) return route.fallback();
      acknowledgeLookup();
      await held;
      await route.continue();
    };
    await page.route("**/app/machines", holdFirst);
    try {
      const lookup = page.waitForRequest(rosterRead);
      await page.evaluate(() => document.dispatchEvent(new Event("test-close-machine-roster")));
      await page.evaluate(path => {
        history.pushState({}, "", path);
        dispatchEvent(new PopStateEvent("popstate"));
      }, `/d/${a.client.identity!.machineId}/w/${a.workspaceId}/s/${first}`);
      const request = await lookup;
      await arrived;
      await latestRow.click();
      await page.getByRole("heading", { name: "Latest Hosted B session", exact: true }).waitFor();
      releaseLookup();
      const response = await request.response();
      t.assertions.assert(Boolean(response?.ok()), "the delayed directory lookup did not complete");
      await response?.finished();
      // Let the browser paint the result of the released lookup before reading the current selection.
      await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
      t.assertions.assert(await page.getByRole("heading", { name: "Latest Hosted B session", exact: true }).isVisible(),
        "the late browser history lookup replaced the user's newer selection");
    } finally {
      releaseLookup();
      await page.unroute("**/app/machines", holdFirst);
    }
    t.note(JSON.stringify({ signedInSources: 2, connectRequestsBeforeJump: beforeJump, connectRequestsAfterJump: beforeJump, remoteReload: true }));
  } catch (error) {
    if (browser) t.note(`Hosted ${phase} failure: ${await browser.page.locator("body").innerText().then(text=>text.slice(-5000)).catch(()=>"unavailable")}`);
    throw error;
  } finally {
    await browser?.close();
    for (const opened of [a,b]) if (opened) { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
    relay?.stop(); await hub.stop(); releaseLease(other);
  }
});
