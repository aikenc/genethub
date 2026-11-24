import { fetchPreview } from "../../framework/public.ts";
import { act } from "../../framework/drivers/client.ts";
import { createHash, randomBytes } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { performance } from "node:perf_hooks";

import {
  configureRelay,
  BlockedError,
  connectProductClient,
  daemonEndpoint,
  defineSpecialty,
  measureTcpTransfer,
  startRelay,
  startShapedTcpProxy,
  startTcpPayloadServer,
  tryLocateDaemonComponent,
  tryLocateHost,
  type CaseContext,
  type ClientDiagnosticEvent,
  type NetworkLinkProfile,
  type ShapedTcpProxyStats,
  type TcpPayloadServer,
  type TcpTransferSample,
} from "../../framework/public.ts";

type Opened = Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>;
type ProductClient = Opened["client"];

const MIB = 1024 * 1024;
const LINK_BANDWIDTH_MBPS = 100;
// Direct paths must reach the same share of plain TCP as before the pacing
// removal. Measured samples at the 2MiB local lookahead are 94.6% (0ms RTT),
// 96.0% (100ms) and 85.8% (200ms), so 85% is the honest floor rather than a
// relaxed target.
const DIRECT_TARGET_UTILIZATION = 0.85;
const RELAY_TARGET_UTILIZATION = 0.7;
// Relay remains on the recorded baseline until phase 2. Direct is promoted to
// its product target as part of phase 1.
const BASELINE_UTILIZATION_FLOOR = 0.1;
const PNG_MAGIC = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

interface FileFixture {
  name: string;
  sizeBytes: number;
  sha256: string;
}

interface ProductSample {
  kind: string;
  elapsedMs: number;
  mibPerSec: number;
  productMs: number | null;
  firstByteMs: number | null;
  transferMs: number;
  chunkCount: number;
}

interface UtilizationSample {
  label: string;
  sizeMiB: number;
  clientRttMs: number;
  daemonRttMs: number;
  tcp: TcpTransferSample;
  product: ProductSample;
  utilization: number;
  line: string;
}

function requireWasmArtifacts(openRoot: string): void {
  const host = tryLocateHost(openRoot);
  const component = tryLocateDaemonComponent(openRoot);
  if (!host || !component) {
    throw new BlockedError(
      `wasm artifacts missing: host=${host ?? "no"} component=${component ?? "no"}`,
    );
  }
}

function neteffMeta(input: {
  id: string;
  title: string;
  oracle: string;
  catches: string[];
  relay?: boolean;
}) {
  return {
    id: input.id,
    title: input.title,
    oracle: input.oracle,
    catches: input.catches,
    tags: input.relay
      ? ["network-risk-v2", "multichannel", "neteff", "performance", "connectivity", "wasm-guest", "relay"]
      : ["network-risk-v2", "multichannel", "neteff", "performance", "connectivity", "wasm-guest"],
    llm: { default: "none" as const },
    expectedDurationMs: input.id.endsWith("bulk-high-rtt") ? 65_000 : 20_000,
    timeoutMs: 90_000,
    resources: {
      environments: 1,
      cpu: 2,
      memoryMb: 1024,
      io: 1,
      browser: 0,
      // TCP and product samples are sequential; unrelated jobs would bias their ratio.
      pool: "exclusive" as const,
    },
    surfaces: input.relay
      ? ["daemon", "relay", "workbench-client", "tcp-control"]
      : ["daemon", "workbench-client", "tcp-control"],
    productInterfaces: ["@genehub/workbench/client", "genet-cli"],
    requiredArtifacts: ["genehub-host-local", "genehub_guest.wasm"],
    retention: true,
  };
}

/** PNG magic + random body: exact image-sized payload through the real preview path. */
function seedImage(t: CaseContext, name: string, sizeBytes: number): FileFixture {
  const payload = Buffer.concat([PNG_MAGIC, randomBytes(sizeBytes - PNG_MAGIC.length)]);
  writeFileSync(path.join(t.env.workspace, name), payload);
  return {
    name,
    sizeBytes,
    sha256: createHash("sha256").update(payload).digest("hex"),
  };
}

class PreviewProbe {
  private readonly errors: string[] = [];
  summary(): string { return this.errors.join("; "); }
  private readonly durationsMs: number[] = [];
  readonly onDiagnostic = (event: ClientDiagnosticEvent): void => {
    if (event.kind === "error" || event.detail.phase === "carrier-lost" || event.detail.state === "reconnecting") {
      const d = event.detail;
      this.errors.push(JSON.stringify({ kind: event.kind, phase: d.phase, state: d.state,
        name: d.name, message: d.message, reason: d.reason, closeReason: d.closeReason }));
      if (this.errors.length > 12) this.errors.shift();
    }
    if (
      event.kind === "operation" &&
      event.detail.operation === "asset.preview" &&
      event.detail.phase === "finish"
    ) {
      this.durationsMs.push(Number(event.detail.durationMs));
    }
  };
  latestMs(): number | null {
    return this.durationsMs.at(-1) ?? null;
  }
}

async function measurePreview(
  t: CaseContext,
  input: {
    client: ProductClient;
    opened: Opened;
    file: FileFixture;
    probe: PreviewProbe;
  },
): Promise<ProductSample> {
  const began = performance.now();
  const body = await fetchPreview(input.client,
    input.opened.workspaceId,
    `${input.opened.rootHandle}/${input.file.name}`,
  );
  const elapsedMs = performance.now() - began;
  const sha256 = createHash("sha256").update(body.bytes).digest("hex");
  t.assertions.assert(
    body.bytes.byteLength === input.file.sizeBytes,
    `preview size ${body.bytes.byteLength} != ${input.file.sizeBytes}`,
  );
  t.assertions.assert(
    sha256 === input.file.sha256,
    `preview sha256 ${sha256} != source ${input.file.sha256}`,
  );
  const productMs = input.probe.latestMs();
  if (productMs !== null) {
    t.assertions.assert(
      Math.abs(productMs - elapsedMs) <= 250,
      `product diagnostic ${productMs}ms differs from observer ${elapsedMs.toFixed(0)}ms`,
    );
  }
  return {
    kind: body.metadata.kind,
    elapsedMs,
    mibPerSec: body.bytes.byteLength / MIB / (elapsedMs / 1000),
    productMs,
    firstByteMs: body.transfer.firstByteMs,
    transferMs: body.transfer.transferMs,
    chunkCount: body.transfer.chunkCount,
  };
}

function seedTypedPreview(t: CaseContext, kind: "markdown" | "video", sizeBytes: number): FileFixture {
  const name = kind === "markdown" ? "neteff-kind-document.md" : "neteff-kind-movie.mp4";
  const markdownLine = "# Benchmark document\nA paragraph of UTF-8 text.\n";
  const payload = kind === "markdown"
    ? Buffer.from(markdownLine.repeat(Math.ceil(sizeBytes / markdownLine.length)).slice(0, sizeBytes))
    : Buffer.concat([
      Buffer.from([0, 0, 0, 24, 0x66, 0x74, 0x79, 0x70, 0x69, 0x73, 0x6f, 0x6d]),
      randomBytes(sizeBytes - 12),
    ]);
  writeFileSync(path.join(t.env.workspace, name), payload);
  return { name, sizeBytes: payload.byteLength, sha256: createHash("sha256").update(payload).digest("hex") };
}

function expectedTcpElapsedMs(sizeBytes: number, profile: NetworkLinkProfile): number {
  const serializationMs = (sizeBytes * 8) / (profile.bandwidthMbps * 1_000);
  return profile.rttMs + serializationMs;
}

