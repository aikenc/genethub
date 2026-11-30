import { mkdirSync, renameSync, rmdirSync } from "node:fs";
import { join } from "node:path";
import type { SessionDraftRow } from "@genehub/proto";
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
    const peer = await t.flows.main.openSecondClient(first);
    const drafts = [
      {
        id: "draft-1", text: "继续完善第一段", attachments: [],
        forward: { sourceSessionId: "s-forward", sourceTitle: "同一份来源", itemCount: 2, estimatedTokens: 25 },
      },
      { id: "draft-2", text: "补充验收说明", attachments: [] },
    ];
    let confirmed: SessionDraftRow[] = [];
    const watchedDrafts = first.client.watchScope("session.drafts", { query: { sessionId } });
    const latestRound = first.client.watchScope("round.trunk.list", { query: { sessionId } });
    const stopDrafts = watchedDrafts.subscribe(() => {});
    const stopRound = latestRound.subscribe(() => {});
    try {
      await Promise.all([watchedDrafts.ready(), latestRound.ready()]);
      t.assertions.assert(watchedDrafts.snapshot()?.length === 0, "new session has a cached draft");
      t.assertions.assert(latestRound.snapshot() === null, "new session has a cached round");
      const finite = first.client.watchScope("round.trunk.list", { query: { sessionId, roundId: "latest" } });
      const stopFinite = finite.subscribe(() => {});
      try {
        const [result] = await Promise.allSettled([finite.ready()]);
        t.assertions.assert(result?.status === "rejected" && result.reason?.detail?.code === "badRequest",
          "a finite trunk page was admitted as a persistent watch");
      } finally {
        stopFinite();
      }
      const saved = await Promise.all([first.client, peer].map((client, index) =>
        act(client, "session.drafts.edit", { sessionId, operation: "save", draft: drafts[index]!, nameSession: index === 0 }),
      ));
      t.assertions.assert(saved.every(reply => reply === null), "an independent draft save was not acknowledged");
      await t.tools.waitUntil(() => watchedDrafts.snapshot()?.length === drafts.length, 10_000);
      await latestRound.refresh();
      t.assertions.assert(latestRound.snapshot() === null, "draft write entered the round scope");
      const detail = await peer.readScope("session.summary", { sessionId });
      t.assertions.assert(detail.title === "转发自「同一份来源」", "the confirmed forward did not name the untitled session");
      const read = () => first.client.readScope("session.drafts", { sessionId });
      const initial = await read();
      const previous = initial.find(row => row.id === "draft-1")!;
      const next = { ...drafts[0]!, text: "桌面先确认的修改" };
      await act(peer, "session.drafts.edit", {
        sessionId, operation: "save", draft: next, version: previous.version, nameSession: false,
      });
      const stale = await Promise.allSettled([act(first.client, "session.drafts.edit", {
        sessionId, operation: "save", draft: drafts[0]!, version: previous.version, nameSession: false,
      })]);
      t.assertions.assert(stale[0]?.status === "rejected" && stale[0].reason?.detail?.code === "conflict",
        "a stale editor did not receive a conflict");
      const removal = await Promise.allSettled([act(first.client, "session.drafts.edit", {
        sessionId, operation: "remove", versions: { [previous.id]: previous.version },
      })]);
      t.assertions.assert(removal[0]?.status === "rejected", "a stale removal erased an independent edit");
      confirmed = await read();
      t.assertions.assert(confirmed.some(row => row.text === next.text) && confirmed.some(row => row.text === drafts[1]!.text),
        "an independent write or latest edit was lost");

      const meta = join(first.workspaceRoot, ".genethub", "sessions", sessionId, "meta.json");
      const backup = meta + ".saved";
      renameSync(meta, backup);
      mkdirSync(meta);
      try {
        const failed = await Promise.allSettled([act(peer, "session.drafts.edit", {
          sessionId, operation: "save", draft: { ...drafts[0]!, id: "draft-failed" }, nameSession: false,
        })]);
        t.assertions.assert(failed[0]?.status === "rejected", "a failed persistence was acknowledged");
        t.assertions.assert(JSON.stringify(await read()) === JSON.stringify(confirmed), "a failed write advanced draft state");
      } finally {
        rmdirSync(meta);
        renameSync(backup, meta);
      }
      const listed = await readAllSessions(first.client, first.workspaceId, false);
      t.assertions.assert(
        Array.isArray(listed) && listed.find((item) => item.id === sessionId)?.draftCount === 2,
        "session list did not project the draft count",
      );
    } finally {
      peer.close();
      stopRound();
      stopDrafts();
      first.client.close();
      first.daemon.stop();
      await first.mock.stop();
    }

    const second = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    try {
      const restored = await second.client.readScope("session.drafts", { sessionId });
      t.assertions.assert(
        JSON.stringify(restored) === JSON.stringify(confirmed),
        "draft order or payload changed across restart",
      );
      const saveMore = (index: number) => act(second.client, "session.drafts.edit", {
        sessionId, operation: "save", draft: { id: `draft-${index}`, text: String(index), attachments: [] }, nameSession: false,
      });
      for (const index of [3, 4, 5]) await saveMore(index);
      const refused = (await Promise.allSettled([saveMore(6)]))[0]?.status === "rejected";
      t.assertions.assert(refused, "daemon accepted more than five drafts");
    } finally {
      second.client.close();
      second.daemon.stop();
      await second.mock.stop();
    }
  },
);
