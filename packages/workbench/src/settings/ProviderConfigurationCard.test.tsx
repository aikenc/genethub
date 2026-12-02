import type { PermissionRequest } from "@genehub/proto";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";

import type { Client } from "../protocol/client";
import { useWorkbench } from "../session/store";
import { ProviderConfigurationCard } from "./ProviderConfigurationCard";

it("keeps an entered provider credential on its original source", async () => {
  const exchange = vi.fn();
  const readScope = vi.fn(async (scope: string) => scope === "provider.receipt"
    ? { state: "pending", keyRequired: true }
    : { principalType: "localUser" });
  const connection = {
    identity: { daemonInstanceId: "original" },
    act: exchange,
    readScope,
  };
  const request: PermissionRequest = {
    id: "provider-op", kind: "providerConfiguration", title: "模型配置", options: [],
  };
  const previous = useWorkbench.getState();
  useWorkbench.setState({
    client: connection as unknown as Client, activeSessionId: "original-session", connection: "ready",
  });
  const view = render(<ProviderConfigurationCard request={request} sessionId="original-session" />);
  try {
    const input = screen.getByLabelText("Provider API Key");
    await waitFor(() => expect(input).toBeEnabled());
    fireEvent.change(input, { target: { value: "fake-provider-key" } });
    const submit = screen.getByRole("button", { name: "保存并验证" });
    expect(submit).toBeEnabled();

    connection.identity.daemonInstanceId = "replacement";
    await act(async () => { fireEvent.click(submit); });
    expect(exchange).not.toHaveBeenCalled();
    expect(readScope).toHaveBeenCalledWith(
      "provider.receipt", { sessionId: "original-session", actionId: "op" },
    );
  } finally {
    view.unmount();
    useWorkbench.setState(previous, true);
  }
});
