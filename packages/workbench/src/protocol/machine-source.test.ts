import { describe, expect, it, vi } from "vitest";

import { sameMachine, MachineConnections } from "./machine-connections";
import { MachineSummaryDirectory, readWorkspaceHistory } from "../workspace/directory";
import type { Client } from "./client";
import type { Target } from "./target";

describe("machine source identity", () => {
  it("keeps a route whose name equals a different source's device ID", async () => {
    const targets: Target[] = [
      { id: "shared-spelling", label: "Route only", kind: "remote" },
      { id: "paired-route", deviceHandle: "shared-spelling", label: "Paired", kind: "remote" },
    ];
    const pool = new MachineConnections({
      targets: async () => targets,
      openTarget: async () => { throw new Error("an unopened directory should not dial"); },
    });
    const directory = new MachineSummaryDirectory(pool);
    const initial = directory.snapshot();
    expect(directory.snapshot()).toBe(initial);
    try {
      const result = await directory.refresh({ sourceIds: new Set() });
      expect(result.sources.map(row => row.target.id)).toEqual(["shared-spelling", "paired-route"]);
      expect(directory.snapshot()).toBe(result);
      expect(directory.value).toBe(result);
    } finally {
      directory.close();
      pool.close();
    }
  });

  it("cancels a project read while its directory source is still arriving", async () => {
    const readScope = vi.fn();
    const client = { readScope } as unknown as Client;
    const controller = new AbortController();
    const ready = readWorkspaceHistory(client, "project", true, controller.signal);
    controller.abort();
    await expect(ready).rejects.toMatchObject({ name: "AbortError" });
    expect(readScope).not.toHaveBeenCalled();
  });

  it("separates changed fingerprints while recognizing two routes to the same peer", () => {
    const first: Target = { id: "a", label: "A", kind: "remote", deviceHandle: "m", fingerprint: "first" };
    expect(sameMachine(first, { ...first, id: "b" })).toBe(true);
    expect(sameMachine(first, { ...first, fingerprint: "replacement" })).toBe(false);
  });
});
