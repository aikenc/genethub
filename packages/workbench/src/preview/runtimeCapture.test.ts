import { afterEach, describe, expect, it, vi } from "vitest";

import { FrameCaptureRequests, restrictTrackToElement } from "./runtimeCapture";

describe("Preview pixel capture capability routing", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("prefers Element Capture for compositor-accurate iframe pixels", async () => {
    const restriction = { kind: "restriction" };
    const restrictTo = vi.fn().mockResolvedValue(undefined);
    const cropTo = vi.fn().mockResolvedValue(undefined);
    const fromRestriction = vi.fn().mockResolvedValue(restriction);
    const fromCrop = vi.fn().mockResolvedValue({ kind: "crop" });
    vi.stubGlobal("RestrictionTarget", { fromElement: fromRestriction });
    vi.stubGlobal("CropTarget", { fromElement: fromCrop });

    const target = document.createElement("iframe");
    const mode = await restrictTrackToElement(
      { restrictTo, cropTo } as unknown as MediaStreamTrack,
      target,
    );

    expect(mode).toBe("element");
    expect(fromRestriction).toHaveBeenCalledWith(target);
    expect(restrictTo).toHaveBeenCalledWith(restriction);
    expect(cropTo).not.toHaveBeenCalled();
  });

  it("falls back to Region Capture when Element Capture rejects the target", async () => {
    const crop = { kind: "crop" };
    const restrictTo = vi.fn().mockRejectedValue(new DOMException("ineligible"));
    const cropTo = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("RestrictionTarget", {
      fromElement: vi.fn().mockResolvedValue({ kind: "restriction" }),
    });
    vi.stubGlobal("CropTarget", { fromElement: vi.fn().mockResolvedValue(crop) });

    const mode = await restrictTrackToElement(
      { restrictTo, cropTo } as unknown as MediaStreamTrack,
      document.createElement("iframe"),
    );

    expect(mode).toBe("region");
    expect(cropTo).toHaveBeenCalledWith(crop);
  });

  it("returns no unsafe crop mode when browser target APIs are absent", async () => {
    const mode = await restrictTrackToElement(
      {} as MediaStreamTrack,
      document.createElement("iframe"),
    );

    expect(mode).toBeNull();
  });
});

describe("Preview frame capture requests", () => {
  const origin = "https://preview.example";
  const messages = { unavailable: "missing frame", timedOut: "capture expired" };
  afterEach(() => vi.useRealTimers());

  it("accepts only the matching capture kind and request id", async () => {
    const captures = new FrameCaptureRequests();
    const postMessage = vi.fn();
    const decode = vi.fn((value: unknown) => String(value));
    const dom = captures.request({ postMessage }, origin, "snapshot-dom", { ...messages, decode });
    const pixels = captures.request({ postMessage }, origin, "snapshot-render", {
      ...messages, renderer: "renderer source", decode,
    });
    const domId = postMessage.mock.calls[0]![0].requestId;
    const pixelId = postMessage.mock.calls[1]![0].requestId;

    expect(postMessage).toHaveBeenLastCalledWith(expect.objectContaining({
      command: "snapshot-render", renderer: "renderer source",
    }), origin);
    captures.receive("render-snapshot", domId, "wrong kind");
    captures.receive("dom-snapshot", "replayed-request", "stale");
    expect(decode).not.toHaveBeenCalled();

    captures.receive("render-snapshot", pixelId, "pixels");
    captures.receive("dom-snapshot", domId, "html");
    await expect(Promise.all([dom, pixels])).resolves.toEqual(["html", "pixels"]);
  });

  it("withdraws cancelled and expired requests before any late response can be decoded", async () => {
    vi.useFakeTimers();
    const captures = new FrameCaptureRequests();
    const postMessage = vi.fn();
    const decode = vi.fn((value: unknown) => value);
    const cancelled = expect(captures.request({ postMessage }, origin, "snapshot-dom", { ...messages, decode }))
      .rejects.toThrow("frame closed");
    const cancelledId = postMessage.mock.calls[0]![0].requestId;
    captures.cancel("frame closed");
    await cancelled;

    const expired = expect(captures.request({ postMessage }, origin, "snapshot-render", { ...messages, decode }))
      .rejects.toThrow("capture expired");
    const expiredId = postMessage.mock.calls[1]![0].requestId;
    await vi.advanceTimersByTimeAsync(15_000);
    await expired;
    captures.receive("dom-snapshot", cancelledId, "late html");
    captures.receive("render-snapshot", expiredId, "late pixels");
    expect(decode).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });
});