function assertTcpControl(
  t: CaseContext,
  input: {
    label: string;
    sizeBytes: number;
    profile: NetworkLinkProfile;
    sample: TcpTransferSample;
    stats: ShapedTcpProxyStats[];
  },
): void {
  const expectedMs = expectedTcpElapsedMs(input.sizeBytes, input.profile);
  const lowerMs = expectedMs * 0.7;
  const upperMs = expectedMs * 1.8 + 100;
  t.assertions.assert(
    input.sample.elapsedMs >= lowerMs && input.sample.elapsedMs <= upperMs,
    `${input.label}: raw TCP ${input.sample.elapsedMs.toFixed(0)}ms is outside calibrated link range ${lowerMs.toFixed(0)}-${upperMs.toFixed(0)}ms (model ${expectedMs.toFixed(0)}ms)`,
  );
  for (const [index, stats] of input.stats.entries()) {
    t.assertions.assert(
      stats.targetToClientBytes >= input.sizeBytes,
      `${input.label}: TCP link ${index} carried only ${stats.targetToClientBytes} response bytes`,
    );
    t.assertions.assert(
      stats.peakQueuedBytes <= 64 * MIB,
      `${input.label}: TCP link ${index} exceeded its bounded queue`,
    );
  }
}

function recordUtilization(
  t: CaseContext,
  input: {
    label: string;
    file: FileFixture;
    clientRttMs: number;
    daemonRttMs: number;
    tcp: TcpTransferSample;
    product: ProductSample;
    productLinkStats: ShapedTcpProxyStats[];
    target: number;
  },
): UtilizationSample {
  const utilization = input.product.mibPerSec / input.tcp.mibPerSec;
  t.assertions.assert(
    utilization >= BASELINE_UTILIZATION_FLOOR,
    `${input.label}: GeneHub uses only ${(utilization * 100).toFixed(1)}% of same-link TCP, below the ${(BASELINE_UTILIZATION_FLOOR * 100).toFixed(0)}% regression floor`,
  );
  t.assertions.assert(
    utilization <= 1.25,
    `${input.label}: GeneHub/TCP utilization ${(utilization * 100).toFixed(1)}% is implausibly above 125%`,
  );
  for (const [index, stats] of input.productLinkStats.entries()) {
    t.assertions.assert(
      stats.targetToClientBytes + stats.clientToTargetBytes >= input.file.sizeBytes,
      `${input.label}: product link ${index} did not carry the preview payload`,
    );
  }
  const gapPp = (utilization - input.target) * 100;
  const line =
    `${input.label} size=${(input.file.sizeBytes / MIB).toFixed(0)}MiB` +
    ` tcpMs=${input.tcp.elapsedMs.toFixed(0)} tcpMiBps=${input.tcp.mibPerSec.toFixed(2)}` +
    ` genehubMs=${input.product.elapsedMs.toFixed(0)} genehubMiBps=${input.product.mibPerSec.toFixed(2)}` +
    ` bandwidthUtilization=${(utilization * 100).toFixed(1)}%` +
    ` target=${(input.target * 100).toFixed(0)}% gap=${gapPp.toFixed(1)}pp` +
    ` productMs=${input.product.productMs ?? "-"} firstByteMs=${input.product.firstByteMs} transferMs=${input.product.transferMs}`;
  return {
    label: input.label,
    sizeMiB: input.file.sizeBytes / MIB,
    clientRttMs: input.clientRttMs,
    daemonRttMs: input.daemonRttMs,
    tcp: input.tcp,
    product: input.product,
    utilization,
    line,
  };
}

function headline(label: string, samples: UtilizationSample[], target: number): string {
  const ladder = samples
    .map(
      (sample) =>
        `${sample.clientRttMs}+${sample.daemonRttMs}ms=${(sample.utilization * 100).toFixed(1)}%` +
        `（${(sample.product.elapsedMs / 1000).toFixed(1)}s vs TCP ${(sample.tcp.elapsedMs / 1000).toFixed(1)}s）`,
    )
    .join("；");
  const met = samples.every((sample) => sample.utilization >= target);
  return (
    `核心指标（同链路原始 TCP 带宽利用率；优化目标≥${(target * 100).toFixed(0)}%且不随 RTT 下滑）：` +
    `${ladder}。目标状态=${met ? "达到" : "未达到"}；` +
    `${label} 测量范围为本轮文件大小、链路参数与运行环境。`
  );
}

function percentile(samples: number[], fraction: number): number {
  const ordered = [...samples].sort((a, b) => a - b);
  return ordered[Math.ceil(ordered.length * fraction) - 1]!;
}

function linuxCpuTicks(pid: number): number | null {
  if (process.platform !== "linux" || !Number.isSafeInteger(pid) || pid <= 0) return null;
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
    const fields = stat.slice(stat.lastIndexOf(")") + 2).trim().split(/\s+/);
    const ticks = Number(fields[11]) + Number(fields[12]);
    return Number.isSafeInteger(ticks) ? ticks : null;
  } catch {
    return null;
  }
}

async function measureRepeatedRpc(
  t: CaseContext,
  client: ProductClient,
  count: number,
  spacingMs: number,
): Promise<number[]> {
  const pending: Array<Promise<number>> = [];
  for (let index = 0; index < count; index += 1) {
    const began = performance.now();
    pending.push(client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list").then((reply) => {
      t.assertions.assert(Array.isArray(reply), `workspace roster ${index} missing`);
      return performance.now() - began;
    }));
    await new Promise<void>((resolve) => setTimeout(resolve, spacingMs));
  }
  return Promise.all(pending);
}

async function connectLinkedDaemon(
  opened: Opened,
  proxy: { urlFor(url: string): string },
  name: string,
  probe: PreviewProbe,
): Promise<ProductClient> {
  const current = daemonEndpoint(opened.daemon);
  return connectProductClient({
    ...current,
    url: proxy.urlFor(current.url),
    name,
    onDiagnostic: probe.onDiagnostic,
    redial: async () => {
      const next = daemonEndpoint(opened.daemon);
      return { ...next, url: proxy.urlFor(next.url) };
    },
  }).catch((error: unknown) => { throw new Error(`${error instanceof Error ? error.message : String(error)}; ${name}; ${probe.summary()}`); });
}

async function measureRawOneLeg(
  t: CaseContext,
  server: TcpPayloadServer,
  profile: NetworkLinkProfile,
  label: string,
): Promise<TcpTransferSample> {
  const link = await startShapedTcpProxy({ targetUrl: server.url, profile });
  try {
    const sample = await measureTcpTransfer({
      url: link.urlFor(server.url),
      expectedBytes: server.sizeBytes,
      expectedSha256: server.sha256,
    });
    assertTcpControl(t, {
      label,
      sizeBytes: server.sizeBytes,
      profile,
      sample,
      stats: [link.stats()],
    });
    return sample;
  } finally {
    await link.stop();
  }
}

async function measureRawTwoLegs(
  t: CaseContext,
  server: TcpPayloadServer,
  input: { client: NetworkLinkProfile; daemon: NetworkLinkProfile; label: string },
): Promise<TcpTransferSample> {
  const daemonLink = await startShapedTcpProxy({ targetUrl: server.url, profile: input.daemon });
  const daemonUrl = daemonLink.urlFor(server.url);
  const clientLink = await startShapedTcpProxy({ targetUrl: daemonUrl, profile: input.client });
  try {
    const sample = await measureTcpTransfer({
      url: clientLink.urlFor(daemonUrl),
      expectedBytes: server.sizeBytes,
      expectedSha256: server.sha256,
    });
    assertTcpControl(t, {
      label: input.label,
      sizeBytes: server.sizeBytes,
      profile: {
        rttMs: input.client.rttMs + input.daemon.rttMs,
        bandwidthMbps: Math.min(input.client.bandwidthMbps, input.daemon.bandwidthMbps),
      },
      sample,
      stats: [clientLink.stats(), daemonLink.stats()],
    });
    return sample;
  } finally {
    await clientLink.stop();
    await daemonLink.stop();
  }
}

