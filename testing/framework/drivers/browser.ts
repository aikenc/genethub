import { mkdirSync } from "node:fs";
import { spawn } from "node:child_process";
import path from "node:path";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import type { BrowserContext, BrowserContextOptions, Page } from "playwright";
import type { Target } from "@genehub/workbench/client";
import type { DaemonEndpoint } from "./daemon.ts";
import { BlockedError, createLease, releaseLease, waitForExit } from "../../infrastructure/public.ts";

type BrowserEvidence = { trace?: boolean; naturalVisibility?: boolean; profileDir?: string; clientDiagnostics?: boolean };

export async function openBrowser(options: BrowserContextOptions = {}, evidence: BrowserEvidence = {}) {
  if (process.env.TESTCTL_BROWSER_SELECTED !== "1") throw new BlockedError("Select a Playwright case to use the browser fixture");
  const { chromium } = await import("playwright");
  let browser;
  let persistent: BrowserContext | undefined;
  let stopNative: (() => Promise<void>) | undefined;
  try {
    if (evidence.profileDir) {
      if (evidence.naturalVisibility) throw Error("A persistent browser profile cannot use the natural-visibility fixture");
      mkdirSync(evidence.profileDir,{recursive:true});
      persistent=await chromium.launchPersistentContext(evidence.profileDir,{...options,headless:true});
      browser=persistent.browser()!;
    } else if (evidence.naturalVisibility) {
      if (Object.keys(options).some(key => key !== "viewport")) throw new Error("Natural visibility supports viewport options only");
      // Playwright's normal launch enables focus emulation on its own CDP
      // session. A second session cannot clear that override. A fresh owned
      // profile plus public noDefaults keeps real browser visibility intact.
      const lease = createLease("genehub-browser-");
      const child = spawn(chromium.executablePath(), ["--no-sandbox", "--no-first-run", "--disable-dev-shm-usage", "--remote-debugging-port=0", `--user-data-dir=${path.join(lease.data, "profile")}`, "about:blank"], {
        env: { ...process.env, ...lease.env }, stdio: ["ignore", "ignore", "pipe"],
        // Its own group so a renderer or crash handler cannot outlive the
        // browser when the case is cancelled or times out.
        detached: process.platform !== "win32",
      });
      const signalGroup = (signal: NodeJS.Signals) => {
        if (child.pid !== undefined) {
          try { process.kill(-child.pid, signal); } catch { /* already gone */ }
        }
      };
      stopNative = async () => {
        try {
          // The leader can already be gone while renderers or a crash handler
          // still hold the profile. Signal the group unconditionally, then
          // make sure the leader is reaped.
          signalGroup("SIGTERM");
          const exited = await waitForExit(child, 5000).catch(() => null);
          signalGroup("SIGKILL");
          if (exited === null) await waitForExit(child, 1000).catch(() => null);
        } finally { releaseLease(lease); }
      };
      const endpoint = await new Promise<string>((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("Chromium did not expose a debugging endpoint")), 15000);
        let tail = "";
        child.stderr!.on("data", (chunk: Buffer) => {
          tail = (tail + chunk.toString()).slice(-4096);
          const found = /DevTools listening on (ws:\/\/[^\s]+)/.exec(tail);
          if (found) { clearTimeout(timer); resolve(found[1]!); }
        });
        child.once("error", error => { clearTimeout(timer); reject(error); });
        child.once("exit", () => { clearTimeout(timer); reject(new Error("Chromium exited before connecting")); });
      });
      browser = await chromium.connectOverCDP(endpoint, { noDefaults: true });
    } else browser = await chromium.launch({ headless: true });
  }
  catch (error) { await stopNative?.(); throw new BlockedError(`Playwright Chromium is unavailable: ${String(error)}`); }
  try {
  const context = persistent ?? (evidence.naturalVisibility ? browser.contexts()[0]! : await browser.newContext(options));
  const artifacts = process.env.TESTCTL_BROWSER_ARTIFACTS;
  if (artifacts) mkdirSync(artifacts, { recursive: true });
  if (evidence.trace !== false) await context.tracing.start({ screenshots: true, snapshots: true });
  const page = await context.newPage();
  if (evidence.naturalVisibility && options.viewport) await page.setViewportSize(options.viewport);
  page.setDefaultTimeout(15_000);
  return { page, context, async close() {
    try { if (evidence.trace !== false) await context.tracing.stop(artifacts ? { path: path.join(artifacts, "trace.zip") } : undefined); }
    finally { try { if(persistent) await persistent.close(); else await browser.close(); } finally { await stopNative?.(); } }
  } };
  } catch (error) {
    try { await browser.close(); } finally { await stopNative?.(); }
    throw error;
  }
}

/** Mount the public embedding entry against the real authenticated endpoint.
 * Vite is the product build pipeline; no private store or UI implementation
 * is imported or replaced by a test double. */
