import type { Settings } from "@genehub/proto";
import { readFileSync } from "node:fs";
import path from "node:path";

import { daemonEndpoint, defineSpecialty, runGenet, type CaseContext } from "../../framework/public.ts";

type Opened = Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>;

function authCase(
  id: string,
  title: string,
  oracle: string,
  catches: string[],
  run: (t: CaseContext, opened: Opened) => Promise<void>,
): void {
  defineSpecialty(
    {
      id,
      title,
      oracle,
      catches,
      tags: ["network-risk-v2", "core", "daemon", "authorization-depth"],
      llm: { default: "none" },
      expectedDurationMs: 20_000,
      timeoutMs: 90_000,
      resources: { environments: 1, cpu: 1, memoryMb: 512, io: 1, browser: 0, pool: "standard" },
      surfaces: ["daemon", "workbench-client"],
      productInterfaces: ["@genehub/workbench/client"],
    },
    async (t) => {
      const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
      try {
        await run(t, opened);
      } finally {
        opened.client.close();
        opened.daemon.stop();
        await opened.mock.stop();
      }
    },
  );
}

function devicesOf(reply: unknown): Array<{ id: string; name: string; connected: boolean }> {
  const typed = reply as import("@genehub/proto").DeviceInventory | undefined;
  if (!Array.isArray(typed?.devices)) {
    throw new Error(`device.list failed: ${JSON.stringify(reply)}`);
  }
  return typed.devices;
}

async function inviteCode(opened: Opened): Promise<string> {
  const reply = await opened.client.call({ type: "device.invite", payload: null });
  if (reply?.type !== "invite") throw new Error(`device.invite failed: ${JSON.stringify(reply)}`);
  return reply.data.code;
}

async function mustReject(action: () => Promise<unknown>, message: string): Promise<void> {
  try {
    await action();
  } catch {
    return;
  }
  throw new Error(message);
}

function restartDaemon(daemon: Opened["daemon"]): void {
  // The first boot receives the selected guest path through this handle. A
  // restart must inherit that same environment, otherwise a stale component
  // beside the CLI can replace the candidate the case is meant to exercise.
  const result = runGenet(daemon.genet, ["daemon", "restart"], daemon.env);
  if (result.code !== 0) throw new Error(`daemon restart failed: ${result.stderr || result.stdout}`);
}

authCase(
  "specialty.authorization.multiple-devices-unique",
  "Multiple full devices retain distinct authenticated identities",
  "device.list contains both exact names under different ids and both devices independently read settings",
  ["device name used as identity", "later claim overwrites earlier device", "one credential replaces another"],
  async (t, opened) => {
    const first = await t.flows.main.pairDevice(opened.client, opened.daemon, "shared-name");
    const second = await t.flows.main.pairDevice(opened.client, opened.daemon, "shared-name");
    try {
      t.assertions.assert(first.deviceId !== second.deviceId, "duplicate display names reused a device id");
      const listed = devicesOf(await opened.client.readObject<import("@genehub/proto").DeviceInventory>("devices"));
      const a = listed.find((entry) => entry.id === first.deviceId);
      const b = listed.find((entry) => entry.id === second.deviceId);
      t.assertions.assert(a?.name === "shared-name" && b?.name === "shared-name", `missing devices: ${JSON.stringify(listed)}`);
      t.assertions.assert(a && b && !("grants" in a) && !("grants" in b), "live devices retain obsolete grant levels");
      t.assertions.assert(first.credential.secret !== second.credential.secret, "distinct devices shared a credential");
      const replies = await Promise.all([first.client.readObject<Settings>("settings"), second.client.readObject<Settings>("settings")]);
      t.assertions.assert(replies.every(reply => Array.isArray(reply.providers)), "one full device could not read settings");
    } finally {
      first.client.close(); second.client.close();
    }
  },
);