defineSpecialty(
  neteffMeta({
    id: "specialty.neteff.preview-kind-comparison",
    title: "Equal-size image, Markdown and video Preview transfer comparison",
    oracle: "one established product connection transfers three 8 MiB files twice with exact SHA checks; type and network timings show whether the shared Preview path has type-specific transfer cost",
    catches: [
      "file kind is mistaken for a separate transport pipeline",
      "a transfer result is confused with browser decode or video playback time",
    ],
  }),
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const probe = new PreviewProbe();
    const image = seedImage(t, "neteff-kind-picture.png", 8 * MIB);
    const markdown = seedTypedPreview(t, "markdown", 8 * MIB);
    const video = seedTypedPreview(t, "video", 8 * MIB);
    const rawServer = await startTcpPayloadServer(8 * MIB);
    const lines: string[] = [];
    let client: ProductClient | null = null;
    try {
      client = await connectLinkedDaemon(opened, { urlFor: (url) => url }, "preview-kind-comparison", probe);
      const tcp = await measureTcpTransfer({
        url: rawServer.url,
        expectedBytes: rawServer.sizeBytes,
        expectedSha256: rawServer.sha256,
      });
      lines.push(`rawTcpMs=${tcp.elapsedMs.toFixed(0)}`);
      for (let repeat = 1; repeat <= 2; repeat++) {
        for (const [kind, file] of [["image", image], ["markdown", markdown], ["video", video]] as const) {
          const sample = await measurePreview(t, { client, opened, file, probe });
          t.assertions.assert(sample.kind === kind, `${file.name}: kind ${sample.kind} != ${kind}`);
          lines.push(
            `kind=${kind} repeat=${repeat} sizeBytes=${file.sizeBytes}` +
            ` productMs=${sample.elapsedMs.toFixed(0)}` +
            ` firstByteMs=${sample.firstByteMs?.toFixed(0) ?? "unknown"}` +
            ` bodyMs=${sample.transferMs.toFixed(0)} chunks=${sample.chunkCount}`,
          );
        }
      }
    } finally {
      client?.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      await rawServer.stop();
    }
    t.note(`8 MiB transport comparison (synthetic image/video headers; no browser decoding or playback)\n${lines.join("\n")}`);
  },
);

defineSpecialty(
  neteffMeta({
    id: "specialty.neteff.preview-size-ladder",
    title: "Preview first-byte and body costs across file sizes",
    oracle: "one established real product connection previews exact 1, 8 and 32 MiB files twice; first-byte, body, CPU and independent unshaped TCP times expose fixed versus size-dependent costs",
    catches: [
      "a full-file scan is hidden inside first-byte latency",
      "per-byte processing is mistaken for connection setup",
      "a one-off host load spike is mistaken for a stable throughput limit",
    ],
  }),
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    t.env.env.GENEHUB_LOCAL_LOG = "warn,genet_daemon::dataplane::preview=debug";
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const probe = new PreviewProbe();
    const daemonPid = daemonEndpoint(opened.daemon).localServerProof.pid;
    const lines: string[] = [];
    let client: ProductClient | null = null;
    try {
      client = await connectLinkedDaemon(opened, { urlFor: (url) => url }, "preview-size-ladder", probe);
      for (const sizeMiB of [1, 8, 32]) {
        const file = seedImage(t, `neteff-ladder-${sizeMiB}m.png`, sizeMiB * MIB);
        const rawServer = await startTcpPayloadServer(file.sizeBytes);
        try {
          const tcp = await measureTcpTransfer({
            url: rawServer.url,
            expectedBytes: rawServer.sizeBytes,
            expectedSha256: rawServer.sha256,
          });
          for (let repeat = 1; repeat <= 2; repeat++) {
            const daemonBefore = linuxCpuTicks(daemonPid);
            const clientBefore = process.cpuUsage();
            const loopBefore = performance.eventLoopUtilization();
            const product = await measurePreview(t, { client, opened, file, probe });
            const daemonAfter = linuxCpuTicks(daemonPid);
            const clientCpu = process.cpuUsage(clientBefore);
            const loop = performance.eventLoopUtilization(loopBefore);
            lines.push(
              `size=${sizeMiB}MiB repeat=${repeat}` +
              ` tcpMs=${tcp.elapsedMs.toFixed(0)}` +
              ` productMs=${product.elapsedMs.toFixed(0)}` +
              ` firstByteMs=${product.firstByteMs?.toFixed(0) ?? "unknown"}` +
              ` bodyMs=${product.transferMs.toFixed(0)}` +
              ` chunks=${product.chunkCount}` +
              ` daemonCpuTicks=${daemonBefore === null || daemonAfter === null ? "unknown" : daemonAfter - daemonBefore}` +
              ` clientCpuMs=${((clientCpu.user + clientCpu.system) / 1000).toFixed(0)}` +
              ` clientLoopBusy=${(loop.utilization * 100).toFixed(0)}%`,
            );
          }
        } finally {
          await rawServer.stop();
        }
      }
      // The browser may finish consuming the body before the daemon has
      // written its final per-request summary. Observe all six before stop.
      await t.tools.waitUntil(() => {
        try {
          return readFileSync(path.join(t.env.data, "logs", "daemon.log"), "utf8")
            .split("\n").filter((line) => line.includes("preview_stage_timing")).length >= 6;
        } catch { return false; }
      }, 5_000);
    } finally {
      client?.close();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
    let previewStages: string[] = [];
    try {
      previewStages = readFileSync(path.join(t.env.data, "logs", "daemon.log"), "utf8")
        .split("\n")
        .filter((line) => line.includes("preview_stage_timing"));
    } catch { /* The product timings above remain valid without a local log. */ }
    t.assertions.assert(previewStages.length >= 6 && previewStages.every((line) =>
      ["request_id=", "transport=", "source_mode=", "worker_wait_us=",
        "write_budget_us=", "write_enqueue_us=",
        "write_completion_us=", "write_actor_queue_us=", "write_actor_send_us=", "write_wake_us=",
        "write_frames="].every((field) => line.includes(field))),
    "real preview transfers did not emit complete stage diagnostics");
    t.note(`preview size ladder (real Wasm-backed product, unshaped loopback)\n${lines.join("\n")}\npreview stage log lines=${previewStages.length}\n${previewStages.join("\n")}`);
  },
);

