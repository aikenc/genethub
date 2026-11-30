import type { AgentInfo, AgentSelectionPreferences } from "@genehub/proto";
import { describe, expect, it } from "vitest";

import {
  IMAGE_TAG,
  VIDEO_TAG,
  availableAgentTags,
  configuredMediaInputSupport,
  inferredModelProfile,
  normalizeAgentPreferences,
  normalizeGroupedTags,
  resolveAgentRuntime,
  resolveTagRoute,
  tagMediaInputSupport,
  toggleGroupedTag,
  withModelProfile,
  withoutModelProfile,
  withRuntimePreference,
  withSelectedTags,
  withTagGroups,
} from "./capability-preferences";
import { resolveRuntimeSelection } from "./runtime-selection";

function agent(overrides: Partial<AgentInfo> = {}): AgentInfo {
  return {
    id: "codex",
    label: "Codex",
    builtin: true,
    probe: { state: "ready" },
    capabilities: {
      interrupt: true,
      setModel: true,
      setEffort: true,
      setFast: true,
      setMode: true,
      permissions: true,
      resume: true,
      fork: true,
      attachments: true,
    },
    catalog: {
      models: [
        {
          id: "text",
          label: "Text",
          reasoning: true,
          efforts: ["low", "medium", "high", "xhigh"],
          inputModalities: [],
          supportsFast: false,
        },
        {
          id: "vision-pro",
          label: "Vision Pro",
          reasoning: true,
          efforts: ["low", "medium", "high"],
          inputModalities: ["image"],
          supportsFast: false,
        },
        {
          id: "video-flush",
          label: "Video Flash",
          reasoning: true,
          efforts: ["medium", "high"],
          inputModalities: ["video"],
          supportsFast: false,
        },
      ],
      modes: [
        { id: "read-only", label: "Read only" },
        { id: "full-access", label: "Full access" },
      ],
      commands: [],
      defaultModel: "text",
      defaultMode: "read-only",
      defaultEffort: "medium",
    },
    ...overrides,
  };
}

