import { act } from "../../framework/drivers/client.ts";
import { createRequire } from "node:module";
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

import {
  configureRelay,
  BlockedError,
  connectProductClient,
  defineSpecialty,
  startRelay,
} from "../../framework/public.ts";

// Fault sources: fb_XR0qEbstIxjW and fb_dr_jQLe1lL3t. Chromium is needed for
// native RTC, not to replace a daemon/client/transport with a browser mock.
defineSpecialty(
  {
    id: "specialty.connectivity.rtc-subscription-ownership",
    title: "Browser subscriptions remain live across RTC upgrades and fallback",
    oracle: "Real browser receives sequenced session events and completion over the same connection that owns its subscription with fresh connection identities and explicit business resubscription after RTC activation and real RTC failure; healthy RTC survives a relay outage",
    catches: ["empty new conversation after RTC connects", "history snapshot without subsequent events", "RTC fallback loses subscription", "unsubscribe targets a different peer"],
    tags: ["network-risk-v2", "multichannel","page-experience", "rtc-subscriptions", "connectivity"],
    runner: "playwright",
    llm: { default: "mock" },
    expectedDurationMs: 60000,
    timeoutMs: 150000,
    resources: { environments: 1, cpu: 2, memoryMb: 1024, io: 1, browser: 1, pool: "browser" },
    surfaces: ["browser", "relay", "daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
    requiredArtifacts: ["genehub-host-local", "genehub_guest.wasm"],
  },
  async (t) => {
    if (!t.browser) throw new BlockedError("Chromium with native WebRTC required");
    if (process.platform === "win32") throw new BlockedError("Relay pause injection requires POSIX signals");
    const relay = await startRelay({ openRoot: t.openRoot });
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env }).catch((error: unknown) => {
      relay.stop();
      throw error;
    });
    let server: { close(): Promise<void> } | undefined;
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      const attached = await configureRelay(opened.client, { relayUrl: relay.origin, joinToken: relay.joinToken });
      if (typeof attached.online !== "boolean" || !attached.rendezvousUrl)
        throw new Error("Relay attachment did not return a rendezvous URL");
      const url = attached.rendezvousUrl;
      await t.tools.waitUntil(async () => {
        const devices = await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");
        return Array.isArray(devices?.devices) && devices.remote.online;
      }, 20000);
      const invite = await act(opened.client, "device.invite", null);
      if (!(Boolean(invite?.expiresAt))) throw new Error("device.invite failed");
      const split = invite.code.indexOf(".");
      const inviteId = invite.code.slice(0, split);
      const pairing = await connectProductClient({
        url,
        inviteCredential: { inviteId, secret: invite.code.slice(split + 1) },
      });
      const credential = await (async () => {
        try {
          const reply = await act(pairing, "device.claim", { code: inviteId, deviceName: "rtc-browser" });
          if (!(Boolean(reply?.deviceId))) throw new Error("device.claim failed");
          return reply;
        } finally { pairing.close(); }
      })();
      const warmSessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const localEvents = await t.flows.main.attachEventLog(opened.client, sessionId);
      const page = await t.browser.newPage();
      // Serve the public package through Vite, as a real browser consumer.
      // Credentials are delivered in memory, never embedded in fixture files.
      const root = join(t.env.root, "rtc-browser");
      await mkdir(root, { recursive: true });
      const require = createRequire(join(t.openRoot, "packages/workbench/package.json"));
      const testingRequire = createRequire(join(t.openRoot, "testing/package.json"));
      const vite = await import(pathToFileURL(require.resolve("vite")).href);
      await writeFile(join(root, "index.html"), '<!doctype html><pre id="events"></pre><script type="module" src="/consumer.ts"></script>');
      await writeFile(join(root, "consumer.ts"), `
import { Client } from '@genehub/workbench/client';
const input = await window.connectionInput();
const operations = [], events = [], repairs = [], states = [], errors = [], rtcCandidates = [], rtcPairs = [];
const client = new Client({...input, rtcEnabled:false, heartbeatMs:1000, heartbeatTimeoutMs:1500, onDiagnostic(e) {
  if(e.kind==='error') { errors.push(e.detail.message); if(errors.length>8) errors.shift(); }
  if(e.kind==='operation' && e.detail.phase==='finish') operations.push({
    operation:e.detail.operation, transport:e.detail.transport, outcome:e.detail.outcome,
    streamResetCode:e.detail.streamResetCode,
  });
  if(e.kind==='rtc' && e.detail.milestone==='remoteCandidates') rtcCandidates.push({
    host:e.detail.remoteCandidateHost, srflx:e.detail.remoteCandidateSrflx,
    prflx:e.detail.remoteCandidatePrflx, relay:e.detail.remoteCandidateRelay,
  });
  if(e.kind==='rtc' && e.detail.milestone==='candidatePair') rtcPairs.push(e.detail);
}});
const handlers = {
  onEvent(e) { events.push(e); document.querySelector('#events').textContent=events.map(e=>e.event.type).join(' '); },
  onSnapshot(snapshot, initial) { if (!initial) repairs.push(snapshot); }
};
client.onStateChange(state => states.push(state));
const timelines = new Map();
const detach = id => { timelines.get(id)?.abort(); timelines.delete(id); };
const attach = async id => {
  detach(id);
  const controller = new AbortController();
  timelines.set(id, controller);
  const snapshot = await client.stream({method:"live",timeline:{sessionId:id},signal:controller.signal,...handlers});
  return {snapshot};
};
window.probe = {client,events,repairs,operations,states,errors,rtcCandidates,rtcPairs,attach,detach};
client.connect();
`);
      await page.exposeFunction("connectionInput", () => ({ url, credential }));
      const app = await vite.createServer({
        configFile: false, root, logLevel: "error",
        resolve: { alias: [{ find: "@genehub/workbench/client", replacement: testingRequire.resolve("@genehub/workbench/client") }] },
        server: { host: "127.0.0.1", port: 0, fs: { allow: [root, t.openRoot] } },
      });
      server = app;
      await app.listen();
      await page.addInitScript(() => {
        const NativePeer = window.RTCPeerConnection;
        (window as any).nativePeers = [];
        window.RTCPeerConnection = new Proxy(NativePeer, {
          construct(target, args) {
            const peer = Reflect.construct(target, args);
            (window as any).nativePeers.push(peer);
            return peer;
          },
        });
      });
      const diagnosticFailure = async (error: unknown): Promise<never> => {
        const observed = await page.evaluate(() => {
          const p = (window as any).probe;
          return p ? { state: p.client.connectionState, rtc: p.client.rtcState, failure: p.client.rtcFailure, errors: p.errors, states: p.states.slice(-8), operations: p.operations.slice(-8) } : { probe: false };
        });
        throw new Error(`${String(error)}; browser ${JSON.stringify(observed)}`);
      };
      try {
      await page.goto(app.resolvedUrls.local[0]);
      await page.waitForFunction(() => (window as any).probe?.client.connectionState === "ready", null, { timeout: 30000 }).catch(diagnosticFailure);
      const logicalId = await page.evaluate(() => (window as any).probe.client.logicalConnectionId);
      t.assertions.assert(typeof logicalId === "string", "logical identity missing");
      const initial = await page.evaluate((id) => (window as any).probe.attach(id), warmSessionId);
      t.assertions.assert(initial.snapshot.items.length === 0, "new session was not empty");
      await page.evaluate(() => (window as any).probe.client.setRtcEnabled(true));
      await page.waitForFunction(() => (window as any).probe.client.rtcState === "connected", null, { timeout: 30000 }).catch(diagnosticFailure);
      const rtcId = await page.evaluate(() => (window as any).probe.client.logicalConnectionId);
      t.assertions.assert(rtcId !== logicalId, "RTC upgrade reused the old physical endpoint");
      const remoteCandidates = await page.evaluate(() => (window as any).probe.rtcCandidates);
      t.assertions.assert(
        remoteCandidates.length >= 1 && remoteCandidates.every((counts: any) =>
          [counts.host, counts.srflx, counts.prflx, counts.relay].every((value) =>
            Number.isInteger(value) && value >= 0) &&
          counts.host + counts.srflx + counts.prflx + counts.relay > 0),
        "RTC answer candidate type diagnostics were missing or invalid",
      );
      await page.waitForFunction(() => (window as any).probe.rtcPairs.some((pair: any) =>
        pair.connectionState === "connected"), null, { timeout: 5_000 }).catch(diagnosticFailure);
      const pairEvidence = await page.evaluate(() => (window as any).probe.rtcPairs);
      t.assertions.assert(pairEvidence.some((pair: any) => pair.statsAvailable &&
        pair.selectedPair && ["host", "srflx", "prflx", "relay"].includes(pair.selectedLocalType) &&
        ["host", "srflx", "prflx", "relay"].includes(pair.selectedRemoteType) &&
        Number.isInteger(pair.pairSucceeded) && pair.pairSucceeded > 0),
      "native RTC connected without a usable selected candidate-pair diagnostic");
      t.assertions.assert(!/(?:\d{1,3}\.){3}\d{1,3}|candidate:|\.local/.test(JSON.stringify(pairEvidence)),
        "candidate-pair diagnostic included an address-bearing value");

      // Feedback described an upgrade that appears connected briefly and then
      // cycles. Keep using the native RTC path long enough to expose that case.
      for (let sample = 0; sample < 4; sample++) {
        await page.waitForTimeout(5_000);
        const held = await page.evaluate(async () => {
          const p = (window as any).probe;
          const reply = await p.client.readScope("workspace-list");
          return {
            catalog: Array.isArray(reply),
            state: p.client.connectionState,
            rtc: p.client.rtcState,
            logicalId: p.client.logicalConnectionId,
          };
        }).catch(diagnosticFailure);
        t.assertions.assert(
          held.catalog && held.state === "ready" &&
          held.rtc === "connected" && held.logicalId === rtcId,
          `RTC did not stay usable for 20 seconds (sample ${sample + 1}): ${JSON.stringify(held)}`,
        );
      }

      // Subscribe after the upgrade (the blank pane failure), then send an
      // actual mock-backed Agent turn and observe it independently on loopback.
      await page.evaluate(async (id) => {
        const p = (window as any).probe;
        await p.attach(id);
        await p.client.readScope("workspace-list");
      }, sessionId);
      opened.mock.script({ text: "subscription result" });
      await t.flows.main.sendPrompt(opened.client, sessionId, "Respond briefly.");
      await t.tools.waitUntil(() => localEvents.some((e) => e.type === "turnCompleted"), 45000);
      await page.waitForFunction(() => (window as any).probe.events.some((e: any) => e.event.type === "turnCompleted"), null, { timeout: 10000 });
      t.assertions.assert((await page.locator("#events").innerText()).includes("turnCompleted"), "browser never rendered completion");

      const sendMarker = async (text: string) => {
        opened.mock.script({ text: "marker received" });
        await t.flows.main.sendPrompt(opened.client, sessionId, text);
      };
      const seeMarker = async (text: string) => {
        await sendMarker(text);
        await page.waitForFunction(text => {
          const events = (window as any).probe.events.map((row: any) => row.event);
          const input = events.find((e: any) =>
            e.type === "item" && e.item.type === "userMessage" && e.item.text === text);
          return input && events.some((e: any) => e.type === "turnCompleted" && e.turnId === input.turnId);
        }, text, { timeout: 10_000 }).catch(diagnosticFailure);
      };

      // Reopening an existing conversation must load history AND remain live.
      const reopened = await page.evaluate(async (id) => {
        const p = (window as any).probe;
        p.detach(id);
        p.events.length = 0;
        return p.attach(id);
      }, sessionId);
      t.assertions.assert(reopened.snapshot.items.length > 0, "history snapshot missing");
      await seeMarker("after-reopen");
      const beforeFallback = await page.evaluate(() => (window as any).probe.repairs.length);
      await page.evaluate(() => (window as any).probe.client.setRtcEnabled(false));
      await page.waitForFunction(offset => (window as any).probe.client.connectionState === "ready" && (window as any).probe.repairs.length > offset, beforeFallback, { timeout: 20000 });
      await seeMarker("after-fallback");

      // A paused relay cannot stop events owned by an independent RTC endpoint.
      const beforeUpgrade = await page.evaluate(() => (window as any).probe.repairs.length);
      await page.evaluate(() => (window as any).probe.client.setRtcEnabled(true));
      await page.waitForFunction(() => (window as any).probe.client.rtcState === "connected", null, { timeout: 30000 }).catch(diagnosticFailure);
      await page.waitForFunction(offset => (window as any).probe.repairs.length > offset, beforeUpgrade, { timeout: 10000 });
      relay.process.kill("SIGSTOP");
      try {
        await page.evaluate(() => (window as any).probe.client.readScope("workspace-list"));
        await seeMarker("during-baseline-outage");
        t.assertions.assert(await page.evaluate(() => (window as any).probe.client.connectionState === "ready"), "healthy RTC was lost with the relay");
      } finally {
        relay.process.kill("SIGCONT");
      }
      const beforeFault = await page.evaluate(() => {
        const p = (window as any).probe;
        const before = { repairs: p.repairs.length, states: p.states.length, id: p.client.logicalConnectionId };
        // Terminate the actual Chromium peers; every replacement still uses native WebRTC.
        for (const peer of (window as any).nativePeers) peer.close();
        return before;
      });
      // The old RTC endpoint ends; business subscriptions rebuild on fresh admission.
      await page.waitForFunction(before => {
        const p = (window as any).probe;
        return p.client.connectionState === "ready" && p.client.logicalConnectionId !== before.id && p.repairs.length > before.repairs;
      }, beforeFault, { timeout: 30000 }).catch(diagnosticFailure);
      const afterFault = await page.evaluate(async () => {
        const p = (window as any).probe;
        const reply = await p.client.readScope("workspace-list");
        return { catalog: Array.isArray(reply), state: p.client.connectionState };
      }).catch(diagnosticFailure);
      t.assertions.assert(afterFault.catalog && afterFault.state === "ready", "new connection did not recover ordinary RPC");
      await seeMarker("after-reconnect");
      await page.evaluate(async (id) => {
        const p = (window as any).probe;
        p.detach(id);
        p.events.length = 0;
      }, sessionId);
      const completed = localEvents.filter(e => e.type === "turnCompleted").length;
      await sendMarker("while-unsubscribed");
      await t.tools.waitUntil(() => localEvents.filter(e => e.type === "turnCompleted").length > completed, 10_000);
      await page.evaluate(() => (window as any).probe.client.readScope("workspace-list"));
      const evidence = await page.evaluate(() => {
        const p = (window as any).probe;
        return { count: p.events.length, operations: p.operations };
      });
      t.assertions.assert(evidence.count === 0, "events delivered after unsubscribe");
      t.assertions.assert(evidence.operations.some((e: any) => e.operation === "workspace.list" && e.transport === "rtc" && e.outcome === "ok"), "ordinary RPC never used actual RTC");
      t.assertions.assert(evidence.operations.filter((e: any) => e.operation === "live").every((e: any) => e.outcome === "ok"), "subscription lifecycle failed");
      t.assertions.assert(evidence.operations.some((e: any) => e.operation === "live" && e.transport === "rtc" && e.outcome === "ok"), "subscription still used the temporary baseline selector");
      await page.evaluate(() => (window as any).probe.client.close());
      await page.close();
      t.note("Actual Chromium: native RTC stayed usable for 20 seconds with periodic RPCs; one logical identity for RPC/subscription/events; empty session, Agent completion, reopen, configured fallback, live events during relay pause, native RTC failure followed by business cursor repair on a fresh endpoint, and cancellation verified.");
      } catch (error) { await diagnosticFailure(error); }
    } finally {
      await server?.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      relay.stop();
    }
  },
);