defineSpecialty(
  neteffMeta({
    id: "specialty.neteff.interactive-under-bulk-and-high-bdp",
    title: "Interactive requests remain responsive beside bulk transfer on high-delay, high-capacity links",
    oracle:
      "real Wasm-backed preview bytes match an independent SHA-256 source; repeated public workspace requests complete on the same shaped carrier while 32 MiB is in flight; useful throughput is compared with an independent same-shaper TCP control",
    catches: [
      "small requests starve behind finite Preview traffic",
      "application receive credit caps throughput below the shaped link capacity",
      "a bulk response is truncated or silently bypasses the shaped carrier",
      "a per-record timer artifact is mistaken for a high-bandwidth product ceiling",
    ],
  }),
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    const file = seedImage(t, "neteff-interactive-32m.png", 32 * MIB);
    const rawServer = await startTcpPayloadServer(file.sizeBytes);
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const lines: string[] = [];
    try {
      const endpoint = daemonEndpoint(opened.daemon);
      // A real loopback control exposes scheduling/timer artifacts in the
      // JavaScript shaper at rates where a 16 KiB record takes <1 ms on wire.
      {
        const tcp = await measureTcpTransfer({
          url: rawServer.url,
          expectedBytes: rawServer.sizeBytes,
          expectedSha256: rawServer.sha256,
        });
        const probe = new PreviewProbe();
        const client = await connectLinkedDaemon(opened, { urlFor: (url) => url }, "unshaped-loopback", probe);
        try {
          const idle = await measureRepeatedRpc(t, client, 30, 0);
          const daemonTicksBefore = linuxCpuTicks(endpoint.localServerProof.pid);
          const clientCpuBefore = process.cpuUsage();
          const loopBefore = performance.eventLoopUtilization();
          const preview = measurePreview(t, { client, opened, file, probe });
          const busy = await measureRepeatedRpc(t, client, 30, 0);
          const product = await preview;
          const loop = performance.eventLoopUtilization(loopBefore);
          const clientCpu = process.cpuUsage(clientCpuBefore);
          const daemonTicksAfter = linuxCpuTicks(endpoint.localServerProof.pid);
          lines.push(
            `unshaped loopback size=32MiB tcpMs=${tcp.elapsedMs.toFixed(0)}` +
            ` tcpMiBps=${tcp.mibPerSec.toFixed(2)} genehubMs=${product.elapsedMs.toFixed(0)}` +
            ` genehubMiBps=${product.mibPerSec.toFixed(2)}` +
            ` firstByteMs=${product.firstByteMs?.toFixed(0) ?? "unknown"}` +
            ` transferMs=${product.transferMs.toFixed(0)}` +
            ` chunks=${product.chunkCount}` +
            ` idleP95=${percentile(idle, 0.95).toFixed(0)}ms` +
            ` busyP95=${percentile(busy, 0.95).toFixed(0)}ms` +
            ` daemonCpuTicks=${daemonTicksBefore === null || daemonTicksAfter === null ? "unknown" : daemonTicksAfter - daemonTicksBefore}` +
            ` clientCpuMs=${((clientCpu.user + clientCpu.system) / 1000).toFixed(0)}` +
            ` clientLoopBusy=${(loop.utilization * 100).toFixed(0)}%`,
          );
        } finally {
          client.close();
        }
      }
      for (const profile of [
        { rttMs: 200, bandwidthMbps: 100 },
        { rttMs: 200, bandwidthMbps: 300 },
        { rttMs: 200, bandwidthMbps: 1000 },
        { rttMs: 0, bandwidthMbps: 1000 },
      ]) {
        const { bandwidthMbps, rttMs } = profile;
        const tcp = await measureRawOneLeg(t, rawServer, profile, `high-bdp tcp ${bandwidthMbps}Mbps`);
        const productLink = await startShapedTcpProxy({ targetUrl: endpoint.url, profile });
        const probe = new PreviewProbe();
        let client: ProductClient | null = null;
        try {
          client = await connectLinkedDaemon(opened, productLink, `high-bdp-${bandwidthMbps}`, probe);
          const idle = await measureRepeatedRpc(t, client, 60, 20);
          productLink.resetStats();
          let previewFinished = false;
          const preview = measurePreview(t, { client, opened, file, probe }).then((result) => {
            previewFinished = true;
            return result;
          });
          void preview.catch(() => {});
          await t.tools.waitUntil(() => productLink.stats().targetToClientBytes >= 64 * 1024, 10000);
          t.assertions.assert(!previewFinished, `${bandwidthMbps}Mbps bulk ended before interactive probe`);
          const busy = await measureRepeatedRpc(t, client, 60, 20);
          const product = await preview;
          const sample = recordUtilization(t, {
            label: `high-bdp rtt=${rttMs}ms bandwidth=${bandwidthMbps}Mbps`,
            file,
            clientRttMs: rttMs,
            daemonRttMs: 0,
            tcp,
            product,
            productLinkStats: [productLink.stats()],
            target: 0.8,
          });
          lines.push(
            `${sample.line} idleP50=${percentile(idle, 0.5).toFixed(0)}ms` +
            ` idleP95=${percentile(idle, 0.95).toFixed(0)}ms` +
            ` busyP50=${percentile(busy, 0.5).toFixed(0)}ms` +
            ` busyP95=${percentile(busy, 0.95).toFixed(0)}ms` +
            ` busyP99=${percentile(busy, 0.99).toFixed(0)}ms`,
          );
        } finally {
          client?.close();
          await productLink.stop();
        }
      }
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      await rawServer.stop();
    }
    t.note(`high-bdp interactive and bulk (same-host shaper, not kernel TCP WAN)\n${lines.join("\n")}`);
  },
);

defineSpecialty(
  neteffMeta({
    id: "specialty.neteff.preview-direct-bandwidth-utilization",
    title: "Preview bandwidth utilization against a same-link raw TCP control",
    oracle:
      "each real-WASM preview is byte-identical, its shaped byte path is proven, and its useful goodput is divided by a calibrated raw-TCP transfer under the same RTT and bandwidth",
    catches: [
      "application credit feedback makes utilization collapse as RTT grows",
      "network injector falls off the real product or TCP control path",
      "preview bytes are truncated or corrupted under shaping",
      "transport throughput regresses below the recorded independent baseline floor",
    ],
  }),
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    const file = seedImage(t, "neteff-direct-8m.png", 8 * MIB);
    const rawServer = await startTcpPayloadServer(file.sizeBytes);
    t.env.env.GENEHUB_LOCAL_LOG = "warn,genet_daemon::dataplane::preview=debug";
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const samples: UtilizationSample[] = [];
    let busyRpcMs: number | null = null;
    try {
      const endpoint = daemonEndpoint(opened.daemon);
      // Fixed paired samples, not retries: every transfer must be exact and
      // every raw control must independently pass the existing calibration.
      for (const rttMs of [0, 100, 200].flatMap(rtt => [rtt, rtt, rtt])) {
        const profile = { rttMs, bandwidthMbps: LINK_BANDWIDTH_MBPS };
        const tcp = await measureRawOneLeg(t, rawServer, profile, `direct tcp rtt=${rttMs}ms`);
        const productLink = await startShapedTcpProxy({ targetUrl: endpoint.url, profile });
        const probe = new PreviewProbe();
        let client: ProductClient | null = null;
        try {
          client = await connectLinkedDaemon(opened, productLink, `neteff-direct-${rttMs}ms`, probe);
          productLink.resetStats();
          let previewFinished = false;
          const preview = measurePreview(t, { client, opened, file, probe }).then(result => { previewFinished = true; return result; });
          void preview.catch(() => {});
          if (rttMs === 200) {
            await t.tools.waitUntil(() => productLink.stats().targetToClientBytes >= 64 * 1024, 10000);
            t.assertions.assert(!previewFinished, "bulk preview completed before the fairness probe");
            const rpcBegan = performance.now();
            const workspaces = await client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
            busyRpcMs = performance.now() - rpcBegan;
            t.assertions.assert(
              Array.isArray(workspaces),
              `workspace.list during Preview returned ${typeof workspaces}`,
            );
            t.assertions.assert(
              busyRpcMs <= 1_500,
              `small RPC waited ${busyRpcMs.toFixed(0)}ms behind a bulk Preview`,
            );
          }
          const product = await preview;
          const pathLog = readFileSync(path.join(t.env.data, "logs", "daemon.log"), "utf8").split("\n");
          const stage = pathLog.filter(line => line.includes('event="preview_stage_timing"')).at(-1) ?? "";
          t.note(JSON.stringify({rttMs, sample:samples.length%3+1, stages:Object.fromEntries(
            ["scan_us","scan_read_us","scan_hash_us","send_us","write_actor_send_us"].map(key =>
              [key,Number(new RegExp(`${key}=(\\d+)`).exec(stage)?.[1]??-1)]))}));
          samples.push(
            recordUtilization(t, {
              label: `direct rtt=${rttMs}ms sample=${samples.length%3+1}`,
              file,
              clientRttMs: rttMs,
              daemonRttMs: 0,
              tcp,
              product,
              productLinkStats: [productLink.stats()],
              target: DIRECT_TARGET_UTILIZATION,
            }),
          );
        } finally {
          client?.close();
          await productLink.stop();
        }
      }
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      await rawServer.stop();
    }
    t.note(
      `neteff preview-direct-bandwidth-utilization (daemon=wasm guest, link=${LINK_BANDWIDTH_MBPS}Mbps)\n` +
        `${headline("直连", samples, DIRECT_TARGET_UTILIZATION)}\n` +
        `fairness rpcDuring8MiBAt200ms=${busyRpcMs?.toFixed(0) ?? "-"}ms target<=1500ms\n` +
        JSON.stringify(samples.map(s => ({rtt:s.clientRttMs,tcpMs:Math.round(s.tcp.elapsedMs),productMs:Math.round(s.product.elapsedMs),utilization:+s.utilization.toFixed(4)}))),
    );
    for (const sample of samples) {
      t.assertions.assert(
        sample.utilization >= DIRECT_TARGET_UTILIZATION,
        `${sample.label}: ${(sample.utilization * 100).toFixed(1)}% of same-link TCP is below the phase-1 ${(DIRECT_TARGET_UTILIZATION * 100).toFixed(0)}% target`,
      );
    }

  },
);

