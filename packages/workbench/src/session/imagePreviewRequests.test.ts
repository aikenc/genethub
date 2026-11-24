import { describe, expect, it, vi } from "vitest";

import { fetchPreview, type AssetPreviewResult } from "../protocol/asset-preview";
import type { Client } from "../protocol/client";
import { loadSessionImage } from "./imagePreviewRequests";

vi.mock("../protocol/asset-preview", () => ({ fetchPreview: vi.fn() }));

describe("session image requests", () => {
  it("shares a simultaneous thumbnail read without cancelling the remaining viewer", async () => {
    let complete: ((value: AssetPreviewResult) => void) | undefined;
    const preview = vi.mocked(fetchPreview).mockImplementation((_client, _workspace, _path, _tier, signal) =>
      new Promise<AssetPreviewResult>(resolve => {
        complete = resolve;
        expect(signal?.aborted).toBe(false);
      }),
    );
    const client = {} as Client;
    const firstAbort = new AbortController();
    const first = loadSessionImage(client, "workspace", "r_root/picture.png", firstAbort.signal);
    const second = loadSessionImage(client, "workspace", "r_root/picture.png");
    expect(preview).toHaveBeenCalledTimes(1);
    expect(preview).toHaveBeenCalledWith(client, "workspace", "r_root/picture.png", "image-128", expect.any(AbortSignal));
    firstAbort.abort();
    expect(await first).toBeNull();
    const sharedSignal = preview.mock.calls[0]![4]!;
    expect(sharedSignal.aborted).toBe(false);
    complete?.({
      metadata: { kind: "image", mediaType: "image/png", sourceBytes: 3, version: "a".repeat(32) },
      bytes: new Uint8Array([1, 2, 3]),
      transfer: { transport: "websocket", responseBytes: 3, elapsedMs: 2, firstByteMs: 1, transferMs: 1,
        averageBytesPerSecond: 3000, chunkCount: 1, largestChunkBytes: 3 },
    });
    expect(await second).toEqual({ mediaType: "image/png", bytes: new Uint8Array([1, 2, 3]) });
  });
});
