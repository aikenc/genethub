import type { SessionDraft } from "@genehub/proto";
import { act, readAllSessions, defineJourney } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.drafts-survive-restart",
    title: "Unsent session drafts survive restart and stay bounded",
    oracle: "session.drafts restores the ordered payload after restart and session.list reports its count",
    catches: ["drafts only in browser state", "session list count drift", "unbounded draft accumulation"],
    tags: ["core", "session"],
    expectedDurationMs: 20_000,
    timeoutMs: 60_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    const first = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const sessionId = await t.flows.main.createBuiltinSession(first.client, first.workspaceId);
    const drafts = [
      { id: "draft-1", text: "继续完善第一段", attachments: [] },
      { id: "draft-2", text: "补充验收说明", attachments: [] },
    ];
    const watchedDrafts = first.client.watchScope("session.drafts", { query: { sessionId } });
    const latestRound = first.client.watchScope("round.latest", { query: { sessionId } });
    const stopDrafts = watchedDrafts.subscribe(() => {});
    const stopRound = latestRound.subscribe(() => {});
    try {
      await Promise.all([watchedDrafts.ready(), latestRound.ready()]);
      t.assertions.assert(watchedDrafts.snapshot()?.length === 0, "new session has a cached draft");
      t.assertions.assert(latestRound.snapshot() === null, "new session has a cached round");
      const saved = await act(first.client, "session.drafts.replace", { sessionId, drafts });
      t.assertions.assert(saved === null, "draft replacement was not acknowledged");
      await t.tools.waitUntil(() => watchedDrafts.snapshot()?.length === drafts.length, 10_000);
      await latestRound.refresh();
      t.assertions.assert(latestRound.snapshot() === null, "draft write entered the round scope");
      const rows = await first.client.readScope<SessionDraft[]>("session.drafts", { sessionId });
      t.assertions.assert(rows.length === 2, "draft view did not expose two drafts");
      const listed = await readAllSessions(first.client, first.workspaceId, false);
      t.assertions.assert(
        Array.isArray(listed) && listed.find((item) => item.id === sessionId)?.draftCount === 2,
        "session list did not project the draft count",
      );
    } finally {
      stopRound();
      stopDrafts();
      first.client.close();
      first.daemon.stop();
      await first.mock.stop();
    }

    const second = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const restored = await second.client.readScope<SessionDraft[]>("session.drafts", { sessionId });
      t.assertions.assert(
        restored.map((item) => item.text).join("|") === "继续完善第一段|补充验收说明",
        "draft order or payload changed across restart",
      );
      let refused = false;
      try {
        await act(second.client, "session.drafts.replace", {
          sessionId,
          drafts: Array.from({ length: 6 }, (_, index) => ({ id: `draft-${index}`, text: `${index}`, attachments: [] })),
        });
      } catch {
        refused = true;
      }
      t.assertions.assert(refused, "daemon accepted more than five drafts");
    } finally {
      second.client.close();
      second.daemon.stop();
      await second.mock.stop();
    }
  },
);
