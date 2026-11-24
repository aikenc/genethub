import { describe, expect, it, vi } from "vitest";

import { rememberMachine } from "../devices/machines";
import { browserHost, detectHost } from "./index";

describe("finding the machine to connect to", () => {
  it("reads the endpoint out of the fragment, where it stays out of server logs", async () => {
    const host = browserHost({
      hash:
        "#endpoint=" +
        encodeURIComponent(
          "wss://hub.example.com/fabric/v2?ticket=client-abc&route=machine-abc",
        ),
    });
    const endpoint = await host.endpoint();
    expect(endpoint?.via).toBe("relay");
    expect(endpoint?.url).toContain("ticket=client-abc");
  });

  it("calls a direct address direct, rather than labelling everything relayed", async () => {
    const host = browserHost({
      hash: "#endpoint=" + encodeURIComponent("ws://192.168.1.9:7777/ws"),
    });
    expect((await host.endpoint())?.via).toBe("lan");
  });

  it("returns nothing when there is no endpoint, so the app can say so", async () => {
    expect(await browserHost({ hash: "" }).endpoint()).toBeNull();
  });

  it("reloads the path's paired machine after shared navigation leaves an older fragment", async () => {
    const previous = window.location.pathname + window.location.search + window.location.hash;
    const stored = Object.entries(localStorage);
    try {
      localStorage.clear();
      for (const id of ["m_aaaaaaaa11111111", "m_bbbbbbbb22222222"]) rememberMachine({ machineId: id, name: id, fingerprint: id, endpoint: `ws://127.0.0.1/${id}`, deviceId: `d_${id}`, secret: "property-fixture", pairedAt: "2026-11-07" });
      window.history.replaceState(null, "", "/m-bbbbbbbb");
      const endpoint = await browserHost({ hash: "#endpoint=" + encodeURIComponent("ws://127.0.0.1/m_aaaaaaaa11111111") }).endpoint();
      expect(endpoint?.url).toBe("ws://127.0.0.1/m_bbbbbbbb22222222");
    } finally { localStorage.clear(); for (const [key, value] of stored) localStorage.setItem(key, value); window.history.replaceState(null, "", previous); }
  });

  it("stays an ordinary browser even when displayed inside a native WebView", () => {
    vi.stubGlobal("window", {});
    expect(detectHost().kind).toBe("browser");

    const invoke = vi.fn();
    vi.stubGlobal("window", { __TAURI__: { core: { invoke } } });
    expect(detectHost().kind).toBe("browser");
    expect(invoke).not.toHaveBeenCalled();
    vi.unstubAllGlobals();
  });
});
