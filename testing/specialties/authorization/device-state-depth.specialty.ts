import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { writeWorkspaceFile } from "../../framework/public.ts";
import { act } from "../../framework/drivers/client.ts";

import type { DeviceInfo } from "@genehub/proto";
import { defineSpecialty, daemonEndpoint, startFaultLink, connectProductClient, type CaseContext } from "../../framework/public.ts";

type Opened = Awaited<ReturnType<CaseContext["flows"]["main"]["openWorkspace"]>>;

function authStateCase(id: string, title: string, oracle: string, catches: string[], run: (t: CaseContext, opened: Opened) => Promise<void>): void {
  defineSpecialty({ id: `specialty.authorization.state.${id}`, title, oracle, catches, tags: ["network-risk-v2", "core", "daemon", "authorization-state-depth"], llm: { default: "none" }, expectedDurationMs: 20_000, timeoutMs: 120_000, resources: { environments: 1, cpu: 1, memoryMb: 512, io: 1, browser: 0, pool: "standard" }, surfaces: ["daemon", "workbench-client"], productInterfaces: ["@genehub/workbench/client"] }, async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try { await run(t, opened); } finally { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
  });
}

function devices(reply: unknown): Array<{ id: string; name: string; connected: boolean }> {
  const value = reply as import("@genehub/proto").DeviceInventory | undefined;
  if (!Array.isArray(value?.devices)) throw new Error(`device.list failed: ${JSON.stringify(reply)}`);
  return value.devices;
}

async function list(opened: Opened) { return devices(await opened.client.readScope<import("@genehub/proto").DeviceInventory>("devices")); }
async function reject(action: () => Promise<unknown>, message: string) { try { await action(); } catch { return; } throw new Error(message); }
async function invite(opened: Opened) { const reply = await act(opened.client, "device.invite", null); if (!(Boolean(reply?.expiresAt))) throw new Error("invite failed"); return reply.code; }

authStateCase("unicode-name", "Device names preserve full Unicode", "device.list returns the exact CJK, Greek, emoji, and combining sequence", ["name encoding loss", "normalization drift"], async (t, opened) => {
  const name = "设备 Ελληνικά 🧬 e\u0301"; const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, name);
  try { t.assertions.assert((await list(opened)).find((item) => item.id === paired.deviceId)?.name === name, "Unicode device name changed"); } finally { paired.client.close(); }
});

authStateCase("long-name", "Long device names are not silently truncated", "a 512-character name is either retained exactly or the claim is explicitly refused", ["silent truncation creates ambiguous identity", "partial UTF-8 name"], async (t, opened) => {
  const name = "device-" + "界".repeat(505); let paired: Awaited<ReturnType<typeof t.flows.main.pairDevice>> | undefined;
  try { paired = await t.flows.main.pairDevice(opened.client, opened.daemon, name); } catch (error) { t.assertions.assert(String(error).length > 0, "long-name refusal lacked error"); return; }
  try { const found = (await list(opened)).find((item) => item.id === paired.deviceId); t.assertions.assert(found?.name === name, `long name changed: ${found?.name.length}`); } finally { paired.client.close(); }
});

authStateCase("disconnect-preserves-authorization", "Disconnecting a device preserves its authorization record", "after a successful read and socket close, the same authenticated id and name remain listed exactly once", ["socket close revokes credential", "disconnect duplicates record", "authorization lost on cleanup"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "connection-state");
  const read = await paired.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
  t.assertions.assert(Array.isArray(read), "paired device was not usable");
  paired.client.close();
  const matches = (await list(opened)).filter((item) => item.id === paired.deviceId);
  t.assertions.assert(matches.length === 1 && matches[0]?.name === "connection-state" && !("grants" in matches[0]), `authorization changed: ${JSON.stringify(matches)}`);
});

authStateCase("reconnect-same-entry", "Reconnect preserves one device-list entry", "the same credential reconnects without duplicating identity", ["reconnect mints new device", "duplicate listing"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "reconnect-one"); paired.client.close();
  const returning = await t.flows.main.connectDevice(opened.daemon, paired.credential, "reconnect-one");
  try { t.assertions.assert((await list(opened)).filter((item) => item.id === paired.deviceId).length === 1, "reconnect duplicated entry"); } finally { returning.close(); }
});