export async function openWorkbenchPage(openRoot: string, getEndpoint: () => DaemonEndpoint, workspaceId: string, sessionId: string, options: BrowserContextOptions = {}, evidence: BrowserEvidence & { beforeNavigate?(page: Page): Promise<void> } = {}, catalog?: { targets(): Target[]; endpoint(id:string): DaemonEndpoint; cacheScope?(): string }) {
  const endpoint = getEndpoint();
  const require = createRequire(path.join(openRoot, "packages/workbench/package.json"));
  const vite = await import(pathToFileURL(require.resolve("vite")).href);
  const root = path.join(openRoot, "packages/workbench");
  const originalCwd = process.cwd();
  // The product's Tailwind/PostCSS configuration resolves content from its
  // package cwd, exactly as npm run dev does. Each case has its own process.
  process.chdir(root);
  const entry = require.resolve("@genehub/workbench");
  const script = `import React from 'react'; import {createRoot} from 'react-dom/client';
import {App, Client, browserHost, parseAssetPreviewPath, parsePreviewPopout, PreviewPopoutPage, watchPreviewConnectionFragment} from ${JSON.stringify(entry)}; import '@genehub/workbench/theme.css';
const host = {kind:'browser', watchTargets:browserHost().watchTargets, cacheScope:async()=>${catalog?.cacheScope ? "await (await fetch('/__test_cache_scope')).json()" : "null"}, endpoint:async()=>{const e=await (await fetch('/__test_endpoint')).json();return {...e,via:'loopback',label:e.label??'Browser test machine'};}, notify:()=>{}, openExternal:()=>{}};
${catalog ? `host.targets=async()=>await (await fetch('/__test_targets')).json();host.openTarget=async(id)=>{const r=await fetch('/__test_source?id='+encodeURIComponent(id));if(!r.ok)throw Object.assign(new Error('source unavailable'),{status:r.status});return {...await r.json(),via:'loopback'};};` : ""}
const source = parseAssetPreviewPath(window.location.pathname);
if (source) watchPreviewConnectionFragment();
// The popout must inherit the opener's authenticated client through the real
// public bridge. Giving it the fixture host would hide a broken bridge.
${evidence.clientDiagnostics ? "const connect = (endpoint,redial) => new Client({...endpoint,localServerProof:endpoint.credential ? undefined : endpoint.localServerProof,redial,rtcEnabled:false,onDiagnostic:event=>{window.dispatchEvent(new CustomEvent('genehub-test-client-diagnostic',{detail:event}));}});" : ""}
const page = source ? React.createElement(PreviewPopoutPage,{source,context:parsePreviewPopout(window.location.search,window.location.hash)}) : React.createElement(App,{host${evidence.clientDiagnostics ? ",connect" : ""}});
createRoot(document.getElementById('root')).render(${catalog ? 'React.createElement(React.StrictMode,null,page)' : 'page'});`;
  const server = await vite.createServer({
    root, configFile: path.join(root, "vite.config.ts"),
    server: { host: "127.0.0.1", port: 0, open: false },
    plugins: [{
      name: "test-public-workbench-embed",
      configureServer(server: { middlewares: { use(handler: (request: { url?: string }, response: { statusCode: number; setHeader(name: string, value: string): void; end(body: string): void }, next: () => void) => void): void } }) {
        server.middlewares.use((request, response, next) => {
          if (catalog?.cacheScope && request.url === "/__test_cache_scope") {
            response.setHeader("Content-Type", "application/json"); response.setHeader("Cache-Control", "no-store");
            response.end(JSON.stringify(catalog.cacheScope())); return;
          }
          if (catalog && request.url === "/__test_targets") {
            response.setHeader("Content-Type", "application/json"); response.setHeader("Cache-Control", "no-store");
            response.end(JSON.stringify(catalog.targets())); return;
          }
          if (catalog && request.url?.startsWith("/__test_source?")) {
            response.setHeader("Content-Type", "application/json"); response.setHeader("Cache-Control", "no-store");
            try {
              const id=new URL(request.url,"http://localhost").searchParams.get("id")??"";
              const target=catalog.targets().find(t=>t.id===id); if(!target)throw new Error("unknown source");
              response.end(JSON.stringify({...catalog.endpoint(id),label:target.label}));
            } catch { response.statusCode=503;response.end(JSON.stringify({error:"source_unavailable"})); }
            return;
          }
          if (request.url !== "/__test_endpoint") return next();
          response.setHeader("Content-Type", "application/json");
          response.setHeader("Cache-Control", "no-store");
          const current=getEndpoint();
          response.end(JSON.stringify({...current,...(catalog ? {label:catalog.targets().find(t=>t.deviceHandle===current.localServerProof.machineId||t.id===current.localServerProof.machineId)?.label} : {})}));
        });
      },
      transformIndexHtml(html: string) { return html.replace('src="/src/main.tsx"', 'src="/__test_workbench.ts"'); },
      resolveId(id: string) { if (id === "/__test_workbench.ts") return "\0test-workbench"; },
      load(id: string) { if (id === "\0test-workbench") return script; },
    }],
  });
  try {
    await server.listen();
    const url = server.resolvedUrls?.local[0];
    if (!url) throw new Error("Vite did not expose the public Workbench");
    let browser = await openBrowser(options, evidence);
    try {
      await evidence.beforeNavigate?.(browser.page);
      const route = `d/${encodeURIComponent(endpoint.localServerProof.machineId)}/w/${encodeURIComponent(workspaceId)}/s/${encodeURIComponent(sessionId)}`;
      await browser.page.goto(url + route, {waitUntil: "domcontentloaded", timeout: 45_000});
      return {
        get page() {return browser.page;}, get context() {return browser.context;},
        async restart(whileClosed?: () => Promise<void>) {
          if (!evidence.profileDir) throw Error("Browser restart requires an explicit persistent profile");
          await browser.close(); await whileClosed?.(); browser=await openBrowser(options,evidence);
          await evidence.beforeNavigate?.(browser.page);
          await browser.page.goto(url + route,{waitUntil:"domcontentloaded",timeout:45_000});
        },
        async close() { try { await browser.close(); } finally { await server.close(); process.chdir(originalCwd); } }
      };
    } catch (error) { await browser.close(); throw error; }
  } catch (error) { await server.close(); process.chdir(originalCwd); throw error; }
}