for (const startup of ["warm", "cold-small", "cold-bulk", "cold-abrupt"] as const) {
const coldStart = startup !== "warm";
const coldSmall = startup === "cold-small";
const coldBulk = startup === "cold-bulk" || startup === "cold-abrupt";
defineSpecialty(
  neteffMeta({
    id: coldStart ? (coldSmall ? "specialty.neteff.review-relay-cold-high-rtt" : (startup === "cold-abrupt" ? "specialty.neteff.relay-abrupt-close-bulk-high-rtt" : "specialty.neteff.relay-cold-bulk-high-rtt")) : "specialty.neteff.preview-relay-leg-utilization",
    title: "Preview bandwidth utilization across independently shaped relay legs",
    oracle:
      "a real rendezvous relay carries exact preview bytes through independently shaped client and daemon legs, compared with a raw two-leg TCP splice using the same profiles",
    catches: [
      "client and daemon relay legs remain one end-to-end credit feedback loop",
      "latency on one relay leg is silently omitted",
      "relay path is bypassed by a direct daemon connection",
      "relay utilization changes materially when the same RTT moves between legs",
    ],
    relay: true,
  }),
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    const file = seedImage(t, "neteff-relay.png", (coldBulk ? 24 : 4) * MIB);
    const rawServer = await startTcpPayloadServer(file.sizeBytes);
    const relay = await startRelay({ openRoot: t.openRoot });
    const zeroProfile = { rttMs: 0, bandwidthMbps: LINK_BANDWIDTH_MBPS };
    const daemonLink = await startShapedTcpProxy({ targetUrl: relay.origin, profile: zeroProfile });
    const clientLink = await startShapedTcpProxy({ targetUrl: relay.origin, profile: zeroProfile });
    t.env.env.GENEHUB_LOCAL_LOG = "warn,genet_daemon::dataplane::preview=debug";
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const samples: UtilizationSample[] = [];
    let busyRpcMs: number | null = null;
    try {
      const attached = await configureRelay(opened.client, { relayUrl: daemonLink.urlFor(relay.origin), joinToken: relay.joinToken });
      t.assertions.assert(
        typeof attached.online === "boolean" && typeof attached.rendezvousUrl === "string",
        `device.remote did not publish online state`,
      );
      if (typeof attached.online !== "boolean") {
        throw new Error(`device.remote did not publish online state`);
      }
      const rendezvous = attached.rendezvousUrl;
      if (typeof rendezvous !== "string") {
        throw new Error("device.remote omitted its rendezvous URL");
      }
      await t.tools.waitUntil(async () => {
        const devices = await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");
        return Array.isArray(devices?.devices) && devices.remote.online === true;
      }, 20_000);

      const invite = await act(opened.client, "device.invite", null);
      t.assertions.assert((Boolean(invite?.expiresAt)), `device.invite returned ${(invite ? 'present' : 'missing')}`);
      if (!(Boolean(invite?.expiresAt))) {
        throw new Error(`device.invite returned ${(invite ? 'present' : 'missing')}`);
      }
      const code = invite.code;
      const split = code.indexOf(".");
      t.assertions.assert(split > 0, "device invite is not inviteId.secret");
      const routedRendezvous = clientLink.urlFor(rendezvous);
      const pairing = await connectProductClient({
        url: routedRendezvous,
        inviteCredential: { inviteId: code.slice(0, split), secret: code.slice(split + 1) },
        name: "neteff-pairing",
      });
      let credential: { deviceId: string; secret: string };
      try {
        const claimed = await act(pairing, "device.claim", { code: code.slice(0, split), deviceName: "neteff-remote" });
        t.assertions.assert((Boolean(claimed?.deviceId)), `device.claim returned ${(claimed ? 'present' : 'missing')}`);
        if (!(Boolean(claimed?.deviceId))) {
          throw new Error(`device.claim returned ${(claimed ? 'present' : 'missing')}`);
        }
        credential = claimed;
      } finally {
        pairing.close();
      }

      const points = coldStart ? Array.from({length: coldBulk ? 9 : 3}, () => ({ clientRttMs: 100, daemonRttMs: 100 })) : [
        { clientRttMs: 0, daemonRttMs: 0 },
        { clientRttMs: 100, daemonRttMs: 0 },
        { clientRttMs: 50, daemonRttMs: 50 },
        { clientRttMs: 0, daemonRttMs: 100 },
        { clientRttMs: 100, daemonRttMs: 100 },
      ].flatMap(point => [point, point, point]);
      for (const point of points) {
        const clientProfile = {
          rttMs: point.clientRttMs,
          bandwidthMbps: LINK_BANDWIDTH_MBPS,
        };
        const daemonProfile = {
          rttMs: point.daemonRttMs,
          bandwidthMbps: LINK_BANDWIDTH_MBPS,
        };
        const label = `relay rtt=${point.clientRttMs}+${point.daemonRttMs}ms${coldStart?"":` sample=${samples.length%3+1}`}`;
        const tcp = await measureRawTwoLegs(t, rawServer, {
          client: clientProfile,
          daemon: daemonProfile,
          label: `${label} tcp`,
        });
        daemonLink.setProfile(daemonProfile);
        clientLink.setProfile(clientProfile);
        daemonLink.resetStats();
        clientLink.resetStats();
        const probe = new PreviewProbe();
        const logPath = path.join(t.env.data, "logs", "daemon.log");
        const client = await connectProductClient({
          url: routedRendezvous,
          credential,
          name: `neteff-relay-${point.clientRttMs}-${point.daemonRttMs}`,
          onDiagnostic: probe.onDiagnostic,
          redial: async () => ({ url: routedRendezvous, credential }),
        }).catch((error: unknown) => { throw new Error(`${error instanceof Error ? error.message : String(error)}; ${label}; ${probe.summary()}`); });
        try {
          if (!coldStart) {
            // Sustained utilization is measured after a same-profile transfer,
            // not after samples from a different RTT or expired idle state.
            await measurePreview(t, {client, opened, file, probe});
          }
          const timingsBefore = readFileSync(logPath, "utf8").split("\n").filter(line => line.includes("preview_stage_timing")).length;
          const throttleCount = () => {
            try { return Number(/nr_throttled (\d+)/.exec(readFileSync("/sys/fs/cgroup/cpu/cpu.stat", "utf8"))?.[1] ?? 0); }
            catch { return 0; }
          };
          const throttledBefore = throttleCount();
          const progress: number[][] = [];
          const traceStarted = performance.now();
          let traceTick = traceStarted, maxTickGapMs = 0;
          const trace = coldBulk ? setInterval(() => {
            const now = performance.now();
            maxTickGapMs = Math.max(maxTickGapMs, now - traceTick); traceTick = now;
            if (progress.length < 150) progress.push([Math.round(now - traceStarted),
              Math.round(daemonLink.stats().clientToTargetBytes / 1024), Math.round(clientLink.stats().targetToClientBytes / 1024)]);
          }, 100) : undefined;
          let previewFinished = false;
          const preview = measurePreview(t, { client, opened, file, probe }).then(result => { previewFinished = true; return result; }).finally(() => {
            if (trace) {
              clearInterval(trace);
              if (performance.now() - traceStarted > 2800) t.note(`slow trace ${samples.length + 1} [ms,sentKiB,arrivedKiB]: ${JSON.stringify(progress.filter((row, i) => i > 4 && row[1]! - progress[i-1]![1]! < 800))}; maxTickGapMs=${maxTickGapMs.toFixed(1)}`);
            }
          });
          void preview.catch(() => {});
          if (point.clientRttMs === 100 && point.daemonRttMs === 100) {
            await t.tools.waitUntil(() => clientLink.stats().targetToClientBytes >= 64 * 1024, 10000);
            t.assertions.assert(!previewFinished, "relayed bulk preview completed before the fairness probe");
            const rpcBegan = performance.now();
            const workspaces = await client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
            busyRpcMs = performance.now() - rpcBegan;
            t.assertions.assert(
              Array.isArray(workspaces),
              `workspace.list during relayed Preview returned ${typeof workspaces}`,
            );
            t.assertions.assert(
              busyRpcMs <= 1_500,
              `relayed small RPC waited ${busyRpcMs.toFixed(0)}ms behind bulk Preview`,
            );
          }
          const product = await preview;
          if (coldStart) t.note(`sample${samples.length + 1}: tcp=${tcp.elapsedMs.toFixed(0)} product=${product.elapsedMs.toFixed(0)} first=${product.firstByteMs} body=${product.transferMs} rpc=${busyRpcMs?.toFixed(0)} throttledPeriods=${throttleCount() - throttledBefore}`);
          // The receiver finishing precedes the final ACK reaching the sender.
          // Keep that stream alive long enough to record its completed stages.
          if (startup !== "cold-abrupt") await t.tools.waitUntil(() => readFileSync(logPath, "utf8").split("\n").filter(line => line.includes("preview_stage_timing")).length > timingsBefore, 3000);
          if (product.elapsedMs > 2800) {
            const line = readFileSync(logPath, "utf8").replace(/\u001b\[[0-9;]*m/g, "").split("\n").filter(line => line.includes("preview_stage_timing")).at(-1) ?? "";
            const keys = ["scan_us", "send_us", "write_completion_us", "write_actor_send_us", "write_wake_us", "finish_us"];
            t.note(`slow stages ${samples.length + 1}: ${JSON.stringify(Object.fromEntries(keys.map(key => [key, Number(new RegExp(`${key}=(\\d+)`).exec(line)?.[1] ?? -1)])))}`);
          }
          samples.push(
            recordUtilization(t, {
              label,
              file,
              clientRttMs: point.clientRttMs,
              daemonRttMs: point.daemonRttMs,
              tcp,
              product,
              productLinkStats: [clientLink.stats(), daemonLink.stats()],
              target: coldSmall ? tcp.elapsedMs / (tcp.elapsedMs + point.clientRttMs + point.daemonRttMs + 100) : RELAY_TARGET_UTILIZATION,
            }),
          );
        } finally {
          client.close();
        }
      }

      const clientOnly = samples.find(
        (sample) => sample.clientRttMs === 100 && sample.daemonRttMs === 0,
      );
      const daemonOnly = samples.find(
        (sample) => sample.clientRttMs === 0 && sample.daemonRttMs === 100,
      );
      if (!coldStart) {
        t.assertions.assert(clientOnly !== undefined && daemonOnly !== undefined, "relay symmetry points missing");
        const symmetryDelta = Math.abs(clientOnly!.utilization - daemonOnly!.utilization);
        t.assertions.assert(
          symmetryDelta <= 0.2,
          `moving the same 100ms RTT between relay legs changes utilization by ${(symmetryDelta * 100).toFixed(1)}pp`,
        );
      }
    } catch (error) {
      const tail = relay.logTail().trim();
      if (error instanceof Error && tail.length > 0) {
        error.message = `${error.message}\n\nrelay log tail:\n${tail.slice(-3072)}`;
      }
      throw error;
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      await clientLink.stop();
      await daemonLink.stop();
      relay.stop();
      await rawServer.stop();
    }
    t.note(`startup=${startup}; samples=${samples.length}`);
    if (!coldStart) t.note(JSON.stringify(samples.map(s => ({rtt:[s.clientRttMs,s.daemonRttMs],tcpMs:Math.round(s.tcp.elapsedMs),productMs:Math.round(s.product.elapsedMs),utilization:+s.utilization.toFixed(4)}))));
    for (const sample of samples) {
      if (coldSmall) {
        // Cold budget discovery costs at most one RTT plus the actor's 100ms
        // scheduling interval. Keep the latency result separate from the
        // unchanged >=80% warm and cold-large-file throughput requirements.
        const startupBudget = sample.clientRttMs + sample.daemonRttMs + 100;
        t.assertions.assert(sample.product.elapsedMs - sample.tcp.elapsedMs <= startupBudget,
          `${sample.label}: cold startup added ${(sample.product.elapsedMs - sample.tcp.elapsedMs).toFixed(0)}ms; budget=${startupBudget}ms`);
        continue;
      }
      t.assertions.assert(
        sample.utilization >= RELAY_TARGET_UTILIZATION,
        `${sample.label}: ${(sample.utilization * 100).toFixed(1)}% of same-link TCP is below the phase-2 ${(RELAY_TARGET_UTILIZATION * 100).toFixed(0)}% target`,
      );
    }
    t.note(
      `neteff preview-relay-leg-utilization (daemon=wasm guest, real relay, each leg=${LINK_BANDWIDTH_MBPS}Mbps)\n` +
        `${coldSmall ? "Cold-small latency: TCP plus one RTT and 100ms scheduling budget" : headline("Relay", samples, RELAY_TARGET_UTILIZATION)}\n` +
        `fairness rpcDuring4MiBAt100+100ms=${busyRpcMs?.toFixed(0) ?? "-"}ms target<=1500ms\n` +
        samples.map((sample) => sample.line).join("\n"),
    );
  },
);

}

