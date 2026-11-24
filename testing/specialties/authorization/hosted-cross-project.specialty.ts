import { fetchPreview } from "../../framework/public.ts";
import { act, exportFork, forkSession } from "../../framework/drivers/client.ts";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { defineSpecialty, openWorkspacePeer } from "../../framework/public.ts";

defineSpecialty({
  id:"specialty.authorization.hosted-cross-project",
  title:"A workspace-routed complete connection keeps its locator and can work in another project",
  oracle:"real Cloud workspace admission previews its selected project by opaque handle, then creates/configures another Space and completes a file-writing Agent task there; a paired device also configures that Space without project ACLs",
  catches:["workspace locator is still an authorization scope","full Channel or Device cannot configure Space","resource route loses its selected workspace mapping"],
  tags:["core","authorization-depth","cloud-server"],llm:{default:"mock"},requiredRepos:["cloud"],
  expectedDurationMs:30000,timeoutMs:150000,resources:{environments:1,cpu:2,memoryMb:1536,io:1,browser:0},
  surfaces:["cloud-server","daemon","relay","workbench-client"],productInterfaces:["hub-http","@genehub/workbench/client"],
},async t=>{
  const opened=await t.flows.main.openWorkspace({openRoot:t.openRoot,lease:t.env});
  let routed:Awaited<ReturnType<typeof openWorkspacePeer>>|undefined;
  try{
    await t.flows.main.configureMockProvider(opened.client,opened.mock);
    writeFileSync(path.join(opened.workspaceRoot,"selected.txt"),"selected workspace");
    routed=await openWorkspacePeer({openRoot:t.openRoot,lease:t.env,client:opened.client,workspaceId:opened.workspaceId});
    const selected=await fetchPreview(routed.client, routed.workspaceId,`${opened.rootHandle}/selected.txt`);
    t.assertions.assert(Buffer.from(selected.bytes).toString()==="selected workspace","opaque placement lost its local workspace");
    const root=path.join(t.env.workspace,"another-project");mkdirSync(root,{recursive:true});
    const other=await act(routed.client, "workspace.open", {root});if(!other)throw new Error("full channel could not open another project");
    const configured=await act(routed.client, "agentSpace.configure", {workspaceId:other.id,expectedRevision:0,operation:{kind:"setComponent",componentId:"worker",enabled:true,role:"coder"}});
    t.assertions.assert(Boolean(configured),"full Channel could not configure another Space");
    const paired=await t.flows.main.pairDevice(opened.client,opened.daemon,"cross-project-device");
    try{
      const next=await act(paired.client, "agentSpace.configure", {workspaceId:other.id,expectedRevision:1,operation:{kind:"setLifecycle",lifecycle:"pooled"}});
      t.assertions.assert(Boolean(next),"full Device could not configure another Space");
    }finally{paired.client.close();}
    opened.mock.script({tool:{name:"write",arguments:{path:"channel-result.txt",content:"written in second project"}}},{text:"Done"});
    const session=await t.flows.main.createBuiltinSession(routed.client,other.id);
    const events=await t.flows.main.attachEventLog(routed.client,session);
    await t.flows.main.sendPrompt(routed.client,session,"Write the file in this project");
    await t.tools.waitUntil(()=>events.some(event=>event.type==="turnCompleted"),30000);
    t.assertions.assert(readFileSync(path.join(root,"channel-result.txt"),"utf8")==="written in second project","Channel Agent did not act in target project");
    const handle=other.folders[0]!.rootHandle;
    const result=await fetchPreview(routed.client, other.id,`${handle}/channel-result.txt`);
    t.assertions.assert(Buffer.from(result.bytes).toString()==="written in second project","workspace locator still confines full file reads");
    const completed = (events.find(event => event.type === "turnCompleted")?.raw as {event?:{turnId?:string}})?.event;
    if (!completed?.turnId) throw new Error("source turn identity absent");
    const caller = routed.client;
    const turnId = completed.turnId;
    const transfer = await exportFork(caller, { sessionId: session, turnId });
    // The connection arrived through the first workspace. Each explicit
    // destination still belongs to the second workspace.
    const target = {agentId:"genet",workspaceId:other.id,runtimeValues:{}};
    const tags = {workspaceId:other.id,tags:["Flash"]};
    const resource = {kind:"transfer" as const,data:transfer};
    const results = [
      await act(caller, "session.create", {workspaceId:other.id,tags:["Flash"],mediaTags:[],title:null,cwd:null})
        .then(reply => reply?.type === "session" ? reply.data : undefined),
      await forkSession(caller, session, turnId, { target }),
      await act(caller, "session.fork", { source: resource, destination: { target } }),
      await forkSession(caller, session, turnId, tags),
      await act(caller, "session.fork", { source: resource, destination: tags }),
    ];
    const ids = new Set<string>();
    for (const summary of results) {
      t.assertions.assert(summary?.id && summary.workspaceId === other.id, "create or fork lost its explicit destination to the connection locator");
      if (!summary?.id) throw new Error("create or fork returned no session");
      ids.add(summary.id);
      const snapshot = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId:summary.id });
      t.assertions.assert(Boolean(snapshot?.summary?.id) && snapshot.summary.workspaceId === other.id && snapshot.summary.cwd === root, "create or fork persisted in the wrong workspace");
    }
    t.assertions.assert(ids.size === results.length, "independent create and fork operations reused a Session identity");
    t.note("Full Cloud connection: cross-project Space, actual Agent file effect, preview and all five routed/concrete create/fork/import destination paths. Share identity restrictions are covered separately.");
  }finally{await routed?.close();opened.client.close();opened.daemon.stop();await opened.mock.stop();}
});
