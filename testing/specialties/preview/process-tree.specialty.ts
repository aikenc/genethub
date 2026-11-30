import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { act, defineSpecialty, parseJson, runGenetAsync } from "../../framework/public.ts";

defineSpecialty({
  id:"specialty.processes.stop-subtree-keeps-agent",
  title:"Ending one agent-owned subtree preserves its sibling and the agent itself",
  oracle:"A script Agent's session CLI spawns child/grandchild/sibling; concurrent global and two workspace-scoped inventories stay isolated; genet process kill without a session id removes only child/grandchild, then the same agent answers another prompt",
  catches:["WASM process census always empty","killing whole agent group","orphan grandchild","process snapshot loses workspace","concurrent workspace queries share the wrong process snapshot"],
  tags: ["network-risk-v2", "core","processes"],llm:{default:"none"},expectedDurationMs:15000,timeoutMs:90000,
  resources:{environments:1,cpu:2,memoryMb:768,io:1,browser:0,pool:"standard"},
  surfaces:["daemon","agent","workbench"],productInterfaces:["@genehub/workbench/client","agent-serve-protocol-1"],requiredArtifacts:["genet","genehub-host-local","genehub_guest.wasm"],
},async t=>{
  const opened=await t.flows.branches.openControlledAgentSession({openRoot:t.openRoot,lease:t.env,agent:{profile:"normal",processTree:true}});
  try{
    await t.flows.main.sendPrompt(opened.client,opened.sessionId,'Start a background tree.');
    await opened.waitForTerminal();
    const created=opened.journal().find(e=>e.event==='tree-created');
    t.assertions.assert(created!==undefined,'external agent did not create tree');
    if(!created)throw new Error('no tree');
    const root=Number(created.rootPid),leaf=Number(created.leafPid),sibling=Number(created.siblingPid);
    const otherRoot=join(t.env.root,"empty-process-workspace");mkdirSync(otherRoot);
    const other=await act(opened.client,"workspace.open",{root:otherRoot});
    if(!other)throw new Error("second process-query workspace did not open");
    const [snapshot,otherSnapshot,globalSnapshot]=await Promise.all([
      opened.client.readScope<import("@genehub/proto").BackgroundProcess[]>("processes", {workspaceId:opened.workspaceId}),
      opened.client.readScope<import("@genehub/proto").BackgroundProcess[]>("processes", {workspaceId:other.id}),
      opened.client.readScope<import("@genehub/proto").BackgroundProcess[]>("processes"),
    ]);
    t.assertions.assert(Array.isArray(snapshot)&&Array.isArray(otherSnapshot)&&Array.isArray(globalSnapshot),'no process inventory');
    if(!Array.isArray(snapshot)||!Array.isArray(otherSnapshot)||!Array.isArray(globalSnapshot))throw new Error('wrong snapshot');
    t.assertions.assert(snapshot.some(p=>p.pid===leaf&&p.parentPid===root&&p.workspaceId===opened.workspaceId),'missing child ancestry');
    t.assertions.assert(otherSnapshot.every(p=>p.workspaceId===other.id),'process query reused another workspace snapshot');
    t.assertions.assert(globalSnapshot.some(p=>p.pid===leaf&&p.workspaceId===opened.workspaceId),'global process snapshot lost workspace ownership');
    const stopped = await runGenetAsync(opened.daemon.genet, ["process", "kill", String(root)], opened.daemon.env);
    t.assertions.assert(stopped.code === 0 && parseJson(stopped.stdout).type === "process.kill",
      `CLI failed to resolve and stop the process tree: ${stopped.stderr}`);
    await t.tools.waitUntil(()=>!t.flows.branches.processAlive(root)&&!t.flows.branches.processAlive(leaf),10000);
    t.assertions.assert(t.flows.branches.processAlive(sibling),'sibling was killed');
    const before=opened.events.filter(e=>e.type==='turnCompleted').length;
    await t.flows.main.sendPrompt(opened.client,opened.sessionId,'Continue after ending the child.');
    await t.tools.waitUntil(()=>opened.events.filter(e=>e.type==='turnCompleted').length>before,15000);
    await act(opened.client, "process.stop", {sessionId:opened.sessionId});
    await t.tools.waitUntil(()=>!t.flows.branches.processAlive(sibling),10000);
  }finally{await opened.dispose()}
});