async function pairRelayedDevice(
  opened: Opened,
  url: string,
  deviceName: string,
): Promise<{ deviceId: string; secret: string }> {
  const invite = await act(opened.client, "device.invite", null);
  if (!(Boolean(invite?.expiresAt))) throw new Error(`device.invite returned ${(invite ? 'present' : 'missing')}`);
  const code = invite.code;
  const split = code.indexOf(".");
  if (split <= 0) throw new Error("device invite is not inviteId.secret");
  const pairing = await connectProductClient({
    url,
    inviteCredential: { inviteId: code.slice(0, split), secret: code.slice(split + 1) },
    name: `${deviceName}-pairing`,
  });
  try {
    const claimed = await act(pairing, "device.claim", { code: code.slice(0, split), deviceName });
    if (!(Boolean(claimed?.deviceId))) throw new Error(`device.claim returned ${(claimed ? 'present' : 'missing')}`);
    return claimed;
  } finally {
    pairing.close();
  }
}

defineSpecialty({
  ...neteffMeta({
    id: "specialty.neteff.review-preview-cancel-rate",
    title: "Closing a preview on a slow uplink cancels only that stream",
    oracle: "A real Client close mid-preview cancels the stream and leaves a fresh management request working on the same relay path",
    catches: ["preview teardown leaves a zombie stream or stalls management"], relay: true,
  }),
  expectedDurationMs: 20000, timeoutMs: 90000,
}, async t => {
  requireWasmArtifacts(t.openRoot);
  const file = seedImage(t, "cancel-review.png", 24 * MIB);
  const relay = await startRelay({openRoot: t.openRoot});
  const link = await startShapedTcpProxy({targetUrl: relay.origin, profile: {rttMs: 40, bandwidthMbps: .5}});
  const opened = await t.flows.main.openWorkspace({openRoot: t.openRoot, lease: t.env});
  let client: ProductClient | undefined;
  try {
    const attached = await configureRelay(opened.client, {relayUrl: link.urlFor(relay.origin), joinToken: relay.joinToken});
    if (typeof attached.online !== "boolean" || !attached.rendezvousUrl) throw new Error("remote attach failed");
    await t.tools.waitUntil(async () => {
      const devices = await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");
      return Array.isArray(devices?.devices) && devices.remote.online;
    }, 20000);
    const url = attached.rendezvousUrl;
    const credential = await pairRelayedDevice(opened, url, "cancel-review");
    client = await connectProductClient({url, credential});
    link.resetStats();
    const probe = new PreviewProbe();
    const began = performance.now();
    let completed = false, settled = false;
    const transfer = measurePreview(t, {client, opened, file, probe})
      .then(() => { settled = true; completed = true; return "completed"; }, () => { settled = true; return "cancelled"; });
    await t.tools.waitUntil(() => link.stats().clientToTargetBytes >= 16 * 1024, 10000);
    const before = link.stats();
    const elapsed = performance.now() - began;
    t.assertions.assert(!settled, "preview already settled before the cancellation fault");
    client.close();
    const outcome = await transfer;
    t.assertions.assert(outcome === "cancelled", "closing the in-flight preview did not cancel it");
    await new Promise(r => setTimeout(r, 1500));
    const after = link.stats();
    const managementBegan = performance.now();
    const listed = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
    const managementMs = Math.round(performance.now() - managementBegan);
    const summary = `closeAfterMs=${elapsed.toFixed(0)} sentWireBytes=${before.clientToTargetBytes} afterCloseWireBytes=${after.clientToTargetBytes} completedBeforeClose=${completed} outcome=${outcome} managementMs=${managementMs}`;
    t.note(summary);
    t.assertions.assert(!completed && elapsed < 3000, `preview cancellation precondition not met: ${summary}`);
    t.assertions.assert(Array.isArray(listed) && managementMs <= 1500, `management stalled after cancelling the preview: ${summary}`);
  } finally { client?.close(); opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); await link.stop(); relay.stop(); }
});