authCase(
  "specialty.authorization.invite-single-use",
  "An invitation can be claimed exactly once",
  "the first claim returns a credential and replaying the same code is rejected",
  ["invite retained after claim", "claim replay issues a second credential"],
  async (t, opened) => {
    const code = await inviteCode(opened);
    const credential = await t.flows.main.claimDeviceInvite(opened.daemon, code, "first-claim");
    t.assertions.assert(Boolean(credential.deviceId && credential.secret), "first claim did not return a credential");
    await mustReject(
      () => t.flows.main.claimDeviceInvite(opened.daemon, code, "replay"),
      "a consumed invitation was accepted twice",
    );
  },
);

authCase(
  "specialty.authorization.wrong-secret-preserves-invite",
  "A wrong invite secret neither claims nor destroys the invitation",
  "the forged code is rejected and the original code remains claimable afterward",
  ["secret ignored", "failed authentication consumes legitimate invite", "invite id alone authorizes claim"],
  async (t, opened) => {
    const code = await inviteCode(opened);
    const split = code.indexOf(".");
    const forged = `${code.slice(0, split)}.${code.slice(split + 1)}-wrong`;
    await mustReject(() => t.flows.main.claimDeviceInvite(opened.daemon, forged, "forged"), "wrong secret was accepted");
    const credential = await t.flows.main.claimDeviceInvite(opened.daemon, code, "legitimate");
    t.assertions.assert(Boolean(credential.deviceId), "failed attempt destroyed the valid invite");
  },
);

authCase(
  "specialty.authorization.credential-survives-restart",
  "A paired credential remains valid across daemon restart",
  "the same device id reconnects and lists workspaces after restart",
  ["authorized devices only in memory", "restart rotates device secret", "reconnect silently becomes owner"],
  async (t, opened) => {
    const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "persistent");
    paired.client.close();
    const beforeRestart = daemonEndpoint(opened.daemon);
    restartDaemon(opened.daemon);
    const afterRestart = daemonEndpoint(opened.daemon);
    t.assertions.assert(
      afterRestart.localServerProof.pid !== beforeRestart.localServerProof.pid,
      "daemon restart reported success without replacing the daemon process",
    );
    const persisted = JSON.parse(readFileSync(path.join(t.env.data, "devices.json"), "utf8")) as {
      devices?: Array<{ id?: string; secret?: string }>;
    };
    t.assertions.assert(
      persisted.devices?.some((device) => device.id === paired.deviceId && device.secret === paired.credential.secret) === true,
      "restart did not retain the paired device credential on disk",
    );
    const returning = await t.flows.main.connectDevice(opened.daemon, paired.credential, "persistent");
    try {
      const reply = await returning.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      t.assertions.assert(Array.isArray(reply), "stored credential did not survive restart");
      const listed = devicesOf(await opened.client.readObject<import("@genehub/proto").DeviceInventory>("devices").catch(() => { throw new Error("fresh credential read succeeded after restart, but original owner failed to recover; state=" + opened.client.connectionState); }));
      t.assertions.assert(listed.some((entry) => entry.id === paired.deviceId), "restart replaced device identity");
    } finally { returning.close(); }
  },
);

authCase(
  "specialty.authorization.revoke-persists-restart",
  "Revocation remains effective after daemon restart",
  "a revoked stored credential cannot reconnect after the daemon restarts",
  ["revocation only disconnects current socket", "restart resurrects authorization", "stale credential cache accepted"],
  async (t, opened) => {
    const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "revoked");
    paired.client.close();
    await opened.client.call({ type: "device.revoke", payload: { deviceId: paired.deviceId } });
    restartDaemon(opened.daemon);
    await mustReject(
      () => t.flows.main.connectDevice(opened.daemon, paired.credential, "revoked-return"),
      "revoked credential reconnected after restart",
    );
  },
);

