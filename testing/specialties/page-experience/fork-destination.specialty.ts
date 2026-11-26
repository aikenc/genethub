import type { SessionPageResult, SessionSnapshot, SessionSummary } from "@genehub/proto";
import { act } from "../../framework/drivers/client.ts";
import {
  createLease, daemonEndpoint, defineSpecialty, openWorkbenchPage, releaseLease,
} from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.page-experience.fork-destination",
  title: "A cross-machine Fork leaves the source open until the user chooses to jump",
  oracle: "The workbench creates one reconstructed fork in the selected machine's project. The original conversation stays open until the user follows the completion action",
  catches: ["Fork loses the selected project or machine", "creating a remote fork changes the current conversation", "the completion button opens a different session"],
  tags: ["page-experience", "machine-connections", "fork"],
  runner: "playwright",
  llm: { default: "mock" },
  surfaces: ["workbench-ui", "daemon"],
  productInterfaces: ["session.forkExport", "session.fork", "session.page", "session.summary", "workspace.rename", "@genehub/workbench"],
  expectedDurationMs: 30_000,
  timeoutMs: 90_000,
  resources: { environments: 2, cpu: 3, memoryMb: 3072, io: 1, browser: 1, pool: "browser" },
}, async t => {
  const source = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  const lease = createLease("fork-destination-");
  let target: typeof source | undefined;
  let browser: Awaited<ReturnType<typeof openWorkbenchPage>> | undefined;
  try {
    const destination = target = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease });
    const destinationName = "Confirmed fork destination";
    await act(destination.client, "workspace.rename", { workspaceId: destination.workspaceId, name: destinationName });
    await Promise.all([source, destination].map(({ client, mock }) => t.flows.main.configureMockProvider(client, mock)));
    const sessionId = await t.flows.main.createBuiltinSession(source.client, source.workspaceId);
    const sourceTitle = "Source conversation";
    await act(source.client, "session.updateMeta", { sessionId, title: sourceTitle });
    await t.flows.main.sendPrompt(source.client, sessionId, "Explain the first step");
    await t.tools.waitUntil(async () => {
      const snapshot = await source.client.readScope<SessionSnapshot>("session.history", { sessionId });
      return snapshot.summary.status === "idle" && snapshot.items.some(item => item.type === "turnSummary");
    }, 20_000);

    const machines = [source, destination].map((opened, index) => ({
      id: opened.client.identity!.machineId, deviceHandle: opened.client.identity!.machineId,
      label: index === 0 ? "Source machine" : "Destination machine", kind: "remote" as const, online: true,
    }));
    browser = await openWorkbenchPage(
      t.openRoot, () => daemonEndpoint(source.daemon), source.workspaceId, sessionId,
      { viewport: { width: 1280, height: 900 } }, {}, {
        targets: () => machines,
        endpoint: id => daemonEndpoint(id === machines[0]!.id ? source.daemon : destination.daemon),
      },
    );
    const { page } = browser;
    const heading = page.getByRole("heading", { name: sourceTitle, exact: true });
    await heading.waitFor();
    const originalLocation = new URL(page.url()).pathname;
    await page.getByRole("button", { name: "Fork", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Fork 会话" });
    await dialog.getByRole("button", { name: "选择目标机器" }).click();
    await dialog.getByText("Destination machine", { exact: true }).click();
    await dialog.getByRole("listbox", { name: "目标项目" }).getByText(destinationName, { exact: true }).click();
    await dialog.getByRole("button", { name: "重建到所选目标" }).click();

    await page.getByText("已在「Destination machine」创建 Fork 会话", { exact: true }).waitFor();
    await heading.waitFor();
    t.assertions.assert(new URL(page.url()).pathname === originalLocation, "the browser left the source before the user chose to jump");
    const [result] = await destination.client.readScope<SessionPageResult[]>("session.page", {
      requests: [{ workspaceId: destination.workspaceId, cursor: null, limit: 10 }],
    });
    t.assertions.assert(result && !result.error, result?.error ?? "missing confirmed page from destination");
    const [row] = result!.rows;
    t.assertions.assert(result!.rows.length === 1 && row?.summary.workspaceId === destination.workspaceId,
      "expected one conversation in the previously empty destination");
    const forkId = row!.summary.id;
    const fork = await destination.client.readScope<SessionSummary>("session.summary", { sessionId: forkId });
    t.assertions.assert(fork.lineage?.sourceSessionId === sessionId, "the new conversation does not identify the original fork source");
    await page.getByRole("button", { name: "前往查看", exact: true }).click();
    await page.waitForURL(url =>
      (url.pathname.includes(forkId) || url.pathname.includes(forkId.slice(2, 10))) &&
      (url.pathname.includes(machines[1]!.id) || url.pathname.includes(machines[1]!.id.slice(2, 10))));
    t.note("The browser stayed on the original conversation until the user opened the one confirmed destination fork");
  } finally {
    await browser?.close();
    for (const node of [source, target]) if (node) {
      node.client.close();
      node.daemon.stop();
      await node.mock.stop();
    }
    releaseLease(lease);
  }
});