authStateCase("two-live-connections-one-entry", "Two live sockets for one credential share one identity",
  "Both sockets can read, and the subscribed authorization stays connected until the last socket closes. Revocation then removes the exact device.",
  ["socket mistaken for device identity", "second login invalidates first", "device state requires a polling read"],
  async (t, opened) => {
    let view: DeviceInfo[] | undefined;
    const unwatch = opened.client.watchScope("devices").subscribe(update => { view = update.devices; });
    try {
      await t.tools.waitUntil(() => view !== undefined, 10000);
      const first = await t.flows.main.pairDevice(opened.client, opened.daemon, "multi-socket");
      const second = await t.flows.main.connectDevice(opened.daemon, first.credential, "multi-socket-2");
      const device = () => view?.find(item => item.id === first.deviceId);
      try {
        await t.tools.waitUntil(() => device()?.connected === true, 10000);
        t.assertions.assert(view!.filter(item => item.id === first.deviceId).length === 1, "two sockets made two devices");
        t.assertions.assert(!JSON.stringify(view).includes(first.credential.secret), "device subscription leaked the credential");
        first.client.close();
        const reply = await second.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list");
        t.assertions.assert(Array.isArray(reply) && device()?.connected === true, "closing one socket took the device offline");
      } finally {
        first.client.close();
        second.close();
      }
      await t.tools.waitUntil(() => device()?.connected === false, 10000);
      const listed = await list(opened);
      t.assertions.assert(listed.some(item => item.id === first.deviceId && !item.connected), "authorization was lost when sockets closed");
      await act(opened.client, "device.revoke", { deviceId: first.deviceId });
      await t.tools.waitUntil(() => !device(), 10000);
    } finally { unwatch(); }
  },
);

authStateCase("independent-invites", "Two invitations can be claimed independently", "both codes mint different device ids and neither consumes the other", ["single global invite slot", "claim clears all invites"], async (t, opened) => {
  const [a, b] = await Promise.all([invite(opened), invite(opened)]); const ca = await t.flows.main.claimDeviceInvite(opened.daemon, a, "invite-a"); const cb = await t.flows.main.claimDeviceInvite(opened.daemon, b, "invite-b"); t.assertions.assert(ca.deviceId !== cb.deviceId, "independent invites shared identity");
});

authStateCase("five-way-claim-one-winner", "Five concurrent claims have exactly one winner", "one credential is minted and one racer appears in device.list", ["claim consume race", "multiple credentials per invite"], async (t, opened) => {
  const code = await invite(opened); const settled = await Promise.allSettled(Array.from({ length: 5 }, (_, index) => t.flows.main.claimDeviceInvite(opened.daemon, code, `five-racer-${index}`))); t.assertions.assert(settled.filter((item) => item.status === "fulfilled").length === 1, `winner count ${JSON.stringify(settled.map(item => item.status))}`); t.assertions.assert((await list(opened)).filter((item) => item.name.startsWith("five-racer-")).length === 1, "phantom racers listed");
});

authStateCase("wrong-invite-id-preserves-code", "A wrong invite id does not consume the valid code", "the forged id is rejected and the original code remains claimable", ["secret used without invite id", "failed lookup consumes invite"], async (t, opened) => {
  const code = await invite(opened); const dot = code.indexOf("."); const forged = `wrong-${code.slice(0, dot)}${code.slice(dot)}`; await reject(() => t.flows.main.claimDeviceInvite(opened.daemon, forged, "wrong-id"), "wrong invite id accepted"); const claimed = await t.flows.main.claimDeviceInvite(opened.daemon, code, "right-id"); t.assertions.assert(Boolean(claimed.deviceId), "forgery consumed valid invite");
});

authStateCase("repeated-forgeries-preserve-code", "Repeated forged secrets do not exhaust a valid invite", "five bad secrets fail and the original succeeds", ["failure counter destroys invite", "bad secret accepted after retries"], async (t, opened) => {
  const code = await invite(opened); const dot = code.indexOf("."); for (let index = 0; index < 5; index += 1) await reject(() => t.flows.main.claimDeviceInvite(opened.daemon, `${code.slice(0, dot)}.${code.slice(dot + 1)}-bad-${index}`, `bad-${index}`), "forged secret accepted"); const claimed = await t.flows.main.claimDeviceInvite(opened.daemon, code, "after-forgeries"); t.assertions.assert(Boolean(claimed.deviceId), "forgeries consumed invite");
});

