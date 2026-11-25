import { openTimeline } from "../../framework/drivers/client.ts";
import { act } from "../../framework/drivers/client.ts";
import type { SessionSnapshot } from "@genehub/proto";
import { isDeepStrictEqual } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

for (const count of [13, 1003]) defineSpecialty({
  id: count === 13 ? "specialty.agent.history-window" : "specialty.agent.history-window-thousand-rounds",
  title: "Recent-round snapshot preserves older history and content identity",
  oracle: "Completed user prompts remain reachable exactly once across a ten-round subscription and stable older-page cursor, including a new turn inserted between reads; rename does not create content",
  catches: ["frontend-only pagination", "cursor shifts when a new round arrives", "summary identity follows rename", "long messages lose their full content", "content preview disappears after restart"],
  tags: ["core", "history-window"], llm: { default: "mock" },
  expectedDurationMs: count === 13 ? 15000 : 180000, timeoutMs: count === 13 ? 180000 : 600000,
  resources: { environments: 1, cpu: 2, memoryMb: 768, io: 2, browser: 0, pool: "standard" },
  surfaces: ["daemon", "agent", "workbench-client"],
  productInterfaces: ["subscribe", "session.get", "session.narrative", "session.updateMeta"],
}, async t => {
  const opened = await t.flows.main.openWorkspace({openRoot: t.openRoot, lease: t.env});
  try {
    await t.flows.main.configureMockProvider(opened.client, opened.mock);
    opened.mock.script(...Array.from({length: count + 1}, (_, i) => ({text: `Answer ${i}`})));
    const sessionId = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
    const log = await t.flows.main.attachEventLog(opened.client, sessionId);
    const longPrompt = "Message with large body " + "history-body ".repeat(3000);
    for (let i=0; i<count; i++) {
      await t.flows.main.sendPrompt(opened.client, sessionId, i===count-1 ? longPrompt : `Independent request ${i}`);
      await t.tools.waitUntil(() => log.filter(e => e.type === "turnCompleted").length === i+1, 45000);
    }
    const reader = await t.flows.main.openSecondClient(opened, "window-reader");
    try {
      const begun = performance.now();
      const result = await openTimeline(reader, sessionId, {onEvent() {}, onResync() {}}, {recentRounds: 10, expandLastRound: false});
      const openMs = performance.now()-begun;
      const window = result.snapshot as SessionSnapshot;
      t.assertions.assert(window.historyWindowed === true && window.rounds?.length === 10, "subscribe did not window to ten business rounds");
      t.assertions.assert(window.items.filter(i => i.type === "userMessage").length === 10, "window omitted or added a user request");
      t.assertions.assert(Boolean(window.historyBefore), "earlier history is unreachable");
      const excerpt = window.historyExcerptIds?.[0];
      t.assertions.assert(Boolean(excerpt), "large message was transferred without an excerpt marker");
      const exact = await reader.readScope<import("@genehub/proto").SessionNarrativePage>("session.narrative", {sessionId, itemId:excerpt!, throughRoundId:null, cursor:null, limit:null});
      t.assertions.assert(Array.isArray(exact?.items) && exact.items.some(i => i.type === "userMessage" && i.text === longPrompt), "exact message lookup lost content");
      const header = await reader.readScope<SessionSnapshot>("session.history", { sessionId, recentRounds: 0 });
      t.assertions.assert(
        header.summary.id === sessionId && header.seq === window.seq &&
        header.pendingPermissions.length === window.pendingPermissions.length &&
        header.items.length === 0 && !header.rounds?.length,
        "the CLI header must keep the snapshot cut without transferring history",
      );
      const full = await reader.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId });
      t.assertions.assert(Boolean(full?.summary?.id) && full.items.filter(i => i.type === "userMessage").length === count, "legacy full snapshot was changed");
      const preview = window.summary.messagePreview;
      await act(reader, "session.updateMeta", {sessionId,title:"Renamed without new content"});
      const renamed = await reader.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId, recentRounds:10 });
      t.assertions.assert(Boolean(renamed?.summary?.id)
        && renamed.summary.title === "Renamed without new content"
        && preview !== undefined
        && isDeepStrictEqual(renamed.summary.messagePreview, preview), "rename did not update the title while preserving the content cursor and preview fields");
      await t.flows.main.sendPrompt(opened.client,sessionId,"NativeAction arriving while reading history");
      await t.tools.waitUntil(() => log.filter(e => e.type === "turnCompleted").length === count+1,45000);
      const earlier = await reader.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId, recentRounds:10, beforeItemId:window.historyBefore! });
      t.assertions.assert(Boolean(earlier?.summary?.id), "history page reply missing");
      if(!Boolean(earlier?.summary?.id)) return;
      const allItems = [...earlier.items, ...window.items];
      let cursor = earlier.historyBefore;
      while (cursor) {
        const older = await reader.readScope<import("@genehub/proto").SessionSnapshot>("session.history", { sessionId, recentRounds:10, beforeItemId:cursor });
        t.assertions.assert(Boolean(older?.summary?.id), "older history response missing");
        if (!Boolean(older?.summary?.id)) break;
        allItems.unshift(...older.items); cursor = older.historyBefore;
      }
      const users=allItems.filter(i=>i.type === "userMessage");
      t.assertions.assert(users.length===count && new Set(users.map(i=>i.id)).size===count, "concurrent append shifted the older page");
      opened.client.close(); opened.daemon.stop(); await opened.mock.stop();
      const cold = await t.flows.main.openWorkspace({openRoot:t.openRoot,lease:t.env});
      try {
        const coldStart=performance.now();
        const restored=await openTimeline(cold.client, sessionId, {onEvent(){},onResync(){}}, {recentRounds:10,expandLastRound:false});
        const coldMs=performance.now()-coldStart;
        const snapshot=restored.snapshot as SessionSnapshot;
        t.assertions.assert(snapshot.rounds?.length===10 && snapshot.items.some(item=>item.type==="userMessage" && item.text==="NativeAction arriving while reading history"), "cold open lost the latest window");
        t.assertions.assert(Boolean(snapshot.summary.messagePreview) && snapshot.items.some(item=>item.id===snapshot.summary.messagePreview?.itemId), "durable message preview was lost on restart");
        t.note(`headerBytes=${Buffer.byteLength(JSON.stringify(header))}; snapshotBytes=${Buffer.byteLength(JSON.stringify(window))}; warmOpenMs=${Math.round(openMs)}; coldOpenMs=${Math.round(coldMs)}; userRequests=${count}; uniqueRequests=${users.length}`);
      } finally { cold.client.close(); cold.daemon.stop(); await cold.mock.stop(); }

    } finally { reader.close(); }
  } finally { opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
