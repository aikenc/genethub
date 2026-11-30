import { act } from "../../framework/public.ts";
import type { SessionSnapshot, Settings } from "@genehub/proto";
import { defineJourney, hideHostAgentClis, seedScriptAgentRuntime } from "../../framework/public.ts";

defineJourney(
  {
    id: "journey.session.custom-provider",
    title: "A provider the user adds works like the ones we ship",
    oracle: "The open Agent catalog shows the new provider after saving the key, both supported streaming dialects complete a turn, and removing a provider clears its models while built-in entries remain protected",
    catches: ["custom provider never reaches the picker", "a configured streaming dialect loses text or fails to finish a turn"],
    tags: ["core", "session", "parity"],
    llm: { default: "mock" },
    expectedDurationMs: 25_000,
    timeoutMs: 75_000,
    surfaces: ["daemon", "workbench-client"],
    productInterfaces: ["@genehub/workbench/client", "session.send", "session.history"],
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
      t.assertions.assert(saved === null, `setProvider returned ${JSON.stringify(saved)}`);
      const added = saved === null ? (await opened.client.readScope<Settings>("settings")).providers.find((item) => item.id === "inhouse") : undefined;
      t.assertions.assert(Boolean(added?.custom), "only ours are built in");
      t.assertions.assert(added?.label === "公司内网", `label ${added?.label}`);
      t.assertions.assert((added?.models.length ?? 0) > 0, "it was asked and it answered");
      await t.tools.waitUntil(hasModel, 15_000);

      await act(opened.client, "settings.provider", {
        operation: "set", providerId: "inhouse-anthropic", apiKey: "sk-test",
        baseUrl: opened.mock.origin, label: "内网消息", dialect: "anthropic", models: ["mock-llm"],
      });
      const endpoints = [
        ["inhouse", "/chat/completions"],
        ["inhouse-anthropic", "/v1/messages"],
      ] as const;
      const preferences = (await opened.client.readScope<Settings>("settings")).agentPreferences;
      await act(opened.client, "settings.setAgentPreferences", {
        runtimes: preferences?.runtimes ?? {},
        selectedTags: preferences?.selectedTags,
        modelProfiles: [
          ...preferences?.modelProfiles ?? [],
          ...endpoints.map(([provider]) => ({
            agentId: "genet", modelId: `${provider}/mock-llm`, tags: ["Flash"], cost: "low" as const,
          })),
        ],
      });
      for (const [provider, endpoint] of endpoints) {
        const sessionId = await t.flows.main.createAgentSession(opened.client, {
          workspaceId: opened.workspaceId, agentId: "genet", modelId: `${provider}/mock-llm`,
        });
        const events = await t.flows.main.attachEventLog(opened.client, sessionId);
        const response = `来自 ${provider} 的流式回答`;
        const firstCall = opened.mock.calls.length;
        opened.mock.script({ text: response, splitUtf8: true });
        await t.flows.main.sendPrompt(opened.client, sessionId, "Confirm the stream is working.");
        await t.tools.waitUntil(() => events.some(event => event.type === "turnCompleted" || event.type === "turnFailed"), 20_000);
        t.assertions.assert(events.some(event => event.type === "turnCompleted"), `${provider} failed its streamed turn`);
        const history = await opened.client.readScope<SessionSnapshot>("session.history", { sessionId });
        t.assertions.assert(history.items.some(item => item.type === "assistantMessage" && item.text === response),
          `${provider} lost its streamed text`);
        t.assertions.assert(opened.mock.calls.slice(firstCall).some(call => call.path.endsWith(endpoint)),
          `${provider} used the wrong streaming endpoint`);
      }
      await act(opened.client, "settings.provider", { operation: "forget",  providerId: "inhouse" });
      await t.tools.waitUntil(() => !hasModel(), 15_000);
      const after = await opened.client.readScope<Settings>("settings");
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
