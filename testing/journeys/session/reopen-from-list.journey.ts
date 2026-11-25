import { closeTimeline, openTimeline } from "../../framework/drivers/client.ts";
import { act } from "../../framework/drivers/client.ts";
import { readAllSessions, defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.reopen-from-list",
    title: "A session found in the list can be reopened and continued",
    oracle: "session.list finds the closed tab; subscribe snapshot has history; session.get grows after the next prompt",
    catches: ["close deletes the session"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 35_000,
    timeoutMs: 100_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      opened.mock.script({ text: "First answer." });
      const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
      const events = await t.flows.main.attachEventLog(opened.client, sessionId);
      await t.flows.main.sendPrompt(opened.client, sessionId, "Remember the number 7.");
      await t.tools.waitUntil(() => events.some((item) => item.type === "turnCompleted"), 45_000);
      await closeTimeline(opened.client, sessionId);
      await act(opened.client, "session.close", { sessionId });
      const listed = await readAllSessions(opened.client, opened.workspaceId, false);
      t.assertions.assert(Array.isArray(listed), "session.list failed");
      const found = Array.isArray(listed) ? listed.find((item) => item.id === sessionId) : undefined;
      t.assertions.assert(Boolean(found), "closed session vanished from the list");
      t.assertions.assert(Boolean(found?.title), "a session with no title is unfindable");
      const { snapshot } = await openTimeline(opened.client, found!.id, {
        onEvent: () => {},
        onResync: () => {},
      });
      const history = (snapshot as { items?: unknown[] } | null)?.items ?? [];
      t.assertions.assert(history.length > 0, "reopening should show what was said before");
      const before = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: found!.id });
      const beforeCount = Boolean(before?.summary?.id) ? before.items.length : 0;
      opened.mock.script({ text: "It was 7." });
      await t.flows.main.sendPrompt(opened.client, found!.id, "What number did I ask you to remember?");
      await t.tools.waitUntil(async () => {
        const after = await opened.client.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId: found!.id });
        return Boolean(after?.summary?.id) && after.items.length > beforeCount;
      }, 45_000);
    } finally {
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
