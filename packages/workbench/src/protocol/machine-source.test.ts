import { describe, expect, it, vi } from "vitest";

import { sameMachine, MachineConnections } from "./machine-connections";
import { catalogSourceSnapshot, MachineSummaryDirectory, observeCatalogSource, readWorkspaceHistory } from "../workspace/directory";
import type { Client } from "./client";
import type { Target } from "./target";
import { readSessionPage } from "./scopes";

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

  it("does not read or restore a source's history after its directory is denied", async () => {
    const target: Target = { id: "machine", label: "Machine", kind: "remote" };
    const request = { workspaceId: "project", cursor: null, limit: 10 };
    let finishRead!: (rows: unknown) => void;
    const late = new Promise(resolve => { finishRead = resolve; });
    const response = [{ rows: [], workspaceId: "project", catalogRevision: 1 }];
    const readScope = vi.fn(() => late);
    let revoke!: () => void;
    const client = {
      connectionState: "ready",
      onStateChange: () => () => {},
      setDataChannelEnabled() {}, setRtcEnabled() {}, close() {},
      watchScope: vi.fn((_scope, options: { onUnavailable(error: unknown): void }) => {
        revoke = () => options.onUnavailable({ code: "unauthorized" });
        return { ready: async () => {}, subscribe: () => () => {}, refresh: async () => {} };
      }),
      readScope,
    } as unknown as Client;
    const pool = new MachineConnections({
      targets: async () => [target],
      openTarget: async () => ({ url: "ws://machine", via: "relay", label: target.label }),
    }, { connect: () => client });
    const directory = new MachineSummaryDirectory(pool);
    const published = vi.fn();
    const stop = observeCatalogSource(client, published);
    try {
      await directory.refresh();
      const read = readSessionPage(client, request, false);
      const rejected = read.catch(error => error);
      expect(readScope).toHaveBeenCalledTimes(1);
      revoke();
      expect(client.connectionState).toBe("ready");
      expect(published).toHaveBeenLastCalledWith(expect.objectContaining({ state: "denied", sessions: [] }));
      expect(catalogSourceSnapshot(client)).toMatchObject({ state: "denied", sessions: [], workspaces: [] });

      const blocked = readSessionPage(client, request, false).catch(error => error);
      expect(readScope).toHaveBeenCalledTimes(1);
      expect(await blocked).toMatchObject({ name: "AbortError" });
      await expect(readWorkspaceHistory(client, "project", true, new AbortController().signal)).rejects.toThrow("目录读取未完成");
      finishRead(response);
      expect(await rejected).toMatchObject({ name: "AbortError" });
    } finally {
      finishRead(response);
      await late;
      stop();
      directory.close();
      pool.close();
    }
  });

  it("separates changed fingerprints while recognizing two routes to the same peer", () => {
    const first: Target = { id: "a", label: "A", kind: "remote", deviceHandle: "m", fingerprint: "first" };
    expect(sameMachine(first, { ...first, id: "b" })).toBe(true);
    expect(sameMachine(first, { ...first, fingerprint: "replacement" })).toBe(false);
  });
});
