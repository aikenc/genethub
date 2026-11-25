import { openTimeline, closeTimeline } from "../../framework/drivers/client.ts";
import { act } from "../../framework/drivers/client.ts";
import { ProtocolError_ } from "@genehub/workbench/client";
import { defineSpecialty, registerControlledAgent } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.connectivity.subscription-admission",
  title: "Concurrent subscriptions at capacity never acknowledge an uninstalled consumer",
  oracle: "At a peer's subscription boundary, each accepted subscription receives a subsequent closed status, rejected subscriptions retain a typed conflict, and freeing one slot admits a previously refused session without reconnecting",
  catches: [
    "a pre-reply capacity check races with installation after the reply",
    "subscription failure loses the daemon's typed error",
    "refused subscriptions leak capacity or require a new connection",
  ],
  tags: ["connectivity", "subscriptions", "admission"],
  llm: { default: "none" },
  expectedDurationMs: 30_000,
  timeoutMs: 120_000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0, pool: "standard" },
  surfaces: ["daemon", "workbench-client"],
  productInterfaces: ["@genehub/workbench/client", "session.create", "subscribe", "session.close"],
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
}, async t => {
  registerControlledAgent(t.env, { id: "admission-agent", profile: "normal", chunks: 1 });
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const client = opened.client;
  try {
    await t.flows.main.requireAgentReady(client, "admission-agent");
    const sessions: string[] = [];
    const seen = new Set<string>();
    const subscribe = (id: string) => openTimeline(client, id, {
      onEvent(event) {
        if (event.event.type === "sessionStatusChanged" && event.event.status === "closed") {
          seen.add(id);
          closeTimeline(client, id);
        }
      },
      onResync() {},
    });
    // Keep setup below the public client's pending-call bound. No Agent task
    // is started: close status independently proves the consumer was installed.
    for (let offset = 0; offset < 320; offset += 32) {
      sessions.push(...await Promise.all(Array.from({ length: Math.min(32, 320 - offset) }, () =>
        t.flows.main.createAgentSession(client, {
          workspaceId: opened.workspaceId, agentId: "admission-agent", modelId: null,
        }))));
    }
    const owner = client.logicalConnectionId;
    // One carrier admits at most 256 exchanges. Each new timeline needs a
    // temporary history exchange in addition to its retained live exchange.
    const accepted = sessions.slice(0, 224);
    for (let offset = 0; offset < accepted.length; offset += 16) {
      await Promise.all(accepted.slice(offset, offset + 16).map(subscribe));
    }
    const refused: string[] = [];
    for (let offset = accepted.length; offset < sessions.length; offset += 16) {
      const candidates = sessions.slice(offset, offset + 16);
      const attempts = await Promise.allSettled(candidates.map(subscribe));
      attempts.forEach((result, index) => {
        if (result.status === "fulfilled") accepted.push(candidates[index]!);
        else {
          t.assertions.assert(result.reason instanceof ProtocolError_ && result.reason.detail.code === "conflict",
            `subscription refusal lost its typed conflict: ${String(result.reason)}`);
          refused.push(candidates[index]!);
        }
      });
    }
    t.assertions.assert(accepted.length === 255 && refused.length > 0,
      `expected 255 retained streams and capacity refusals, got ${accepted.length} and ${refused.length}`);
    // Close one accepted session over the only free slot. Its last frame
    // must arrive before teardown, after which the refused session can open.
    const finish = async (sessionId: string) => {
      await act(client, "session.close", { sessionId });
      await t.tools.waitUntil(() => seen.has(sessionId), 5_000);
    };
    await finish(accepted[0]!);
    const recovered = refused[0]!;
    await subscribe(recovered);
    await finish(recovered);
    for (const sessionId of accepted.slice(1)) await act(client, "session.close", { sessionId });
    await t.tools.waitUntil(() => accepted.every(id => seen.has(id)), 15_000);
    t.assertions.assert(client.logicalConnectionId === owner, "capacity recovery replaced a healthy connection");
    t.note(JSON.stringify({ accepted: accepted.length, refused: refused.length, delivered: seen.size, slotReused: true }));
  } finally {
    client.close();
    opened.daemon.stop();
    await opened.mock.stop();
  }
});
