import { act } from "../../framework/public.ts";
import type { Settings } from "@genehub/proto";
import { defineJourney, hideHostAgentClis, seedScriptAgentRuntime } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.custom-provider",
    title: "A provider the user adds works like the ones we ship",
    oracle: "The already open Agent catalog shows the new provider after saving the key; removing it clears its models while built-in entries remain protected",
    catches: ["custom provider never reaches the picker"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 25_000,
    timeoutMs: 75_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client"],
  },
  async (t) => {
    // agent.list starts the built-in script Agents: give them the declared
    // Python instead of a download, and none of this machine's own CLIs.
    seedScriptAgentRuntime(t.env);
    hideHostAgentClis(t.env);
    const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
    const catalog = t.flows.branches.recordAgentPushes(opened.client);
    const hasModel = () => catalog.lists.at(-1)?.some(agent => agent.id === "genet" &&
      agent.catalog.models.some(model => model.label.startsWith("公司内网:"))) ?? false;
    try {
      await t.flows.main.configureMockProvider(opened.client, opened.mock);
      await t.tools.waitUntil(() => catalog.lists.some(agents => agents.some(agent => agent.id === "genet")), 10_000);
      t.assertions.assert(!hasModel(), "the custom provider already appeared before saving");
      const saved = await act(opened.client, "settings.provider", {
          operation: "set",
          providerId: "inhouse",
          apiKey: "sk-inhouse",
          baseUrl: opened.mock.origin,
          label: "公司内网",
          dialect: "openai",
          models: null,
        });
      t.assertions.assert(saved?.type === "ack", `setProvider returned ${saved?.type}`);
      const added = saved?.type === "ack" ? (await opened.client.readObject<Settings>("settings")).providers.find((item) => item.id === "inhouse") : undefined;
      t.assertions.assert(Boolean(added?.custom), "only ours are built in");
      t.assertions.assert(added?.label === "公司内网", `label ${added?.label}`);
      t.assertions.assert((added?.models.length ?? 0) > 0, "it was asked and it answered");
      await t.tools.waitUntil(hasModel, 15_000);
      await act(opened.client, "settings.provider", { operation: "forget",  providerId: "inhouse" });
      await t.tools.waitUntil(() => !hasModel(), 15_000);
      const after = await opened.client.readObject<Settings>("settings");
      t.assertions.assert(
        Array.isArray(after.providers) && !after.providers.some((item) => item.id === "inhouse"),
        "an added provider could not be removed",
      );
      await t.assertions.expectProtocolCode(
        () => act(opened.client, "settings.provider", { operation: "forget",  providerId: "deepseek" }),
        "badRequest",
      );
    } finally {
      catalog.stop();
      opened.client.close();
      opened.daemon.stop();
      await opened.mock.stop();
    }
  },
);
