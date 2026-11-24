import { act } from "../../framework/drivers/client.ts";
import { readAllSessions, defineJourney, localGenetCli } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.list-and-archive",
    title: "Sessions list per workspace and can be archived",
    oracle: "session.list and genet session list drop an archived session unless includeArchived / --include-archived is true",
    catches: ["global session list", "archive is a local flag", "CLI cannot list archived sessions"],
    tags: ["core", "session", "parity"],
    expectedDurationMs: 20_000,
    timeoutMs: 60_000,
    surfaces: ["daemon", "workbench-client", "genet-cli"],
    productInterfaces: ["@genehub/workbench/client", "genet session list"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const first = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const listed = await readAllSessions(opened.client, opened.workspaceId, false);
      t.assertions.assert(Array.isArray(listed) && listed.length === 2, "expected two live sessions");
      await act(opened.client, "session.updateMeta", { sessionId: first, archived: true });
      const live = await readAllSessions(opened.client, opened.workspaceId, false);
      t.assertions.assert(Array.isArray(live) && live.length === 1, "archived session still listed");
      t.assertions.assert(
        Array.isArray(live) && !live.some((item) => item.id === first),
        "archived session still visible",
      );
      const all = await readAllSessions(opened.client, opened.workspaceId, true);
      t.assertions.assert(Array.isArray(all) && all.length === 2, "includeArchived lost a session");

      const cli = localGenetCli(t.openRoot, t.env);
      const cliLive = (cli(["session", "list", "--workspace", opened.workspaceId, "--limit", "100"]).envelope?.data as { sessions: Array<{ id: string }> }).sessions;
      const cliAll = (cli(["session", "list", "--workspace", opened.workspaceId, "--limit", "100", "--include-archived"]).envelope?.data as { sessions: Array<{ id: string }> }).sessions;
      t.assertions.assert(cliLive.length === 1 && cliAll.length === 2 && cliAll.some((item) => item.id === first), "CLI --include-archived did not return the archived session");
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