describe("machine-global Agent tag routing", () => {
  it("starts and displays sessions with the same confirmed runtime axis defaults", () => {
    const values = [{ id: "small", label: "Small" }, { id: "large", label: "Large" }];
    const current = agent({
      catalog: {
        ...agent().catalog,
        runtimeAxes: [
          { id: "existing", label: "Existing", defaultValue: "small", values },
          { id: "obsolete", label: "Obsolete", defaultValue: "large", values },
          { id: "fallback", label: "Fallback", defaultValue: "removed", values },
          { id: "empty", label: "Empty", values: [] },
        ],
      },
    });
    const runtimeValues = { existing: "large", obsolete: "removed", unavailable: "large" };
    const preferences = withRuntimePreference(
      normalizeAgentPreferences(undefined, [current]), current.id, { runtimeValues },
    );
    const displayed = resolveRuntimeSelection({
      agents: [current], agentId: current.id, modelId: null, modeId: null, effortId: null, runtimeValues,
    });
    expect(displayed.runtimeValues).toEqual({ existing: "large", obsolete: "large", fallback: "small" });
    expect(resolveAgentRuntime(preferences, current)?.runtimeValues).toEqual(displayed.runtimeValues);
  });

  it("materializes the first three exact Agent + model rows and infers deterministic defaults", () => {
    const preferences = normalizeAgentPreferences(undefined, [agent()]);
    expect(preferences.selectedTags).toEqual(["Flash"]);
    expect(preferences.modelProfiles).toEqual([
      { agentId: "codex", modelId: "text", tags: ["Flash"], cost: "medium" },
      {
        agentId: "codex",
        modelId: "vision-pro",
        tags: ["Pro", IMAGE_TAG],
        cost: "medium",
      },
      {
        agentId: "codex",
        modelId: "video-flush",
        tags: ["Flash", VIDEO_TAG],
        cost: "low",
      },
    ]);
  });

  it("filters auto and adds further models only when the Human asks", () => {
    const rich = agent({
      catalog: {
        ...agent().catalog,
        models: [
          { id: "provider/auto", label: "Auto Select", reasoning: true, efforts: [], supportsFast: false },
          ...[1, 2, 3, 4, 5].map((index) => ({
            id: `m${index}`,
            label: `Model ${index}`,
            reasoning: true,
            efforts: [] as string[],
            supportsFast: false,
          })),
        ],
      },
    });
    const initial = normalizeAgentPreferences(undefined, [rich]);
    expect(initial.modelProfiles?.map((profile) => profile.modelId)).toEqual(["m1", "m2", "m3"]);

    const fourth = rich.catalog.models.find((model) => model.id === "m4")!;
    const saved = withModelProfile(initial, inferredModelProfile(rich, fourth));
    expect(normalizeAgentPreferences(saved, [rich]).modelProfiles?.map((profile) => profile.modelId))
      .toEqual(["m1", "m2", "m3", "m4"]);

    const staleOnly = { ...saved, modelProfiles: [inferredModelProfile(rich, fourth)] };
    const changedCatalog = {
      ...rich,
      catalog: { ...rich.catalog, models: rich.catalog.models.filter((model) => model.id !== "m4") },
    };
    expect(normalizeAgentPreferences(staleOnly, [changedCatalog]).modelProfiles).toEqual([]);
  });

  it("keeps an Agent disabled after its last model is removed and re-enables it on add", () => {
    const current = agent();
    let preferences = normalizeAgentPreferences(undefined, [current]);
    for (const profile of [...(preferences.modelProfiles ?? [])]) {
      preferences = withoutModelProfile(preferences, profile.agentId, profile.modelId);
    }

    expect(preferences.modelProfiles).toEqual([]);
    expect(preferences.disabledAgentIds).toEqual(["codex"]);
    expect(normalizeAgentPreferences(preferences, [current]).modelProfiles).toEqual([]);

    preferences = withModelProfile(
      preferences,
      { ...inferredModelProfile(current, current.catalog.models[0]!), displayName: "主模型" },
    );
    expect(preferences.disabledAgentIds).toEqual([]);
    expect(normalizeAgentPreferences(preferences, [current]).modelProfiles).toEqual([
      expect.objectContaining({ modelId: "text", displayName: "主模型" }),
    ]);
  });

  it("does not materialize or retain model rows for an inactive Agent", () => {
    const inactive = agent({
      id: "inactive",
      label: "Inactive",
      probe: { state: "notInstalled" },
    });
    const stored: AgentSelectionPreferences = {
      selectedTags: ["Flash"],
      modelProfiles: [
        { agentId: "inactive", modelId: "text", tags: ["Flash"], cost: "medium" },
      ],
      runtimes: {},
    };

    expect(normalizeAgentPreferences(undefined, [inactive]).modelProfiles).toEqual([]);
    expect(normalizeAgentPreferences(stored, [inactive]).modelProfiles).toEqual([]);
  });

  it("enforces one tag per built-in or custom group for ownership and filters", () => {
    let preferences = normalizeAgentPreferences(undefined, [agent()]);
    preferences = withTagGroups(preferences, [
      { id: "speed", label: "速度", tags: ["快", "稳"] },
      { id: "builtin-intelligence", label: "冲突", tags: ["坏"] },
    ]);
    expect(preferences.tagGroups?.map((group) => group.id)).toEqual(["speed"]);
    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "text",
      tags: ["Max", "Pro", "快", "稳"],
      cost: "medium",
    });
    expect(preferences.modelProfiles?.find((profile) => profile.modelId === "text")?.tags)
      .toEqual(["Max", "快"]);
    expect(toggleGroupedTag(["Pro", "稳"], "Max", preferences)).toEqual(["稳", "Max"]);
    expect(normalizeGroupedTags(["Max", "Flash", "快", "稳"], preferences))
      .toEqual(["Max", "快"]);
  });

  it("treats a saved Flush tier as Flash so the picker still lists those models", () => {
    const stored: AgentSelectionPreferences = {
      selectedTags: ["Flush"],
      modelProfiles: [
        { agentId: "codex", modelId: "text", tags: ["Flush"], cost: "medium" },
        { agentId: "codex", modelId: "video-flush", tags: ["Flush", VIDEO_TAG], cost: "low" },
      ],
      runtimes: {},
    };
    const preferences = normalizeAgentPreferences(stored, [agent()]);
    expect(preferences.selectedTags).toEqual(["Flash"]);
    expect(preferences.modelProfiles?.map((profile) => profile.tags)).toEqual([
      ["Flash"],
      ["Flash", VIDEO_TAG],
    ]);
    expect(resolveTagRoute(preferences, ["Flash"], [agent()])?.modelId).toBe("video-flush");
  });

  it("matches every requested tag and picks the available route with the lowest live cost", () => {
    let preferences = normalizeAgentPreferences(undefined, [agent()]);
    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "text",
      tags: ["Flash", "我的标签"],
      cost: "high",
    });
    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "video-flush",
      tags: ["Flash", "我的标签", VIDEO_TAG],
      cost: "veryLow",
    });

    expect(resolveTagRoute(preferences, ["Flash", "我的标签"], [agent()])?.modelId).toBe(
      "video-flush",
    );
    expect(resolveTagRoute(preferences, ["Flash", "不存在"], [agent()])).toBeNull();

    const unavailable = agent({ probe: { state: "unavailable", reason: "offline" } });
    expect(resolveTagRoute(preferences, ["Flash"], [unavailable])).toBeNull();
  });

  it("re-evaluates changed costs instead of preserving a previous route", () => {
    let preferences = normalizeAgentPreferences(undefined, [agent()]);
    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "text",
      tags: ["Flash"],
      cost: "veryLow",
    });
    expect(resolveTagRoute(preferences, ["Flash"], [agent()])?.modelId).toBe("text");

    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "text",
      tags: ["Flash"],
      cost: "veryHigh",
    });
    expect(resolveTagRoute(preferences, ["Flash"], [agent()])?.modelId).toBe("video-flush");
  });

  it("defaults runtime controls high and unrestricted, then remembers the last valid choice", () => {
    const initial = withModelProfile(normalizeAgentPreferences(undefined, [agent()]), {
      agentId: "codex",
      modelId: "text",
      tags: ["Flash"],
      cost: "veryLow",
    });
    expect(resolveTagRoute(initial, ["Flash"], [agent()])).toMatchObject({
      effortId: "high",
      modeId: "full-access",
    });
    const remembered = withRuntimePreference(initial, "codex", {
      effortId: "xhigh",
      modeId: "read-only",
    });
    expect(resolveTagRoute(remembered, ["Flash"], [agent()])).toMatchObject({
      effortId: "xhigh",
      modeId: "read-only",
    });
  });

  it("uses the upper-middle effort when an Agent has no canonical high tier", () => {
    const custom = agent({
      catalog: {
        ...agent().catalog,
        models: [
          {
            id: "text",
            label: "Text",
            reasoning: true,
            efforts: ["low", "medium", "xhigh", "max"],
            supportsFast: false,
          },
        ],
      },
    });
    expect(
      resolveTagRoute(normalizeAgentPreferences(undefined, [custom]), ["Flash"], [custom])
        ?.effortId,
    ).toBe("xhigh");
  });

  it("derives media affordances from all matching candidates, not from the current route", () => {
    let preferences = normalizeAgentPreferences(undefined, [agent()]);
    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "vision-pro",
      tags: ["Flash", IMAGE_TAG],
      cost: "high",
    });
    expect(tagMediaInputSupport(preferences, ["Flash"], [agent()])).toEqual({
      image: true,
      video: true,
    });
    expect(resolveTagRoute(preferences, ["Flash", IMAGE_TAG], [agent()])?.modelId).toBe(
      "vision-pro",
    );
  });

  it("takes media affordances from the confirmed catalog regardless of model name", () => {
    const defaultAgent = agent();
    const model = defaultAgent.catalog.models[0]!;
    const routed = agent({
      catalog: {
        ...defaultAgent.catalog,
        models: [
          { ...model, id: "qwen/qwen3-vl-plus", label: "Known vision family", inputModalities: undefined },
          { ...model, id: "private/in-house-1", label: "In house", inputModalities: ["image"] },
        ],
      },
    });
    const preferences = normalizeAgentPreferences(undefined, [routed]);
    expect(configuredMediaInputSupport(preferences, routed.id, "qwen/qwen3-vl-plus")).toEqual({ image: false, video: false });
    expect(configuredMediaInputSupport(preferences, routed.id, "private/in-house-1")).toEqual({ image: true, video: false });
    expect(resolveTagRoute(preferences, ["Flash", IMAGE_TAG], [routed])?.modelId).toBe("private/in-house-1");
  });

  it("treats unknown third-party modalities as unsupported until the user tags them", () => {
    const external = agent({
      id: "third-party",
      builtin: false,
      catalog: {
        ...agent().catalog,
        models: [{ id: "opaque", label: "Opaque", reasoning: true, efforts: [], supportsFast: false }],
        defaultModel: "opaque",
      },
    });
    const defaults = normalizeAgentPreferences(undefined, [external]);
    expect(configuredMediaInputSupport(defaults, external.id, "opaque")).toEqual({ image: false, video: false });
    const configured = withModelProfile(defaults, {
      agentId: "third-party",
      modelId: "opaque",
      tags: ["Flash", IMAGE_TAG],
      cost: "medium",
    });
    expect(configuredMediaInputSupport(configured, external.id, "opaque")).toEqual({ image: true, video: false });
    expect(resolveTagRoute(configured, ["Flash", IMAGE_TAG], [external])?.agent.id).toBe(
      "third-party",
    );
  });

  it("keeps multiple models from the same Agent and custom tags as independent rows", () => {
    let preferences = normalizeAgentPreferences(undefined, [agent()]);
    preferences = withModelProfile(preferences, {
      agentId: "codex",
      modelId: "text",
      tags: ["Max", "私有"],
      cost: "veryHigh",
    });
    preferences = withSelectedTags(preferences, ["max", "私有", "MAX"]);
    expect(preferences.modelProfiles?.filter((row) => row.agentId === "codex")).toHaveLength(3);
    expect(preferences.selectedTags).toEqual(["Max", "私有"]);
    expect(availableAgentTags(preferences)).toContain("私有");
  });

  it("supports Ultra and Mini intelligence tiers in Ultra/Max/Pro/Flash/Mini order while keeping existing settings intact", () => {
    const existing: AgentSelectionPreferences = {
      runtimes: {},
      selectedTags: ["Pro"],
      modelProfiles: [
        { agentId: "codex", modelId: "text", tags: ["Pro"], cost: "medium" },
      ],
    };
    const normalized = normalizeAgentPreferences(existing, [agent()]);
    expect(normalized.selectedTags).toEqual(["Pro"]);
    expect(normalized.modelProfiles?.[0]?.tags).toEqual(["Pro"]);
    expect(availableAgentTags(normalized).slice(0, 5)).toEqual([
      "Ultra",
      "Max",
      "Pro",
      "Flash",
      "Mini",
    ]);
    expect(toggleGroupedTag(["Pro"], "Ultra", normalized)).toEqual(["Ultra"]);
    expect(toggleGroupedTag(["Ultra"], "Mini", normalized)).toEqual(["Mini"]);
    expect(normalizeGroupedTags(["ultra", "mini"], normalized)).toEqual(["Ultra"]);
  });
});