authStateCase("revoke-live-immediate", "Revoking a live credential takes effect immediately", "the connected client loses read access without reconnecting", ["revoke only applies on next dial", "authorization cached per socket"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "live-revoke"); try { await act(opened.client, "device.revoke", { deviceId: paired.deviceId }); await reject(() => paired.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list"), "revoked live socket still read"); } finally { paired.client.close(); }
});

authStateCase("revoke-removes-list-entry", "Revocation removes the authorization record", "the revoked id disappears from device.list", ["revoke leaves reusable tombstone", "list reports stale authorization"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "remove-list"); paired.client.close(); await act(opened.client, "device.revoke", { deviceId: paired.deviceId }); t.assertions.assert(!(await list(opened)).some((item) => item.id === paired.deviceId), "revoked id remained listed");
  const { stdout } = await promisify(execFile)("cargo", [
    "test", "--profile", "iterate", "-p", "genet-daemon", "--lib",
    "devices::tests::device_revoke_confirms_a_replacement_reported_as_failed",
    "--", "--exact", "--nocapture",
  ], {
    cwd: t.openRoot,
    env: { ...process.env, CARGO_TERM_COLOR: "never" },
    timeout: 170_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  const passed = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(Boolean(passed), `device revoke confirmation matrix did not run successfully:\n${stdout.slice(-3000)}`);
  t.note(`device_revoke_confirms_a_replacement_reported_as_failed passed=${passed![1]}`);
});

authStateCase("default-invite-can-read", "A default invitation includes usable read access", "the claimed full device lists workspaces with its stable identity and no live grant projection", ["default invite mints unusable credential", "effective read omitted from listing"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "default-invite"); try { const reply = await paired.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list"); t.assertions.assert(Array.isArray(reply), "default invite could not read"); const found = (await list(opened)).find((item) => item.id === paired.deviceId); t.assertions.assert(found?.id === paired.deviceId && !("grants" in found), `default device ${JSON.stringify(found)}`); } finally { paired.client.close(); }
});

authStateCase("read-cannot-rename", "Paired credentials rename workspaces", "paired rename succeeds and the owner observes the new name", ["paired mutation remains unnecessarily restricted", "rename loses target identity"], async (t, opened) => {
  const before = (await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list")); const original = Array.isArray(before) ? before.find((item) => item.id === opened.workspaceId)?.name : undefined; const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "read-only-rename"); try { await act(paired.client, "workspace.rename", { workspaceId: opened.workspaceId, name: "paired-name" }); const after = await opened.client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list"); t.assertions.assert(Array.isArray(after) && after.find((item) => item.id === opened.workspaceId)?.name === "paired-name" && original !== "paired-name", "paired rename was not visible"); } finally { paired.client.close(); }
});

authStateCase("read-cannot-write-file", "Paired credentials write files", "paired file.write produces exact disk bytes", ["paired file write remains unnecessarily restricted", "write targets the wrong file"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "read-no-files"); try { await writeWorkspaceFile(paired.client, opened.workspaceId, `${opened.rootHandle}/paired.txt`, "paired"); t.assertions.fileEquals(opened.workspaceRoot,"paired.txt","paired"); } finally { paired.client.close(); }
});

authStateCase("device-list-stable", "Repeated device listings are structurally stable", "twenty reads retain one exact authenticated id and name", ["list duplicates entries", "authorization changes on read"], async (t, opened) => {
  const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "stable-list"); try { for (let index = 0; index < 20; index += 1) { const matches = (await list(opened)).filter((item) => item.id === paired.deviceId); t.assertions.assert(matches.length === 1 && matches[0]?.name === "stable-list" && !("grants" in matches[0]), `listing drift ${index}: ${JSON.stringify(matches)}`); } } finally { paired.client.close(); }
});


authStateCase("read-grants-survive-recovery", "A recovered full device retains its identity and file capability",
  "The same logical device reconnects across an opaque cut and writes the exact file before and after recovery",
  ["resume restores owner access", "device authority lost during handshake"], async (t, opened) => {
    const paired = await t.flows.main.pairDevice(opened.client, opened.daemon, "recovery-read-only");
    paired.client.close();
    const link = await startFaultLink(daemonEndpoint(opened.daemon).url);
    const endpoint = () => ({ url: link.urlFor(daemonEndpoint(opened.daemon).url), credential: paired.credential });
    const client = await connectProductClient({ ...endpoint(), redial: async () => endpoint() });
    try {
      const pairedWrite = () => writeWorkspaceFile(client, opened.workspaceId, opened.rootHandle + "/recovery-forbidden.txt", "bad");
      await pairedWrite();
      const old = client.logicalConnectionId, count = link.connections(); link.cut();
      await t.tools.waitUntil(() => link.connections() > count && client.connectionState === "ready", 15000);
      t.assertions.assert(client.logicalConnectionId !== old, "physical loss retained the old endpoint");
      t.assertions.assert(Array.isArray((await client.readScope<import("@genehub/proto").WorkspaceInfo[]>("workspace-list"))), "legal read lost after recovery");
      await pairedWrite();
      t.assertions.fileEquals(opened.workspaceRoot,"recovery-forbidden.txt","bad");
    } finally { client.close(); await link.stop(); }
  });
