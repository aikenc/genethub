import { act } from "../../framework/drivers/client.ts";
import { MachineSummaryDirectory, type SummaryDirectory, type WebSocketLike } from "@genehub/workbench/client";
import { WebSocket } from "ws";
import { randomBytes } from "node:crypto";
import { join } from "node:path";
import { allocatePort, startHub, startRelay, defineSpecialty } from "../../framework/public.ts";
import { openFabricPool } from "../../framework/flows/branches/fabric-pool.ts";

defineSpecialty({
  id:"specialty.team-summary.public-consumer",title:"The real workbench summary consumer reuses a control-only owner and distinguishes uncertain paired-link failure",
  oracle:"One directory subscription carries bounded history through two refreshes with zero separate workspace or first-page reads, keep one browser socket, subscribe to no bodies, and revoked paired access cannot refresh cached data or be presented as a successful read",
  catches:["one connection or query per member", "summary view subscribes to all bodies", "uncertain disconnect is presented as fresh authorized data", "public interface is only a type projection"],
  tags:["team-summary","contract"],llm:{default:"none"},resources:{environments:1,cpu:2,memoryMb:2048,io:1,browser:0},expectedDurationMs:20000,timeoutMs:60000,
  surfaces:["daemon","relay","workbench-client","tcp"],productInterfaces:["@genehub/workbench/client MachineSummaryDirectory"],requiredArtifacts:["genet","genehub-host-local","genehub_guest.wasm"],
},async t=>{
  const pool=await openFabricPool(t,2,1);const o=pool.opened;
  let sockets=0,closed=0,body=0,initialPublications=0;const operations:string[]=[];
  const directory=new MachineSummaryDirectory({
    targets:async()=>[{id:"source",deviceHandle:o.client.identity!.machineId,label:"Summary source",kind:"remote" as const,online:true}],
    openTarget:async()=>({url:pool.browserFaults[0]!.url,credential:pool.credential,via:"relay",label:"Summary source"}),
  },{socketFactory:u=>{sockets++;const ws=new WebSocket(u);ws.on("close",()=>closed++);return ws as unknown as WebSocketLike;},onDiagnostic(e){if(e.detail.lane==="body")body++;if(e.kind==="operation"&&e.detail.phase==="finish"){operations.push(String(e.detail.operation));if(e.detail.operation==="catalog.receive"&&e.detail.snapshot===true&&e.detail.complete===true)initialPublications++;}}});
  try{
    const id=await t.flows.main.createBuiltinSession(o.client,o.workspaceId);
    let latest:SummaryDirectory|undefined;
    for(let i=0;i<2;i++){
      const transitions: SummaryDirectory[]=[];
      const stop = directory.subscribe(value=>transitions.push(value));
      latest=await directory.refresh().finally(stop);
      t.assertions.assert(latest.complete&&latest.sources[0]?.sessions.some(s=>s.id===id)&&latest.sources[0].workspaces.some(w=>w.id===o.workspaceId),"summary did not read exact source sessions/projects");
      if(i===1){
        t.assertions.assert(transitions.some(v=>v.sources[0]?.refreshing&&!v.complete),"refresh progress was not observable separately from confirmed source state");
        t.assertions.assert(transitions.every(v=>v.sources[0]?.state==="ready"&&v.sources[0].sessions.some(s=>s.id===id)),"normal refresh temporarily replaced confirmed online data with an uncertain state");
      }
    }
    const sessionPages = operations.filter(op => op === "session.page").length;
    const workspaceReads = operations.filter(op => op === "workspace.list" || op === "workspace-list").length;
    t.note(JSON.stringify({ sockets, body, initialPublications, sessionPages, workspaceReads }));
    t.assertions.assert(sockets === 1 && body === 0 && initialPublications === 1 && sessionPages === 0 && workspaceReads === 0 &&
      !operations.some(op => op === "session.list" || op === "subscribe" || op === "session.history"),
      "summary refresh repeated the complete publication or opened a separate workspace, history or body stream");
    await act(o.client, "device.revoke", {deviceId:pool.credential.deviceId});
    await t.tools.waitUntil(()=>closed===1,5000);
    latest=await directory.refresh();
    const state=latest.sources[0]?.state;
    t.note(JSON.stringify({refreshes:2,sessionPages:operations.filter(x=>x==="session.page").length,workspaceLists:operations.filter(x=>x==="workspace.list").length,initialSockets:1,bodySubscriptions:0,afterRevocation:state,complete:latest.complete}));
    t.assertions.assert(!latest.complete&&["timeout","unavailable","denied"].includes(state??""),"unconfirmed paired failure was treated as fresh successful data or confirmed offline");
    if(state==="denied")t.assertions.assert(latest.sources[0]!.sessions.length===0&&latest.sources[0]!.updatedAt===null,"confirmed denial retained cached content");
    const retryStates:string[]=[];
    const stop = directory.subscribe(value=>{if(value.sources[0])retryStates.push(value.sources[0].state);});
    const retried=await directory.refresh().finally(stop);
    t.assertions.assert(!retried.complete&&retryStates.every(value=>!["ready","partial"].includes(value)),"starting a failed-source retry resurrected an old healthy state");
  }finally{directory.close();await pool.dispose();}
});


