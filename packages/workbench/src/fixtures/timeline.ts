import { publishCatalogFixture } from "./agent-inventory";
import { catalogSourceSnapshot } from "../workspace/directory";
import type { Client, TimelineSnapshot, TimelineStreamRequest } from "../protocol/client";

export function fixtureTimeline(
  read: (sessionId: string, handlers: TimelineStreamRequest) => Promise<{ snapshot?: unknown }>,
  closed?: (sessionId: string) => unknown,
  other?: (request: any, ...options: any[]) => unknown,
) {
  return function(this: Client, request: TimelineStreamRequest, ...options: unknown[]) {
    if (!("timeline" in request)) return other?.(request, ...options);
    const { timeline: { sessionId }, signal } = request;
    signal?.throwIfAborted();
    if (closed) signal?.addEventListener("abort", () => closed(sessionId), { once: true });
    return read(sessionId, request).then(({ snapshot }) => {
      if (!snapshot) return snapshot;
      if (!catalogSourceSnapshot(this)) publishCatalogFixture(this, {});
      return { ...(snapshot as TimelineSnapshot), source: this.identity?.daemonInstanceId, observation: confirmationFixture(1) };
    });
  };
}

export const confirmationFixture = (revision: number) => [revision, `${"a".repeat(64)}:0`] as const;
