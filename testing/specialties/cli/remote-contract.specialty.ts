import { act } from "../../framework/drivers/client.ts";
import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import path from "node:path";
import { waitUntil } from "../../framework/tools/wait.ts";
import { configureRelay, defineSpecialty, parseJson, runGenetAsync, startRelay, type CaseContext } from "../../framework/public.ts";

type Opened=Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>;
type Reply={type:string;data:any;error?:{code:string;message:string;retryable:boolean;details?:{stage?:string;paired?:string[]}}};
const records=(s:string):Reply[]=>s.split("\n").filter(line=>line.trim().startsWith("{")).map(line=>JSON.parse(line));
async function fixture(t:CaseContext,run:(f:{opened:Opened;caller:Opened;machine:string;device:string;cli:(args:string[],stdin?:string)=>ReturnType<typeof runGenetAsync>;json:(args:string[])=>Promise<Reply>;settled:(session:string)=>Promise<number>})=>Promise<void>){
  const opened=await t.flows.main.openWorkspace({openRoot:t.openRoot,lease:t.env});
  const relay=await startRelay({openRoot:t.openRoot});
  const callerRoot=path.join(t.env.root,"caller");
  const lease={...t.env,root:callerRoot,home:path.join(callerRoot,"home"),data:path.join(callerRoot,"data"),workspace:path.join(callerRoot,"workspace"),config:path.join(callerRoot,"config"),logs:path.join(callerRoot,"logs"),env:{...t.env.env}};
  for(const dir of [lease.root,lease.home,lease.data,lease.workspace,lease.config,lease.logs])mkdirSync(dir,{recursive:true});
  Object.assign(lease.env,{HOME:lease.home,USERPROFILE:lease.home,GENEHUB_DATA_DIR:lease.data,GENEHUB_LOCAL_DATA_DIR:lease.data,GENEHUB_WORKSPACE_DIR:lease.workspace,GENEHUB_LOCAL_WORKSPACE_DIR:lease.workspace,GENEHUB_LOG:path.join(lease.logs,"daemon.log")});
  let caller:Opened|undefined;
  try{
    caller=await t.flows.main.openWorkspace({openRoot:t.openRoot,lease});
    await t.flows.main.configureMockProvider(opened.client,opened.mock);
    const cli=(args:string[],stdin?:string)=>runGenetAsync(caller!.daemon.genet,args,caller!.daemon.env,{stdin});
    const json=async(args:string[])=>{const result=await cli(args);return parseJson(result.stdout) as unknown as Reply;};
    await configureRelay(opened.client, {relayUrl:relay.origin,joinToken:relay.joinToken,channelCount:1});
    let endpoint="";
    await t.tools.waitUntil(async()=>{const r=await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");if(!Array.isArray(r?.devices))return false;endpoint=r.remote.rendezvousUrl??"";return r.remote.online&&endpoint!=="";},15000);
    const invite=await act(opened.client, "device.invite", null);if(!(Boolean(invite?.expiresAt)))throw new Error("no invite");
    const paired=await cli(["machine","pair",invite.code,"--endpoint",endpoint,"--name","TS CLI parity"]);
    const pairedReply=parseJson(paired.stdout) as unknown as Reply;
    t.assertions.assert(paired.code===0,"CLI pairing failed");
    const machine=pairedReply.data.machine.machineId as string;
    const listed=await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");if(!Array.isArray(listed?.devices))throw new Error("no paired devices");
    const device=listed.devices.find(d=>d.name==="TS CLI parity")?.id;if(!device)throw new Error("CLI device missing");
    const settled=async(session:string)=>{let seq=0;await t.tools.waitUntil(async()=>{const r=await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId:session });if(!Boolean(r?.summary?.id))return false;seq=r.seq;return r.summary.status==="idle";},30000);return seq;};
    await run({opened,caller,machine,device,cli,json,settled});
  }finally{caller?.client.close();caller?.daemon.stop();await caller?.mock.stop();opened.client.close();opened.daemon.stop();await opened.mock.stop();relay.stop();}
}
function check(id:string,oracle:string,run:Parameters<typeof fixture>[1],mock=false){
  defineSpecialty({id:`specialty.cli.remote-contract.${id}`,title:oracle,oracle,catches:["local and paired CLI disagree","remote failure loses recovery semantics","pairing or stream source silently changes"],tags:["core","cli","remote-cli-parity"],llm:{default:mock?"mock":"none"},expectedDurationMs:30000,timeoutMs:150000,resources:{environments:1,cpu:2,memoryMb:1536,io:1,browser:0},surfaces:["genet-cli","daemon","relay"],productInterfaces:["genet-cli","@genehub/workbench/client"]},t=>fixture(t,run));
}
check("identity-and-offline","A paired relay target answers as itself; offline is retryable",async({opened,machine,cli,json})=>{
  const context=await json(["context","--machine",machine]);
  if(context.type!=="context")throw new Error("remote context failed");
  if(context.data.source!=="remoteDaemon"||context.data.target.machineId!==machine||context.data.target.credential!=="pairedDeviceSecret")throw new Error("target identity or credential attribution changed");
  if((await json(["session","list","--active","--machine",machine])).type!=="session.list")throw new Error("remote sessions failed");
  await configureRelay(opened.client, null);
  let result:Reply|undefined;await new Promise(resolve=>setTimeout(resolve,300));
  for(let i=0;i<30;i++){const r=await cli(["session","list","--active","--machine",machine]);result=parseJson(r.stdout) as unknown as Reply;if(result.error?.code==="machineOffline"){if(r.code!==3||!result.error.retryable)throw new Error("offline exit/retry semantics changed");return;}await new Promise(resolve=>setTimeout(resolve,200));}
  throw new Error(`offline target returned ${result?.error?.code}`);
});
check("exact-bytes","Local and paired CLI return identical workspace/session/Agent bytes",async({opened,machine,cli})=>{
  let prior="";for(let i=0;i<50;i++){const r=await runGenetAsync(opened.daemon.genet,["agent","list"],opened.daemon.env);if(r.stdout===prior)break;prior=r.stdout;await new Promise(resolve=>setTimeout(resolve,200));}
  for(const args of [["workspace","list"],["session","list","--active"],["agent","list"],["agent","show","genet"]]){
    const local=await runGenetAsync(opened.daemon.genet,args,opened.daemon.env);const remote=await cli([...args,"--machine",machine]);
    if(local.code!==remote.code||local.stdout!==remote.stdout)throw new Error(`different local/remote bytes for ${args.join(" ")}`);
    if (args[1] === "show" && (local.code !== 0 || (parseJson(local.stdout).data as { agent?: { id?: string } }).agent?.id !== "genet")) {
      throw new Error("the selected Agent was not projected from the inventory");
    }
  }
  const missing = ["agent", "show", "nonexistent-sync-contract-agent"];
  const local = await runGenetAsync(opened.daemon.genet, missing, opened.daemon.env);
  const remote = await cli([...missing, "--machine", machine]);
  if (local.code === 0 || local.code !== remote.code || local.stdout !== remote.stdout || local.stderr !== remote.stderr ||
      (parseJson(local.stdout).error as { code?: string })?.code !== "targetNotFound") {
    throw new Error("missing Agent no longer has the same explicit local and paired failure");
  }
});
check("system-permissions", "Local and paired permission requests preserve the CLI receipt", async ({ opened, machine, cli }) => {
  const id = "permission-that-does-not-exist";
  const args = ["access", "request", id];
  const local = await runGenetAsync(opened.daemon.genet, args, opened.daemon.env);
  const remote = await cli([...args, "--machine", machine]);
  const receipt = (result: typeof local) => {
    const reply = parseJson(result.stdout) as unknown as Reply;
    if (result.code !== 0 || reply.type !== "access.request" ||
        reply.data.outcomes.length !== 1 || reply.data.outcomes[0].id !== id ||
        reply.data.outcomes[0].kind !== "skipped" || !Array.isArray(reply.data.report.items)) {
      throw new Error("permission request did not return its skipped outcome and inspected state");
    }
    const { checkedAt, ...report } = reply.data.report;
    if (!Number.isFinite(Date.parse(checkedAt))) throw new Error("permission report lost its timestamp");
    return { ...reply, data: { ...reply.data, report } };
  };
  if (local.stderr !== remote.stderr || JSON.stringify(receipt(local)) !== JSON.stringify(receipt(remote))) {
    throw new Error("paired permission request changed the CLI contract");
  }
});
check("shell-io","Remote shell preserves file bytes, stdin, stderr, child exit and timeout",async({opened,machine,cli})=>{
  writeFileSync(path.join(opened.workspaceRoot,"remote.txt"),"on remote");
  const shell=(args:string[],stdin?:string)=>cli(["--machine",machine,"--cwd",opened.workspaceRoot,"shell",...args],stdin);
  const cat=await shell(["--","cat","remote.txt"]);
  if(cat.code!==0||records(cat.stdout).filter(r=>r.type==="shell.output"&&r.data.stream==="stdout").map(r=>r.data.data).join("")!=="on remote")throw new Error("remote file output differs");
  const outside=path.join(opened.workspaceRoot,"..","outside-project.txt");
  writeFileSync(outside,"target OS user can read this");
  const crossProject=await shell(["--","cat",outside]);
  if(crossProject.code!==0||records(crossProject.stdout).filter(r=>r.type==="shell.output"&&r.data.stream==="stdout").map(r=>r.data.data).join("")!=="target OS user can read this")throw new Error("authenticated full connection was restricted to the project");
  const piped=await shell(["--","cat"],"piped from caller");
  if(piped.code!==0||records(piped.stdout).filter(r=>r.type==="shell.output"&&r.data.stream==="stdout").map(r=>r.data.data).join("")!=="piped from caller")throw new Error("stdin lost");
  const oversized = await shell(["--", "cat"], "x".repeat(1024 * 1024 + 1));
  const refusal = records(oversized.stdout).at(-1);
  if (oversized.code !== 4 || refusal?.type !== "error" || refusal.error?.code !== "invalid_args" ||
      !refusal.error.message.includes("at most 1048576 bytes")) {
    throw new Error("oversize stdin changed the published refusal");
  }
  const failed=await shell(["--","sh","-c","echo failed 1>&2; exit 7"]);const failedRows=records(failed.stdout);
  if(failed.code!==0||failedRows.at(-1)?.data.exitCode!==7||!failedRows.some(r=>r.type==="shell.output"&&r.data.stream==="stderr"&&r.data.data.includes("failed")))throw new Error("child failure became transport failure");
  const timeout=await shell(["--timeout","1","--","sleep","60"]);
  if(timeout.code!==0||records(timeout.stdout).at(-1)?.type!=="shell.exit"||records(timeout.stdout).at(-1)?.data.timedOut!==true||records(timeout.stdout).at(-1)?.data.exitCode===0)throw new Error("remote timeout not reported");
});
check("rejected-then-restored","A rejected peer proof is not called revocation; the original pairing still works after correction",async({caller,machine,cli})=>{
  const file=path.join(caller.daemon.env.GENEHUB_LOCAL_DATA_DIR!,"machines.json");
  const original=readFileSync(file);
  const store=JSON.parse(original.toString("utf8"));
  store.machines[0].secret="invalid-peer-proof";
  writeFileSync(file,JSON.stringify(store));
  try {
    const result=await cli(["context","--machine",machine]);
    const reply=parseJson(result.stdout) as unknown as Reply;
    if(result.code!==4||reply.error?.code!=="credentialRejected"||reply.error.retryable||reply.error.details?.stage!=="remoteAdmission")throw new Error("peer proof rejection lost its failure class");
    if(!reply.error.message.includes("does not prove device revocation")||reply.error.message.includes("pair again with a fresh invite"))throw new Error("ambiguous rejection directs the user to re-pair");
  } finally {writeFileSync(file,original);}
  const recovered=await cli(["context","--machine",machine]);
  if(recovered.code!==0||(parseJson(recovered.stdout) as unknown as Reply).data.source!=="remoteDaemon")throw new Error("the existing pairing did not recover");
});
check("revoked","A revoked device remains denied without inferring more than the peer reports",async({opened,machine,device,cli})=>{
  await act(opened.client, "device.revoke", {deviceId:device});
  const result=await cli(["session","list","--active","--machine",machine]);const reply=parseJson(result.stdout) as unknown as Reply;
  // Device removal is reported by the peer as the same generic admission
  // refusal as an invalid proof. Only an explicit Fabric Revoked can prove
  // revocation to the caller; the authorization boundary must still hold.
  if(result.code!==4||reply.error?.code!=="credentialRejected"||reply.error.retryable||reply.error.details?.stage!=="remoteAdmission")throw new Error(`revoked device result: exit=${result.code} error=${JSON.stringify(reply.error)}`);
});
check("stale-identity","A changed paired identity is refused; forget removes local credential",async({caller,machine,cli})=>{
  const record = await cli(["machine", "show", machine, "--paired"]);
  const saved = parseJson(record.stdout) as unknown as Reply;
  if (record.code !== 0 || saved.data.machineId !== machine || "secret" in saved.data) {
    throw new Error("exact paired lookup did not return a public credential record");
  }
  const missing = await cli(["machine", "show", machine.slice(0, -1), "--paired"]);
  const missingError = (parseJson(missing.stdout) as unknown as Reply).error;
  if (missing.code === 0 || missingError?.code !== "machineNotPaired" ||
      !missingError.details?.paired?.includes(machine)) {
    throw new Error("paired lookup must refuse prefixes and list the known exact IDs");
  }
  const file=path.join(caller.daemon.env.GENEHUB_LOCAL_DATA_DIR!,"machines.json");const store=JSON.parse(readFileSync(file,"utf8"));store.machines[0].fingerprint="AA-BB-CC-DD";writeFileSync(file,JSON.stringify(store));
  const result=await cli(["session","list","--active","--machine",machine]);const reply=parseJson(result.stdout) as unknown as Reply;
  if(result.code!==3||reply.error?.code!=="protocolIncompatible"||reply.error.retryable)throw new Error(`stale identity not refused: ${reply.error?.code}`);
  const forgotten=parseJson((await cli(["machine","forget",machine])).stdout) as unknown as Reply;if(forgotten.data.forgotten!==true)throw new Error("forget failed");
  const gone=await cli(["session","list","--active","--machine",machine]);const goneError=(parseJson(gone.stdout) as unknown as Reply).error;
  if(gone.code!==4||goneError?.code!=="internal"||goneError.details?.stage!=="hubTicket")throw new Error("forgotten credential reused instead of attempting account discovery");
});
check("background-replay","Remote Agent works after CLI exits and settled rounds recover without repeating live output",async({opened,machine,cli,settled})=>{
  opened.mock.script({text:"first watched answer"},{text:"second unwatched answer",delayMs:200},{text:"third resumed answer"},{text:"fourth reset answer"});
  const first=await cli(["agent","run","--agent","genet","--model","deepseek/deepseek-v4-flash","--workspace",opened.workspaceId,"--machine",machine,"First answer"]);
  const firstRows=records(first.stdout);const session=firstRows.find(r=>typeof r.data?.sessionId==="string")?.data.sessionId as string;
  if(first.code!==0||!session||!first.stdout.includes("first watched answer")||firstRows.at(-1)?.data.status!=="completed")throw new Error("remote prompt did not run on target");
  const seen=await settled(session);
  const background=await cli(["session","send",session,"Second answer","--machine",machine,"--no-wait"]);const backgroundResult=records(background.stdout).at(-1);
  if(background.code!==0||backgroundResult?.type!=="session.result"||backgroundResult.data.status!=="running"||backgroundResult.data.waited!==false)throw new Error("background send did not leave a running turn");
  if(await settled(session)<=seen)throw new Error("background turn did not settle");
  const resumed=await cli(["session","send",session,"Third answer","--machine",machine,"--since-seq",String(seen)]);
  const rows=records(resumed.stdout);
  const reset=rows.find(row=>row.type==="session.desync");
  const boundary=reset?.data.throughRoundId;
  if(resumed.code!==0||reset?.data.reset!==true||reset.data.resumeHint!==seen||typeof boundary!=="string"||
     resumed.stdout.includes("second unwatched answer")||!resumed.stdout.includes("third resumed answer")||
     rows.at(-1)?.data.status!=="completed")throw new Error("resume did not make the transition from settled history to live updates");
  const history=await cli(["session","narrative",session,"--machine",machine,"--through-round",boundary]);
  const narrative=parseJson(history.stdout) as unknown as Reply;
  if(history.code!==0||narrative.type!=="session.narrative"||!Array.isArray(narrative.data?.page?.items)){
    throw new Error(`bounded narrative failed: ${narrative.error?.code??narrative.type}`);
  }
  const texts=(narrative.data.page.items as {text?:string}[]).map(item=>item.text);
  if(texts.filter(text=>text==="second unwatched answer").length!==1||
     texts.includes("third resumed answer"))throw new Error("bounded history did not recover the missed answer exactly once");
  const zero=await cli(["session","send",session,"Fourth answer","--machine",machine,"--since-seq","0"]);
  const zeroRows=records(zero.stdout);
  if(zero.code!==0||zeroRows[0]?.type!=="session.attached"||zeroRows[1]?.data.reset!==true||
     zero.stdout.includes("second unwatched answer")||!zero.stdout.includes("fourth reset answer")||
     opened.mock.requests.length!==4)throw new Error("explicit reset or model request count differs");
  opened.mock.script({text:"bare name response"});
  const shorthand=await cli(["genet","--model","deepseek/deepseek-v4-flash","--workspace",opened.workspaceId,"--machine",machine,"Start from the bare Agent name"]);
  const shorthandRows=records(shorthand.stdout);
  if(shorthand.code!==0||shorthandRows[0]?.type!=="session.created"||
     !shorthand.stdout.includes("bare name response")||shorthandRows.at(-1)?.data.status!=="completed"){
    throw new Error("the bare Agent name did not reach its own conversation entry");
  }
},true);

