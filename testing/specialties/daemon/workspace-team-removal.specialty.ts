import { act } from "../../framework/drivers/client.ts";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { defineSpecialty, daemonEndpoint, openWorkbenchPage, createLease, releaseLease, startFaultLink } from "../../framework/public.ts";

for (const busy of [false, true]) defineSpecialty({
  id: `specialty.daemon.workspace-team-remove-${busy ? "busy-atomic" : "directory-readonly"}`,
  title: busy ? "A waiting descendant prevents all team deregistration" : "One team removal preserves disk and directory queries cannot resurrect it",
  oracle: busy ? "A production Agent asking a question causes root remove to fail with every original registration retained" : "One public RPC removes root and nested members, preserves history and files, and shipped directory commands leave removed registrations absent",
  catches: ["per-member partial removal", "waiting member omitted from protection", "read-only team query reopens a removed root", "removal deletes files"],
  tags: ["core", "daemon", "workspace-team-removal"], llm: { default: busy ? "mock" : "none" },
  expectedDurationMs: 15000, timeoutMs: 120000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0 },
  requirements: [{ kind: "python", env: "GENEHUB_PYTHON", minVersion: [3, 7], modules: [] }],
  surfaces: ["daemon", "team-template"], productInterfaces: ["workspace.remove", "workspace.open", "workspace.list", "agentSpace.configure", "session.create", "tools/run.py directory"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  try {
    const source = path.join(t.openRoot, "apps/daemon/builtin-skills/genehub/references/team-template");
    const make = async (name: string, parent?: string) => {
      const root = path.join(t.env.root, "spaces", name);
      mkdirSync(root, { recursive: true });
      writeFileSync(path.join(root, "agent-space.genet.json"), JSON.stringify({ schema: "agent-space.v1", name, tags: ["team"], skills: ["team-core"], team: {}, folders: [{path:"."}] }));
      cpSync(path.join(source, "tools"), path.join(root, "tools"), { recursive: true });
      const w = await act(opened.client, "workspace.open", {root});
      if (!w) throw new Error("open failed");
      const configured = await act(opened.client, "agentSpace.configure", {workspaceId:w.id,expectedRevision:w.agentSpace?.revision ?? 0,operation: parent ? {kind:"setParent",parentWorkspaceId:parent} : {kind:"setLifecycle",lifecycle:"persistent"}});
      if (!configured) throw new Error("configure failed");
      writeFileSync(path.join(root, "sentinel.txt"), name);
      return {id:w.id, root};
    };
    const root = await make("removed-team");
    const child = await make("child", root.id);
    const nested = await make("nested", child.id);
    const survivor = await make("survivor");
    const ids = [root.id, child.id, nested.id];
    await t.flows.main.configureMockProvider(opened.client, opened.mock);
    const sid = await t.flows.main.createBuiltinSession(opened.client, nested.id);
    if (busy) {
      opened.mock.script({tool:{name:"request_user_input",arguments:{questions:[{id:"decision",header:"检查",question:"是否继续？",options:[{label:"继续",description:"继续任务"},{label:"稍后",description:"等待确认"}]}]}}});
      await t.flows.main.sendPrompt(opened.client, sid, "请先确认再继续");
      await t.tools.waitUntil(async () => {
        const x = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId:sid });
        return Boolean(x?.summary?.id) && x.summary.status === "waiting";
      }, 30000);
      let refused = false;
      try { await act(opened.client, "workspace.lifecycle", { operation: "remove",workspaceId:root.id}); } catch { refused = true; }
      t.assertions.assert(refused, "busy subtree was removed");
      const listed = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      t.assertions.assert(Array.isArray(listed) && ids.every(id => listed.some(w=>w.id===id)), "busy rejection partially removed members");
      return;
    }
    const removed = await act(opened.client, "workspace.lifecycle", { operation: "remove",workspaceId:root.id});
    const removedRoster = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    t.assertions.assert(removed.length === ids.length && ids.every(id => removed.includes(id)) && ids.every(id => !removedRoster.some(w=>w.id===id)), "single RPC left descendants registered");
    const retry = await act(opened.client, "workspace.lifecycle", { operation: "remove",workspaceId:root.id});
    t.assertions.assert(retry.length === ids.length && ids.every(id => retry.includes(id)), "repeated removal lost committed identities");
    const env = {...opened.daemon.env, GENEHUB_CLI:opened.daemon.genet};
    for (const args of [["directory"],["directory","--team","removed-team"]]) {
      await promisify(execFile)(process.env.GENEHUB_PYTHON!,[path.join(root.root,"tools/run.py"),...args],{cwd:root.root,env,timeout:30000,maxBuffer:128*1024});
    }
    const listed = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    t.assertions.assert(Array.isArray(listed) && ids.every(id=>!listed.some(w=>w.id===id)) && listed.some(w=>w.id===survivor.id), "directory query resurrected registrations or removed unrelated project");
    for (const item of [root,child,nested,survivor]) t.assertions.assert(existsSync(path.join(item.root,"sentinel.txt")) && readFileSync(path.join(item.root,"sentinel.txt"),"utf8") !== "", "user files changed");
    const reopened = await act(opened.client, "workspace.open", {root:nested.root});
    t.assertions.assert(Boolean(reopened) && reopened.id===nested.id, "explicit reopen lost identity");
    const afterReopen = await act(opened.client, "workspace.lifecycle", { operation: "remove", workspaceId: root.id });
    const afterReopenRoster = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    t.assertions.assert(afterReopen.includes(root.id) && afterReopen.includes(child.id) && !afterReopen.includes(nested.id), "retry reported a reopened descendant as removed");
    t.assertions.assert(afterReopenRoster.some(w => w.id === nested.id), "retry removed a reopened descendant");
    const history = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId:sid });
    t.assertions.assert(Boolean(history?.summary?.id) && history.summary.id===sid, "historical session lost");
  } finally { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});


