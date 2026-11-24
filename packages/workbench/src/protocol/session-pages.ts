import type { SessionPageRequest, SessionPageResult, SessionSummary } from "@genehub/proto";
import type { Client } from "./client";

/** A bounded group of pages from one authenticated source. */
export async function readSessionPages(client: Client, requests: SessionPageRequest[], includeArchived: boolean) {
  const pages = await client.readObject<SessionPageResult[]>("session.page", { requests, includeArchived }, { timeoutMs: 30_000 });
  if (!Array.isArray(pages) || pages.length !== requests.length ||
      pages.some((page, index) => page.workspaceId !== requests[index]!.workspaceId)) {
    throw new Error("目标机器没有返回所需的会话页。");
  }
  return pages;
}

export async function readSessionPage(client: Client, workspaceId: string | null = null, cursor: string | null = null, limit = 100, includeArchived = false, activeOnly = false, ifNoneMatch?: string) {
  const [page] = await readSessionPages(client, [{
    workspaceId, cursor, limit, ...(activeOnly ? { activeOnly: true } : {}), ...(ifNoneMatch ? { ifNoneMatch } : {}),
  }], includeArchived);
  if (!page || page.error) throw new Error(page?.error ?? "目标机器没有返回会话页。");
  return page;
}

/** Used by the Forward target picker; its 500-row budget is explicit. */
export function readRecentSessions(client: Client, limit = 500): Promise<SessionSummary[]> {
  return scanPages(client, null, limit, false);
}

/** All current work, independent of how much history the reader has opened. */
export async function readActivitySessions(client: Client, workspaceId: string | null = null, signal?: AbortSignal): Promise<SessionSummary[]> {
  for (let attempt = 0; ; attempt++) {
    try { return await scanPages(client, workspaceId, 10000, true, signal); }
    catch (error) {
      if (signal?.aborted || attempt >= 2 || !String(error).includes("activity changed")) throw error;
    }
  }
}
async function scanPages(client: Client, workspaceId: string | null, limit: number, active: boolean, signal?: AbortSignal): Promise<SessionSummary[]> {
  const history: SessionSummary[] = [];
  const activity = new Map<string, SessionSummary>();
  const seen = new Set<string>();
  let cursor: string | null = null;
  do {
    signal?.throwIfAborted();
    const size = active ? 100 : Math.min(100, limit - history.length);
    const page = await readSessionPage(client, workspaceId, cursor, size, active, active);
    if (active) {
      for (const row of page.sessions) activity.set(row.id, row);
      if (activity.size > limit) throw new Error("活动会话超过读取预算，状态尚未完整确认。");
    } else history.push(...page.sessions);
    cursor = page.nextCursor;
    if (cursor && seen.has(cursor)) throw new Error("会话分页游标未推进。");
    if (cursor) seen.add(cursor);
  } while (cursor && (active || history.length < limit));
  signal?.throwIfAborted();
  return active ? [...activity.values()] : history;
}