defineSpecialty(
  neteffMeta({
    id: "specialty.neteff.relay-uplink-cross-client-fairness",
    title: "One relayed client's bulk transfer does not starve another client on the shared daemon uplink",
    oracle:
      "Two separately paired clients share one deliberately ordered 20Mbps daemon uplink: five queries start during a byte-exact 24MiB Preview and finish within the existing caller deadline, healthy endpoints remain intact, and a fresh post-load query succeeds. Queuing latency is reported as degraded, not qualified.",
    catches: [
      "one peer's bulk frames monopolize the daemon's single relay uplink",
      "uplink socket buffering adds seconds of head-of-line delay for other clients",
      "a second client's reply is routed behind or into another client's stream",
    ],
    relay: true,
  }),
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    const file = seedImage(t, "neteff-shared-uplink-24m.png", 24 * MIB);
    const relay = await startRelay({ openRoot: t.openRoot });
    const daemonLink = await startShapedTcpProxy({ targetUrl: relay.origin, profile: { rttMs: 40, bandwidthMbps: 20 } });
    const clientLink = await startShapedTcpProxy({ targetUrl: relay.origin, profile: { rttMs: 60, bandwidthMbps: LINK_BANDWIDTH_MBPS } });
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const idle: number[] = [], busy: number[] = [];
    let bulk: ProductSample | null = null;
    let probedUnderLoad = false;
    try {
      const attached = await configureRelay(opened.client, { relayUrl: daemonLink.urlFor(relay.origin), joinToken: relay.joinToken });
      if (typeof attached.online !== "boolean" || typeof attached.rendezvousUrl !== "string") {
        throw new Error(`device.remote did not publish online state`);
      }
      const routed = clientLink.urlFor(attached.rendezvousUrl);
      await t.tools.waitUntil(async () => {
        const devices = await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");
        return Array.isArray(devices?.devices) && devices.remote.online === true;
      }, 20_000);
      const bulkCredential = await pairRelayedDevice(opened, routed, "neteff-bulk");
      const interactiveCredential = await pairRelayedDevice(opened, routed, "neteff-interactive");
      const probe = new PreviewProbe();
      const bulkClient = await connectProductClient({
        url: routed, credential: bulkCredential, name: "neteff-bulk", onDiagnostic: probe.onDiagnostic,
        redial: async () => ({ url: routed, credential: bulkCredential }),
      });
      const interactive = await connectProductClient({
        url: routed, credential: interactiveCredential, name: "neteff-interactive",
        redial: async () => ({ url: routed, credential: interactiveCredential }),
      });
      const timedList = async (): Promise<number> => {
        const began = performance.now();
        const reply = await interactive.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
        t.assertions.assert(Array.isArray(reply), `workspace.list from client B returned ${typeof reply}`);
        return performance.now() - began;
      };
      try {
        for (let i = 0; i < 5; i++) idle.push(await timedList());
        daemonLink.resetStats();
        let previewFinished = false;
        const preview = measurePreview(t, { client: bulkClient, opened, file, probe })
          .then(result => { previewFinished = true; return result; });
        void preview.catch(() => {});
        // The daemon dials this proxy, so its uplink bytes are client-to-target.
        await t.tools.waitUntil(() => daemonLink.stats().clientToTargetBytes >= 2 * MIB, 20_000);
        const ids = [bulkClient.logicalConnectionId, interactive.logicalConnectionId];
        probedUnderLoad = !previewFinished;
        busy.push(...await Promise.all(Array.from({ length: 5 }, () => timedList())));
        bulk = await preview;
        t.assertions.assert(ids[0] === bulkClient.logicalConnectionId && ids[1] === interactive.logicalConnectionId,
          "shared-uplink load replaced a healthy endpoint");
        await timedList(); // A new business read must work after load clears.
      } finally {
        interactive.close();
        bulkClient.close();
      }
    } catch (error) {
      const tail = relay.logTail().trim();
      if (error instanceof Error && tail.length > 0) {
        error.message = `${error.message}\n\nrelay log tail:\n${tail.slice(-3072)}`;
      }
      throw error;
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      await clientLink.stop();
      await daemonLink.stop();
      relay.stop();
    }
    const worst = Math.max(...busy);
    t.note(
      `shared daemon uplink 20Mbps/40ms, client legs ${LINK_BANDWIDTH_MBPS}Mbps/60ms, client A Preview 24MiB\n` +
        `client B workspace.list idle p50=${percentile(idle, 0.5).toFixed(0)}ms max=${Math.max(...idle).toFixed(0)}ms; ` +
        `during A p50=${percentile(busy, 0.5).toFixed(0)}ms max=${worst.toFixed(0)}ms degradedSharedCarrier=true productLatencyQualified=false\n` +
        `samples during A: ${busy.map(ms => ms.toFixed(0)).join(",")}ms; ` +
        `A ${bulk ? `${(bulk.elapsedMs / 1000).toFixed(1)}s ${bulk.mibPerSec.toFixed(2)}MiB/s` : "-"}`,
    );
    t.assertions.assert(probedUnderLoad, "client B probes did not start during client A transfer");
  },
);