defineSpecialty({
  id: "specialty.page-experience.workspace-team-remove",
  title: "Project list confirms and completes a whole-team removal",
  oracle: "A real browser confirmation removes the team card and its descendant registration while user files remain",
  catches: ["project stays in removing state", "UI sends removal to the wrong workspace", "descendant remains registered"],
  tags: ["page-experience", "workspace-team-removal"], runner: "playwright", llm: { default: "mock" },
  expectedDurationMs: 15000, timeoutMs: 120000,
  resources: { environments: 2, cpu: 3, memoryMb: 3072, io: 1, browser: 1, pool: "browser" },
  surfaces: ["workbench-ui", "daemon"], productInterfaces: ["workspace.remove", "project-list confirmation"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const peerLease = createLease("remove-slow-peer-");
  let peer: typeof opened | undefined;
  let fault: Awaited<ReturnType<typeof startFaultLink>> | undefined;
  let browser: Awaited<ReturnType<typeof openWorkbenchPage>> | undefined;
  let peerAdvertised = false, rosterReads = 0;
  try {
    peer = await t.flows.main.openWorkspace({openRoot:t.openRoot,lease:peerLease});
    const peerEndpoint = daemonEndpoint(peer.daemon);
    fault = await startFaultLink(peerEndpoint.url); fault.blackhole("both");
    await t.flows.main.configureMockProvider(opened.client, opened.mock);
    await act(opened.client, "workspace.rename", {workspaceId:opened.workspaceId,name:"cleanup-target"});
    await act(opened.client, "agentSpace.configure", {workspaceId:opened.workspaceId,expectedRevision:0,operation:{kind:"setLifecycle",lifecycle:"persistent"}});
    const childRoot = path.join(opened.workspaceRoot,"child"); mkdirSync(childRoot);
    writeFileSync(path.join(childRoot,"keep.txt"),"preserved");
    const child = await act(opened.client, "workspace.open", {root:childRoot});
    if (!child) throw new Error("child open failed");
    await act(opened.client, "agentSpace.configure", {workspaceId:child.id,expectedRevision:0,operation:{kind:"setParent",parentWorkspaceId:opened.workspaceId}});
    const sid = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
    browser = await openWorkbenchPage(t.openRoot,()=>daemonEndpoint(opened.daemon),opened.workspaceId,sid,{viewport:{width:1280,height:900}},{trace:false},{
      targets:()=>{rosterReads++;return [
        {id:"remove-source",deviceHandle:opened.client.identity!.machineId,fingerprint:opened.client.identity!.fingerprint,label:"Removal source",kind:"local",online:true},
        {id:"slow-peer",deviceHandle:peer!.client.identity!.machineId,fingerprint:peer!.client.identity!.fingerprint,label:"Slow peer",kind:"remote",online:peerAdvertised},
      ];},
      endpoint:id=>id==="slow-peer"?{...peerEndpoint,url:fault!.url}:daemonEndpoint(opened.daemon),
    });
    const page = browser.page;
    await page.getByRole("button", {name:"当前项目", exact:true}).waitFor();
    await page.getByRole("navigation",{name:"工作台导航"}).getByRole("button",{name:"项目",exact:true}).click();
    const projects=page.getByRole("complementary",{name:"项目列表面板",exact:true});
    const project=projects.getByRole("region",{name:"项目 cleanup-target",exact:true});
    await project.waitFor();
    await projects.getByRole("button",{name:"批量",exact:true}).click();
    await project.getByRole("checkbox",{name:"选择项目 cleanup-target",exact:true}).check();
    await projects.getByRole("button",{name:"移除",exact:true}).click();
    peerAdvertised=true; const before=rosterReads, began=performance.now();
    await page.getByRole("dialog",{name:"移除所选项目",exact:true}).getByRole("button",{name:"确认移除 1 项",exact:true}).click();
    await project.waitFor({state:"detached",timeout:5000});
    await projects.getByText("1 项已移除",{exact:true}).waitFor({timeout:5000});
    t.assertions.assert(await projects.getByRole("button",{name:"完成",exact:true}).isEnabled(),"removed card disappeared while the entire list stayed busy");
    t.assertions.assert(rosterReads===before&&fault!.attempts()===0,"successful local removal re-read all machines or waited for the stalled peer");
    t.note(JSON.stringify({ackToUsableMs:Math.round(performance.now()-began),extraRosterReads:rosterReads-before,slowPeerAttempts:fault!.attempts()}));
    const listed = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    t.assertions.assert(Array.isArray(listed) && !listed.some(w=>[opened.workspaceId,child.id].includes(w.id)),"browser removal left part of the team registered");
    t.assertions.assert(readFileSync(path.join(childRoot,"keep.txt"),"utf8")==="preserved","browser removal changed user files");
  } finally { await browser?.close(); await fault?.stop(); if(peer){peer.client.close();peer.daemon.stop();await peer.mock.stop();}releaseLease(peerLease);opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