check("generic-protocol", "Generic CLI exchanges preserve source, guarded receipts and stream frames", async ({ opened, caller, machine, cli }) => {
  const local = (args: string[], stdin?: string) => runGenetAsync(opened.daemon.genet, args, opened.daemon.env, { stdin });
  const remote = (args: string[], stdin?: string) => cli([...args, "--machine", machine], stdin);
  const args = (value: unknown) => ["--args", JSON.stringify(value)];
  const compare = async (argv: string[], stdin?: string) => {
    const here = await local(argv, stdin);
    const paired = await remote(argv, stdin);
    if (here.code !== 0 || paired.code !== 0 || here.stdout !== paired.stdout) {
      throw new Error(`local and paired ${argv.slice(0, 2).join(" ")} diverged (${here.code}/${paired.code}): ${here.stderr} ${paired.stderr}`);
    }
    return records(here.stdout);
  };

  const snapshot = (await compare(["sync", "workspace-list"]))[0];
  const roster = snapshot?.data?.layout?.[""];
  if (snapshot?.type !== "sync" || !Array.isArray(roster) ||
      !roster.some((key: string) => snapshot.data[key]?.id === opened.workspaceId)) {
    throw new Error("sync snapshot did not identify the requested source workspace");
  }
  const receipt = ["call", "agentSpace.configure", "--if-token", "0", "--op-id", "generic-action"];
  const action = { workspaceId: opened.workspaceId, operation: { kind: "setLifecycle", lifecycle: "persistent" } };
  const first = await remote([...receipt, ...args(action)]);
  const replay = await local([...receipt, ...args(action)]);
  if (first.code !== 0 || replay.code !== 0 || first.stdout !== replay.stdout ||
      records(first.stdout)[0]?.data.agentSpace?.revision !== 1) throw new Error("guarded action lost its durable receipt");
  const conflict = await remote([...receipt, ...args({ ...action, operation: { kind: "setLifecycle", lifecycle: "pooled" } })]);
  if (conflict.code !== 4 || !records(conflict.stdout)[0]?.error?.message.includes("different request")) {
    throw new Error("same operation id with different arguments was accepted");
  }

  const shell = await compare(["stream", "shell.run", ...args({ workspaceId: opened.workspaceId, argv: ["cat"] })], "same stdin");
  if (shell.find(row => row.type === "stdout")?.data !== "same stdin" || shell.at(-1)?.type !== "exit") {
    throw new Error("streamed shell frames lost stdin or exit");
  }
  const filename = path.join(opened.workspaceRoot, "generic-file.txt");
  writeFileSync(filename, "byte-for-byte");
  const file = await compare(["stream", "file.read", ...args({ path: filename })]);
  const bytes = Buffer.concat(file.filter(row => row.type === "bytes").map(row =>
    Buffer.from((row as unknown as { base64: string }).base64, "base64")));
  if (bytes.toString() !== "byte-for-byte") throw new Error("stream changed file bytes");
  const terminal = await remote(["stream", "pty", ...args({ type: "open", workspaceId: opened.workspaceId })],
    JSON.stringify({ type: "close", id: 1 }) + "\n");
  if (terminal.code !== 0 || !records(terminal.stdout).some(row => row.type === "answer")) {
    throw new Error(`terminal control did not receive its answer (${terminal.code}): ${terminal.stderr}`);
  }

  const controller = new AbortController();
  const chunks: Buffer[] = [];
  const watcher = runGenetAsync(caller.daemon.genet, ["sync", "directory", "--watch", "--machine", machine],
    caller.daemon.env, { signal: controller.signal, onStdout: chunk => chunks.push(chunk) });
  try {
    const deadline = Date.now() + 10_000;
    for (;;) {
      const complete = Buffer.concat(chunks).toString("utf8").split("\n").slice(0, -1)
        .some(line => (JSON.parse(line) as { complete?: boolean }).complete);
      if (complete) break;
      if (Date.now() >= deadline) throw new Error("watch did not receive a confirmed directory batch");
      await new Promise(resolve => setTimeout(resolve, 50));
    }
  } finally {
    controller.abort();
    await watcher;
  }
});

