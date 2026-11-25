import type { TimelineStreamRequest } from "../protocol/client";

export function fixtureTimeline(
  read: (sessionId: string, handlers: TimelineStreamRequest) => Promise<{ snapshot?: unknown }>,
  closed?: (sessionId: string) => unknown,
  other?: (request: any, ...options: any[]) => unknown,
) {
  return (request: TimelineStreamRequest, ...options: unknown[]) => {
    if (!("timeline" in request)) return other?.(request, ...options);
    const { timeline: { sessionId }, signal } = request;
    signal?.throwIfAborted();
    if (closed) signal?.addEventListener("abort", () => closed(sessionId), { once: true });
    return read(sessionId, request).then(({ snapshot }) => snapshot);
  };
}