authCase(
  "specialty.authorization.revoke-isolated",
  "Revoking one device does not disturb another",
  "the target loses access while a separately paired device remains ready and authorized",
  ["global authorization epoch invalidates peers", "wrong device removed", "revoke restarts transport"],
  async (t, opened) => {
    const target = await t.flows.main.pairDevice(opened.client, opened.daemon, "target");
    const survivor = await t.flows.main.pairDevice(opened.client, opened.daemon, "survivor");
    try {
      await opened.client.call({ type: "device.revoke", payload: { deviceId: target.deviceId } });
      await mustReject(() => target.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list"), "revoked target still acted");
      const reply = await survivor.client.readObject<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
      t.assertions.assert(Array.isArray(reply), "unrelated device was disrupted by revoke");
    } finally { target.client.close(); survivor.client.close(); }
  },
);

authCase(
  "specialty.authorization.list-does-not-leak-secrets",
  "Authorized-device listings do not expose credentials",
  "serialized device.list output contains identity but neither credential secret nor invite code",
  ["credential serialized in DeviceInfo", "invite code retained in listing", "secret hidden only by TypeScript type"],
  async (t, opened) => {
    const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "private");
    try {
      const reply = await opened.client.readObject<import("@genehub/proto").DeviceInventory>("devices");
      const serialized = JSON.stringify(reply);
      t.assertions.assert(serialized.includes(paired.deviceId), "listing omitted paired identity");
      t.assertions.assert(!serialized.includes(paired.credential.secret), "device.list leaked credential secret");
      t.assertions.assert(!/\"secret\"|\"code\"/.test(serialized), `listing exposed credential-shaped field: ${serialized}`);
    } finally { paired.client.close(); }
  },
);

authCase(
  "specialty.authorization.narrow-device-cannot-administer",
  "A full paired device administers authorization and revokes itself",
  "complete device can list, invite and revoke itself; the owner confirms removal",
  ["full device cannot administer", "self-revocation leaves a reusable credential"],
  async (t, opened) => {
    const narrow = await t.flows.main.pairDevice(opened.client, opened.daemon, "narrow");
    try {
      t.assertions.assert(Array.isArray((await narrow.client.readObject<import("@genehub/proto").DeviceInventory>("devices")).devices), "paired device lost administration");
      t.assertions.assert((await narrow.client.call({type:"device.invite",payload:null}))?.type === "invite", "paired device lost invitation");
      // Revocation fences the caller socket before an ACK can arrive. Observe
      // the durable effect through the independent owner, not that socket.
      const revoke = narrow.client.call({type:"device.revoke",payload:{deviceId:narrow.deviceId}}).then(() => undefined, () => undefined);
      await t.tools.waitUntil(async () => !devicesOf(await opened.client.readObject<import("@genehub/proto").DeviceInventory>("devices")).some(d=>d.id===narrow.deviceId), 10000);
      narrow.client.close();
      await revoke;
      await mustReject(() => t.flows.main.connectDevice(opened.daemon, narrow.credential, "revoked-self"), "self-revoked credential reconnected");
    } finally { narrow.client.close(); }
  },
);

authCase(
  "specialty.authorization.concurrent-claim-single-winner",
  "Concurrent claims on one invitation produce one winner",
  "exactly one claimant receives a credential and device.list records exactly that one authorization",
  ["claim check and consume race", "two credentials minted for one invite", "losing claim leaves phantom device"],
  async (t, opened) => {
    const code = await inviteCode(opened);
    const settled = await Promise.allSettled([
      t.flows.main.claimDeviceInvite(opened.daemon, code, "racer-a"),
      t.flows.main.claimDeviceInvite(opened.daemon, code, "racer-b"),
    ]);
    const winners = settled.filter((entry) => entry.status === "fulfilled");
    t.assertions.assert(winners.length === 1, `expected one claim winner: ${JSON.stringify(settled)}`);
    const listed = devicesOf(await opened.client.readObject<import("@genehub/proto").DeviceInventory>("devices"));
    const racers = listed.filter((entry) => entry.name === "racer-a" || entry.name === "racer-b");
    t.assertions.assert(racers.length === 1, `claim race created ${racers.length} devices`);
  },
);