check("bulk-watch", "A paired CLI can observe a durable draft larger than the ordinary frame budget", async ({ opened, caller, machine, cli }) => {
  const { id: sessionId } = await act(opened.client, "session.create", {
    workspaceId: opened.workspaceId, agentId: "genet", modelId: "deepseek/deepseek-v4-flash",
    creationId: "bulk-watch", title: null, modeId: null, cwd: null,
  });
  await act(opened.client, "session.drafts.edit", {
    sessionId, operation: "save", draft: { id: "bulk", text: "Initial", attachments: [] }, nameSession: false,
  });

  const meta = path.join(opened.workspaceRoot, ".genethub", "sessions", sessionId, "meta.json");
  const durable = JSON.parse(readFileSync(meta, "utf8"));
  const body = "bulk-draft-".repeat(320_000);
  durable.drafts[0].text = body;
  writeFileSync(meta + ".next", JSON.stringify(durable), { mode: 0o600 });
  renameSync(meta + ".next", meta);
  await waitUntil(async () => {
    const drafts = await opened.client.readScope("session.drafts", { sessionId });
    return drafts[0]?.text === body;
  }, 20_000);
  const query = ["sync", "session.drafts", "--query", JSON.stringify({ sessionId }), "--machine", machine];
  const snapshot = await cli(query);
  if (snapshot.code !== 0 || !snapshot.stdout.includes(body)) {
    throw new Error(`the finite read could not confirm the durable draft (exit ${snapshot.code}, stdout ${snapshot.stdout.length} bytes)`);
  }

  const stop = new AbortController();
  const chunks: Buffer[] = [];
  let complete = false;
  const watcher = runGenetAsync(caller.daemon.genet, [...query, "--watch"], caller.daemon.env, {
    signal: stop.signal,
    onStdout(chunk) {
      chunks.push(chunk);
      if (chunk.at(-1) === 10) {
        complete = records(Buffer.concat(chunks).toString("utf8")).some(
          row => (row as unknown as { complete?: boolean }).complete,
        );
      }
    },
  }).then(result => {
    if (!stop.signal.aborted) throw new Error(`bulk watch closed early (${result.code}): ${result.stdout.slice(0, 300)} ${result.stderr}`);
    return result;
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([watcher, new Promise<void>((resolve, reject) => {
      const deadline = Date.now() + 10_000;
      const check = () => {
        if (complete) resolve();
        else if (Date.now() >= deadline) reject(new Error("bulk watch did not receive a complete batch"));
        else timer = setTimeout(check, 50);
      };
      check();
    })]);
    if (!Buffer.concat(chunks).includes(body)) throw new Error("watch lost the confirmed draft bytes");
  } finally {
    clearTimeout(timer);
    stop.abort();
    await watcher;
  }
});

check("workspace-aliases", "Workspace aliases preserve positional arguments, output kinds and durable Space guards", async ({ opened, cli, machine, device }) => {
  const local = (argv: string[]) => runGenetAsync(opened.daemon.genet, argv, opened.daemon.env);
  const checked = async (argv: string[], type: string, remote = false) => {
    const result = await (remote ? cli([...argv, "--machine", machine]) : local(argv));
    const reply = parseJson(result.stdout) as unknown as Reply;
    if (result.code !== 0 || reply.type !== type) {
      throw new Error(`unexpected ${argv.slice(0, 2).join(" ")} outcome (${result.code}): ${result.stderr}`);
    }
    return reply.data;
  };
  const id = opened.workspaceId;
  const root = opened.workspaceRoot;
  const here = await checked(["workspace", "open", root], "workspace.open");
  const paired = await checked(["workspace", "open", root], "workspace.open", true);
  if (here.workspace.id !== id || JSON.stringify(here) !== JSON.stringify(paired)) {
    throw new Error("workspace registration alias changed source or output");
  }
  const show = ["workspace", "show", id];
  const [localShow, pairedShow] = await Promise.all([local(show), cli([...show, "--machine", machine])]);
  const shown = parseJson(localShow.stdout) as unknown as Reply;
  if (localShow.code !== 0 || pairedShow.code !== localShow.code || localShow.stdout !== pairedShow.stdout ||
      localShow.stderr !== pairedShow.stderr || shown.type !== "workspace.show" || shown.data.workspace.id !== id) {
    throw new Error("workspace show no longer exposes the same confirmed fact through both CLI paths");
  }

  const uncovered = path.join(path.dirname(root), "auto-open-project");
  mkdirSync(uncovered);
  const prepare = [
    "agent", "run", "--agent", "genet", "--model", "deepseek/deepseek-v4-flash",
    "--cwd", uncovered, "--creation-id", "auto-open-project", "--prepare-only", "--no-wait",
    "Prepare a session without starting a turn.",
  ];
  const withoutOpen = await cli([...prepare, "--machine", machine]);
  if (withoutOpen.code !== 4 || records(withoutOpen.stdout)[0]?.error?.code !== "targetNotFound") {
    throw new Error("the CLI did not require opt-in before opening an uncovered path");
  }
  const prepared = await checked([...prepare, "--open-workspace"], "session.created", true);
  const { summary } = await checked(["session", "get", prepared.sessionId], "session.get", true);
  const { workspaces } = await checked(["workspace", "list"], "workspace.list", true);
  if (!prepared.prepared || summary.workspaceId === id ||
      !workspaces.some((workspace: { id: string; root: string }) =>
        workspace.id === summary.workspaceId && workspace.root === uncovered)) {
    throw new Error("auto-open did not register and select the requested project on the target");
  }

  const extra = path.join(root, "extra-root");
  const primary = path.join(root, "primary");
  mkdirSync(extra);
  mkdirSync(primary);
  const refused = await cli(["workspace", "add-root", id, extra, "--machine", machine]);
  if (refused.code !== 4 || !refused.stderr.includes("adding roots requires a .code-workspace")) {
    throw new Error("plain directory unexpectedly accepted an additional root");
  }
  const saved = path.join(root, "alias.code-workspace");
  writeFileSync(saved, JSON.stringify({ folders: [{ path: "primary" }] }));
  const registered = await checked(["workspace", "open", saved], "workspace.open");
  if (registered.workspace.id !== id) throw new Error("saved file changed the owning workspace id");
  const changed = await checked(["workspace", "add-root", id, extra], "workspace.add-root", true);
  if (!changed.workspace.folders.some((folder: { root: string }) => folder.root === extra)) {
    throw new Error("add-root alias lost the supplied folder");
  }

  const space = await checked(["space", "open", saved], "space.open");
  const inspected = await checked(["space", "inspect", "--workspace", id], "space.inspect");
  if (space.workspace.id !== id || inspected.workspaceId !== id || inspected.name !== space.workspace.name) {
    throw new Error("registered Space inspect and open disagree on the selected workspace");
  }
  const remoteSpace = await cli(["space", "inspect", "--workspace", id, "--machine", machine]);
  if (remoteSpace.code !== 2 || records(remoteSpace.stdout)[0]?.error?.code !== "commandNotRoutable") {
    throw new Error("registered Space commands unexpectedly accepted remote routing");
  }

  const settings = ["space", "lifecycle", "set", "--workspace", id, "--revision", "0", "--lifecycle", "persistent"];
  const plan = await checked([...settings, "--plan"], "space.change-plan");
  const mismatched = await local([...settings, "--plan-digest", plan.planDigest + "-changed", "--action-id", "wrong-plan"]);
  if (mismatched.code !== 4 || records(mismatched.stdout)[0]?.error?.code !== "conflict") {
    throw new Error("AgentSpace apply accepted a mismatched plan");
  }
  const apply = [...settings, "--plan-digest", plan.planDigest, "--action-id", "stable-workspace-alias"];
  const committed = await checked(apply, "space.configured");
  const replayed = await checked(apply, "space.configured");
  if (committed.agentSpace?.revision !== 1 || JSON.stringify(committed) !== JSON.stringify(replayed)) {
    throw new Error("space aliases did not keep the same guarded receipt");
  }
  await checked(["space", "component", "set", "--workspace", id, "--component", "executor"], "space.configured");
  const children = await checked(["space", "children", "--workspace", id], "space.children");
  if (children.workspaceId !== id || !Array.isArray(children.children)) {
    throw new Error("registered Space children did not identify the configured executor");
  }

  const terminated = await checked(["workspace", "terminate", id], "workspace.terminate");
  const resumed = await checked(["workspace", "resume", id], "workspace.resume");
  const removed = await checked(["workspace", "remove", id, "--terminate"], "workspace.remove");
  if (terminated.workspaceId !== id || terminated.terminated !== true ||
      resumed.workspaceId !== id || resumed.terminated !== false ||
      removed.workspaceId !== id || removed.removed !== true) {
    throw new Error("workspace action aliases changed stable result fields");
  }
  const revoked = await checked(["device", "revoke", device], "device.revoke");
  if (revoked.deviceId !== device || revoked.revoked !== true) {
    throw new Error("device revoke changed stable result fields");
  }
});

check("history-aliases", "History aliases keep paging, projection and paired CLI bytes", async ({ opened, machine, cli, settled }) => {
  const local = (argv: string[]) => runGenetAsync(opened.daemon.genet, argv, opened.daemon.env);
  const compare = async (argv: string[], field: string) => {
    const here = await local(argv);
    const paired = await cli([...argv, "--machine", machine]);
    if (here.code !== 0 || paired.code !== here.code || here.stdout !== paired.stdout) {
      throw new Error(`history alias ${argv[1]} diverged (${here.code}/${paired.code}): ${here.stderr} ${paired.stderr}`);
    }
    const envelope = parseJson(here.stdout) as unknown as Reply;
    if (envelope.type !== `session.${argv[1]}` || !Object.hasOwn(envelope.data, field)) {
      throw new Error(`history alias ${argv[1]} changed the envelope or omitted ${field}`);
    }
    return envelope.data;
  };

  opened.mock.script({ text: "A persisted answer for the history aliases" });
  const started = await local(["agent", "run", "--agent", "genet", "--model", "deepseek/deepseek-v4-flash",
    "--workspace", opened.workspaceId, "Write a short answer"]);
  const id = records(started.stdout).find(row => typeof row.data?.sessionId === "string")?.data.sessionId;
  if (started.code !== 0 || !id) throw new Error(`fixture did not create a session: ${started.stderr}`);
  await settled(id);

  const summary = await compare(["session", "get", id], "summary");
  const explicitSummary = await compare(["session", "get", id, "--summary"], "summary");
  if (JSON.stringify(summary) !== JSON.stringify(explicitSummary)) throw new Error("--summary changed the output");
  const componentArgs = ["session", "components", id];
  const componentResult = await local(componentArgs);
  const components = parseJson(componentResult.stdout) as unknown as Reply;
  if (componentResult.code !== 0 || components.type !== "session.components" ||
      components.data.sessionId !== id || !Array.isArray(components.data.components)) {
    throw new Error("component projection lost the session id or component list");
  }
  const declined = await cli([...componentArgs, "--machine", machine]);
  if (declined.code !== 2 || records(declined.stdout)[0]?.error?.code !== "commandNotRoutable") {
    throw new Error("components did not preserve its local-only CLI contract");
  }
  const rounds = await compare(["session", "rounds", id, "--limit", "2"], "page");
  const round = rounds.page.rounds[0]?.roundId;
  if (typeof round !== "string") throw new Error("fixture produced no round");
  await compare(["session", "inspect", id, "--through-round", round], "inspection");
  await compare(["session", "narrative", id, "--through-round", round, "--limit", "2"], "page");
  const trunks = await compare(["session", "trunks", id, "--round", round, "--limit", "2"], "layer");
  const index = trunks.layer.trunks[0]?.index;
  if (typeof index !== "number") throw new Error("fixture produced no trunk");
  const trunk = await compare(["session", "trunk", id, "--round", round, "--index", String(index)], "trunk");
  if (!Array.isArray(trunk.blobRefs)) throw new Error("trunk projection dropped opaque blob references");
  await compare(["session", "context", id, "--through-round", round, "--budget-tokens", "1000"], "context");
}, true);

check("session-action-aliases", "Session action aliases keep output, metadata and pause semantics", async ({ opened, machine, cli, settled }) => {
  const local = (argv: string[]) => runGenetAsync(opened.daemon.genet, argv, opened.daemon.env);
  const remote = (argv: string[]) => cli([...argv, "--machine", machine]);
  const checked = async (argv: string[], kind: string, paired = false) => {
    const result = await (paired ? remote(argv) : local(argv));
    const reply = parseJson(result.stdout) as unknown as Reply;
    if (result.code !== 0 || reply.type !== kind) throw new Error(`${kind} failed: ${result.stderr}`);
    return reply.data;
  };
  opened.mock.script({ text: "Persisted metadata session" });
  const created = await local(["agent", "run", "--agent", "genet", "--model", "deepseek/deepseek-v4-flash",
    "--workspace", opened.workspaceId, "--label", "old", "Write a short answer"]);
  const id = records(created.stdout).find(row => typeof row.data?.sessionId === "string")?.data.sessionId;
  if (created.code !== 0 || !id) throw new Error(`fixture did not create a session: ${created.stderr}`);
  await settled(id);

  const updates = await Promise.all([
    checked(["session", "label", id, "--add", "local", "--remove", "old"], "session.label"),
    checked(["session", "label", id, "--add", "paired"], "session.label", true),
  ]);
  if (updates.some(row => row.session.id !== id)) throw new Error("label operation returned the wrong source session");
  const described = await checked(["session", "describe", id, "  metadata from peer  "], "session.describe", true);
  const { labels, description } = described.session;
  if (!labels.includes("local") || !labels.includes("paired") || labels.includes("old") || description !== "metadata from peer") {
    throw new Error("concurrent labels or normalized description were lost");
  }

  const archived = await checked(["session", "archive", id], "session.archive", true);
  const restored = await checked(["session", "archive", id, "--unarchive"], "session.archive");
  const paused = await checked(["session", "interrupt", id], "session.interrupt", true);
  const closed = await checked(["session", "close", id], "session.close");
  if (archived.session.archived !== true || restored.session.archived !== false ||
      paused.sessionId !== id || closed.sessionId !== id) {
    throw new Error("archive, interrupt or close alias changed the result contract");
  }
}, true);