defineSpecialty({
  id:"specialty.team-summary.confirmed-denial",title:"Confirmed Hub session denial clears every cached source summary",
  oracle:"Actual Hosted owner session revocation returns HTTP401; summary refresh must erase source content, preserve explicit denied state and never leave a previous complete snapshot visible",
  catches:["directory lookup denial leaves authorized-looking cached rows", "transport failure and authentication rejection are conflated"],
  tags:["team-summary","authorization"],llm:{default:"none"},requiredRepos:["cloud"],resources:{environments:1,cpu:2,memoryMb:2048,io:1,browser:0},
  surfaces:["cloud-server","daemon","relay","workbench-client"],productInterfaces:["hub-http","@genehub/workbench/client MachineSummaryDirectory"],requiredArtifacts:["genet","genehub-host-local","genehub_guest.wasm"],expectedDurationMs:20000,timeoutMs:90000,
},async t=>{
  const port=await allocatePort(),token=randomBytes(32).toString("hex");
  const hub=await startHub({databasePath:join(t.env.root,"summary-auth.sqlite"),relayOrigin:`http://127.0.0.1:${port}`,relayToken:token});
  const relay=await startRelay({openRoot:t.openRoot,port,control:{origin:hub.origin,token}});
  t.env.env.GENEHUB_LOCAL_HUB_URL=hub.origin;const o=await t.flows.main.openWorkspace({openRoot:t.openRoot,lease:t.env});
  let directory:MachineSummaryDirectory|undefined;
  try{
    const owner=hub.browser();await hub.signInOwner(owner);
    const pair = await act(o.client, "hub.pair", {hubUrl:hub.origin,displayName:"Summary authority"});
    if(pair.state!=="pairing")throw new Error("pairing failed");await hub.approvePairing(owner,pair.userCode);
    const json=async<T,>(path:string,method="GET"):Promise<T>=>{const r=await owner.fetch(path,{method});if(!r.ok){await r.body?.cancel();throw Object.assign(new Error("Hub request refused"),{status:r.status});}return await r.json() as T;};
    type Me={session:{id:string};machines:Array<{id:string;name:string;online:boolean}>};let machineId="";
    await t.tools.waitUntil(async()=>{const me=await json<Me>("/app/me");machineId=me.machines.find(m=>m.online)?.id??"";return !!machineId;},30000);
    const session=(await json<Me>("/app/me")).session.id;
    await t.flows.main.createBuiltinSession(o.client,o.workspaceId);
    directory=new MachineSummaryDirectory({targets:async()=>(await json<Me>("/app/me")).machines.filter(m=>m.id===machineId).map(m=>({id:m.id,label:m.name,kind:"remote" as const,online:m.online})),openTarget:async id=>{
      const ticket=await json<{url:string;fingerprint:string;channelCapability:string;channelSecret:string;fabricRouteTicket:string;fabricAuthorizationExpiresAt?:string}>(`/app/machines/${id}/connect`,"POST");
      return {url:ticket.url,label:"Summary authority",via:"relay",fingerprint:ticket.fingerprint,channelCredential:{capabilityId:ticket.channelCapability,secret:ticket.channelSecret},fabricRouteTicket:ticket.fabricRouteTicket,fabricAuthorizationExpiresAt:ticket.fabricAuthorizationExpiresAt};
    }},{socketFactory:u=>new WebSocket(u) as unknown as WebSocketLike});
    let latest:SummaryDirectory=await directory.refresh();t.note(JSON.stringify({phase:"initial",complete:latest.complete,sources:latest.sources.map(s=>({state:s.state,sessions:s.sessions.length,projects:s.workspaces.length}))}));t.assertions.assert(latest.complete&&latest.sources.some(s=>s.sessions.length>0),"initial authorized summaries missing");
    const revoked=await owner.fetch(`/app/sessions/${session}/revoke`,{method:"POST"});await revoked.body?.cancel();t.assertions.assert(revoked.ok,"session revoke failed");
    const stop = directory.subscribe(v=>{latest=v;});
    await directory.refresh({ sourceIds: new Set() }).catch(()=>{}).finally(stop);
    t.note(JSON.stringify({complete:latest.complete,states:latest.sources.map(s=>s.state),remainingSessions:latest.sources.reduce((n,s)=>n+s.sessions.length,0)}));
    t.assertions.assert(!latest.complete&&latest.sources.every(s=>s.state==="denied"&&s.sessions.length===0&&s.workspaces.length===0&&s.updatedAt===null),"confirmed Hub denial retained cached source content");
  }finally{directory?.close();o.client.close();o.daemon.stop();await o.mock.stop();relay.stop();await hub.stop();}
});