for (const bandwidthOrder of ["slow-fast", "fast-slow", "medium-slow", "same-socket-fast-slow", "same-socket-medium-slow"] as const) {
const sameSocket = bandwidthOrder.startsWith("same-socket");
defineSpecialty(
  {
    ...neteffMeta({
      id: sameSocket ? `specialty.neteff.review-uplink-${bandwidthOrder}` : bandwidthOrder === "fast-slow" ? "specialty.neteff.review-uplink-fast-then-slow" : bandwidthOrder === "medium-slow" ? "specialty.neteff.review-uplink-medium-then-slow" : "specialty.neteff.relay-uplink-window-vs-bandwidth",
      title: "Shared uplink has no application in-flight limit; bulk delays a peer's small request only on slow links",
      oracle:
        "On the deliberate shared single uplink, concurrent queries start during the exact 24MiB transfer and finish within their existing caller deadline; bodies and healthy connection identities remain intact, and a fresh post-load query succeeds. Latency is measured, not qualified as a dual-lane SLA.",
      catches: [
        "a redundant application window caps bulk throughput",
        "management never completes behind bulk traffic",
      ],
      relay: true,
    }),
    timeoutMs: 180_000,
    expectedDurationMs: 90_000,
  },
  async (t) => {
    requireWasmArtifacts(t.openRoot);
    const file = seedImage(t, "neteff-window-24m.png", 24 * MIB);
    const relay = await startRelay({ openRoot: t.openRoot });
    t.env.env.GENEHUB_LOCAL_LOG = "warn";
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const rows: string[] = [];
    const worst = new Map<number, number>();
    const probes: PreviewProbe[] = [];
    let retained: {daemonLink: Awaited<ReturnType<typeof startShapedTcpProxy>>; clientLink: Awaited<ReturnType<typeof startShapedTcpProxy>>; routed: string} | undefined;
    try {
      for (const bandwidthMbps of (bandwidthOrder.endsWith("fast-slow") ? [100, 5] : bandwidthOrder.endsWith("medium-slow") ? [20, 5] : [5, 100])) {
        const daemonLink = retained?.daemonLink ?? await startShapedTcpProxy({ targetUrl: relay.origin, profile: { rttMs: 40, bandwidthMbps } });
        const clientLink = retained?.clientLink ?? await startShapedTcpProxy({ targetUrl: relay.origin, profile: { rttMs: 20, bandwidthMbps: LINK_BANDWIDTH_MBPS } });
        daemonLink.setProfile({rttMs: 40, bandwidthMbps});
        daemonLink.resetStats();
        const busy: number[] = [];
        let probedUnderLoad = false;
        let bulk = "";
        try {
          let routed = retained?.routed;
          if (!routed) {
          const attached = await configureRelay(opened.client, { relayUrl: daemonLink.urlFor(relay.origin), joinToken: relay.joinToken });
          if (typeof attached.online !== "boolean" || typeof attached.rendezvousUrl !== "string") {
            throw new Error(`device.remote did not publish online state`);
          }
          routed = clientLink.urlFor(attached.rendezvousUrl);
          await t.tools.waitUntil(async () => {
            const devices = await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices");
            return Array.isArray(devices?.devices) && devices.remote.online === true;
          }, 20_000);
          if (sameSocket) retained = {daemonLink, clientLink, routed};
          }
          const bulkCredential = await pairRelayedDevice(opened, routed, `neteff-window-bulk-${bandwidthMbps}`);
          const interactiveCredential = await pairRelayedDevice(opened, routed, `neteff-window-b-${bandwidthMbps}`);
          const probe = new PreviewProbe();
          probes.push(probe);
          const bulkClient = await connectProductClient({
            url: routed, credential: bulkCredential, name: `neteff-window-bulk-${bandwidthMbps}`, onDiagnostic: probe.onDiagnostic,
            redial: async () => ({ url: routed, credential: bulkCredential }),
          });
          const interactive = await connectProductClient({
            url: routed, credential: interactiveCredential, name: `neteff-window-b-${bandwidthMbps}`, onDiagnostic: probe.onDiagnostic,
            redial: async () => ({ url: routed, credential: interactiveCredential }),
          });
          try {
            let previewFinished = false;
            const preview = measurePreview(t, { client: bulkClient, opened, file, probe })
              .then(result => { previewFinished = true; return result; });
            void preview.catch(() => {});
            await t.tools.waitUntil(() => daemonLink.stats().clientToTargetBytes >= 2 * MIB, 30_000);
            const ids = [bulkClient.logicalConnectionId, interactive.logicalConnectionId];
            probedUnderLoad = !previewFinished;
            busy.push(...await Promise.all(Array.from({ length: 3 }, async () => {
              const began = performance.now();
              const reply = await interactive.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
              t.assertions.assert(Array.isArray(reply), `workspace.list returned ${typeof reply}`);
              return performance.now() - began;
            })));
            const sample = await preview;
            t.assertions.assert(ids[0] === bulkClient.logicalConnectionId && ids[1] === interactive.logicalConnectionId,
              "ordinary shared-uplink pressure replaced a healthy endpoint");
            const recovered = await interactive.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
            t.assertions.assert(Array.isArray(recovered), "fresh post-load query failed");
            bulk = `${(sample.elapsedMs / 1000).toFixed(1)}s ${sample.mibPerSec.toFixed(2)}MiB/s`;
          } finally {
            interactive.close();
            bulkClient.close();
          }
        } finally {
          if (!sameSocket) {
            await configureRelay(opened.client, null).catch(() => undefined);
            await clientLink.stop();
            await daemonLink.stop();
          }
        }
        t.assertions.assert(probedUnderLoad, `${bandwidthMbps}Mbps probes did not start during the transfer`);
        const max = Math.max(...busy);
        worst.set(bandwidthMbps, max);
        rows.push(
          `${bandwidthMbps}Mbps underLoad=${probedUnderLoad} B=${busy.map(ms => ms.toFixed(0)).join(",")}ms max=${max.toFixed(0)}ms A=${bulk}`,
        );
      }
    } catch (error) {
      const tail = relay.logTail().trim();
      if (error instanceof Error && tail.length > 0) {
        error.message = `${error.message}\ncarrier diagnostics: ${probes.map(probe => probe.summary()).join(" | ")}\n\nrelay log tail:\n${tail.slice(-3072)}`;
      }
      throw error;
    } finally {
      if (retained) {
        await configureRelay(opened.client, null).catch(() => undefined);
        await retained.clientLink.stop(); await retained.daemonLink.stop();
      }
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
      relay.stop();
    }
    const slow = worst.get(5) ?? 0;
    const fast = worst.get(100) ?? 0;
    t.note(`24MiB Preview on the shared daemon uplink, client B workspace.list while bytes are in flight\n${rows.join("\n")}`);
    t.note(`degradedSharedCarrier=true productLatencyQualified=false slowMaxMs=${slow.toFixed(0)} fastMaxMs=${fast.toFixed(0)}; default separated-lane latency is qualified by the paired/hosted and team cases`);
  },
);

}
