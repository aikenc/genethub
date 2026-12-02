import type { SpeechRuntimeStatus, SpeechSettings, UpdateStatus } from "@genehub/proto";
import { useCallback, useEffect, useState, useSyncExternalStore, type ReactNode } from "react";

import { AccessSettings } from "./AccessSettings";
import { FileAccessSettings } from "./FileAccessSettings";
import { AgentConfigEntry } from "../agents/AgentConfigEntry";
import { BUILD, PRODUCT_VERSION } from "../build";
import { CHANNEL, type BuildIdentity } from "../channel";
import type { Endpoint, Host } from "../host";
import { Pairing } from "../hub/Pairing";
import type { ActionArgs, RtcFailure, RtcState } from "../protocol/client";
import { useAction, usePendingAction, useScope } from "../protocol/scopes";
import { requestHubClaim, useHubClaim, useUpdateCheck, useWorkbench, useWorkbenchAction } from "../session/store";
import { UI_SCALE_OPTIONS, useUiScale } from "../theme/scale";
import { THEME_OPTIONS, useTheme } from "../theme/store";
import { readRtcEnabled, writeRtcEnabled } from "./rtc";

const OFFICIAL_RELEASES = "https://github.com/aikenc/genethub/releases";
const QWEN3_ASR_DOCS = "https://github.com/QwenLM/Qwen3-ASR";
const SPEECH_ADAPTER_DOCS = "https://github.com/aikenc/genethub/blob/main/docs/speech-runtime-adapter.md";

type SpeechInput = ActionArgs<"speech.settings.setQwen3"> & { stubEnabled: boolean };

export function SettingsPanel({ host, endpoint }: { host: Host; endpoint?: Endpoint | null }) {
  const { probeSpeechRuntime, claimLink, client, activeWorkspaceId } = useWorkbench();
  const settings = useScope(client, "settings");
  const setSpeechQwen3 = useWorkbenchAction("speech.settings.setQwen3");
  const hub = useScope(client, "hub-status") ?? null;
  const pair = useAction(client, "hub.pair");
  const trial = useAction(client, "hub.trial");
  const claim = useHubClaim(client);
  const unpair = useAction(client, "hub.unpair");

  return (
    <div className="mx-auto flex w-full max-w-2xl flex-col gap-6 overflow-y-auto p-4">
      <Machine identity={client?.identity ?? null} expected={endpoint?.fingerprint} />

      {client?.identity?.features?.includes("asset.preview.machine-file.v1") && <FileAccessSettings client={client} />}
      {client && <AccessSettings client={client} />}
      <Appearance />
      <RtcConnection />
      {client?.identity?.features?.includes("speech.transcribe.v2") && (
        <SpeechSettingsCard host={host} speech={settings?.speech} workspaceId={activeWorkspaceId ?? undefined}
          onSave={setSpeechQwen3} onProbe={probeSpeechRuntime} />
      )}

      <SettingsSection title="Agent"><AgentConfigEntry variant="row" /></SettingsSection>
      <SettingsSection title="远程访问">
        <Pairing
          status={hub} claim={claim} host={host}
          defaultHubUrl={import.meta.env.VITE_GENEHUB_HUB_URL ?? ""}
          onPair={async hubUrl => { await pair({ hubUrl, displayName: null }); }}
          onTrial={hubUrl => requestHubClaim(client, () => trial({ hubUrl, displayName: null }))}
          onClaimLink={claimLink}
          onUnpair={async () => { await unpair(null); }} />
      </SettingsSection>

      <Version host={host} endpoint={endpoint} daemonVersion={client?.identity?.daemonVersion} />
    </div>
  );
}

function SettingsSection({ title, children }: { title: string; children: ReactNode }) {
  return <section><h2 className="mb-2 text-sm font-medium">{title}</h2>{children}</section>;
}

function SpeechToggle({ label, detail, checked, onChange, disabled, switchLabel }: {
  label: string;
  detail: string;
  checked: boolean;
  onChange(checked: boolean): void;
  disabled?: boolean;
  switchLabel?: string;
}) {
  return (
    <label className="flex items-start gap-2 rounded border border-line px-2 py-2">
      <input type="checkbox" role={switchLabel ? "switch" : undefined} aria-label={switchLabel}
        checked={checked} disabled={disabled} onChange={event => onChange(event.currentTarget.checked)} />
      <span>
        <span className="block text-fg">{label}</span>
        <span className="mt-0.5 block text-faint">{detail}</span>
      </span>
    </label>
  );
}

function SpeechSettingsCard({ host, speech, workspaceId, onSave, onProbe }: {
  host: Host;
  speech?: SpeechSettings;
  workspaceId?: string;
  onSave(input: SpeechInput): Promise<void>;
  onProbe(): Promise<SpeechRuntimeStatus | null>;
}) {
  const initial = () => ({
    stubEnabled: speech?.stubEnabled ?? false,
    contextEnabled: speech?.contextEnabled ?? true,
    terms: (speech?.pinnedTerms ?? []).join("\n"),
    languages: (speech?.languageHints ?? []).join(", "),
    collectCorrections: Boolean(workspaceId && speech?.correctionWorkspaces.includes(workspaceId)),
  });
  const [form, setForm] = useState(initial);
  const edit = (change: Partial<typeof form>) => setForm(current => ({ ...current, ...change }));
  const { stubEnabled, contextEnabled, terms, languages, collectCorrections } = form;
  const { busy: savingSpeech, run: saveSpeech } = usePendingAction();
  const { busy: checkingSpeech, run: checkSpeech } = usePendingAction();
  const speechBusy = savingSpeech || checkingSpeech;
  const [probe, setProbe] = useState<SpeechRuntimeStatus | null>(null);

  useEffect(() => {
    setProbe(null);
    setForm(initial());
  }, [speech, workspaceId]);

  const parsedTerms = lines(terms);
  const parsedLanguages = languages.split(/[\s,，]+/).map(value => value.trim().toLowerCase()).filter(Boolean);
  const canSave = parsedTerms.length <= 50 && parsedLanguages.length <= 4;

  const runtime = speech?.runtime;
  const implementation = runtime?.implementation;
  const runtimeLabel = (implementation !== "stub" && runtime?.model) || runtime?.label || "尚未安装本地语音模型";
  const testNotice = implementation === "mock"
    ? "开发 Mock 已启用：音频只在浏览器内用于波形，不执行模型推理。"
    : implementation === "stub" ? "协议 Stub 正在使用正式音频链路，但只会返回固定测试文字。" : null;
  const save = () => {
    setProbe(null);
    return saveSpeech(() => onSave({ stubEnabled, contextEnabled, collectCorrections, workspaceId,
      pinnedTerms: parsedTerms, languageHints: parsedLanguages }));
  };

  return (
    <section>
      <div className="mb-2 flex items-center gap-2">
        <h2 className="text-sm font-medium">语音转文字</h2>
        <span className="rounded bg-raised px-1.5 py-0.5 text-[10px] text-muted">Qwen3-ASR 推荐</span>
      </div>
      <div className="flex flex-col gap-3 rounded bg-surface px-3 py-3 text-xs">
        <div>
          <p className="font-medium text-fg">{runtimeLabel}</p>
          <p className="mt-0.5 text-faint">
            GeneHub 会把真实麦克风音频流式送到当前选择的本机 runtime，并把 revisioned Best-1 原位写入输入框。runtime 只有真实提供 N-best、分段和不确定词时，界面才会显示相应候选；不会伪造置信度。
          </p>
          {testNotice && <p className="mt-1 text-muted">{testNotice}</p>}
        </div>

        <SpeechToggle label="启用语音协议 Stub（测试模式）" switchLabel="语音协议 Stub" checked={stubEnabled}
          onChange={stubEnabled => edit({ stubEnabled })}
          detail="保存语音设置后生效。不安装或运行模型；真实麦克风 PCM 仍按正式链路分块送到 daemon，Stub 返回固定的 Partial、分段 N-best 和低置信候选，用于验证 UI 与 Adapter 契约。音频不保存，候选选择不会写入训练数据；关闭并保存后恢复已登记的真实 Runtime。" />
        <SpeechToggle label="使用当前会话和工作区术语增强识别" checked={contextEnabled}
          onChange={contextEnabled => edit({ contextEnabled })}
          detail="活动工作区 ID 自动维护。读取最近对话、当前草稿、工作区/文件名，以及工作区显式提供的 .genethub/speech/context.md、terms.txt 和 learned-terms.txt；不会遍历读取普通文件正文。" />

        <label className="flex flex-col gap-1">
          <span className="text-muted">固定专业术语（每行一个，最多 50 个）</span>
          <textarea
            aria-label="固定专业术语" rows={4}
            className="resize-y rounded border border-line bg-bg px-2 py-1.5 font-mono outline-none focus:border-accent"
            placeholder={"GeneHub\nPipeSpace\nQwen3-ASR"} value={terms}
            onChange={(event) => edit({ terms: event.currentTarget.value })} />
        </label>

        <SpeechToggle label="为当前工作区沉淀我主动选择的候选" checked={collectCorrections} disabled={!workspaceId}
          onChange={collectCorrections => edit({ collectCorrections })}
          detail={workspaceId
            ? "只为当前工作区写入 .genethub/speech/preferences.jsonl 和 learned-terms.txt；切换工作区不会沿用授权。只记录主动纠正，不保存音频、不自动上传，并默认写入该工作区的 .gitignore。关闭收集不会删除已有文件，可直接检查、导出或删除。"
            : "请先选择一个工作区；纠正收集不会按整台机器全局开启。"} />

        <label className="flex flex-col gap-1">
          <span className="text-muted">语言提示（逗号分隔，最多 4 个）</span>
          <input
            aria-label="语音语言提示"
            className="rounded border border-line bg-bg px-2 py-1.5 outline-none focus:border-accent"
            placeholder="zh, en" value={languages}
            onChange={(event) => edit({ languages: event.currentTarget.value })} />
        </label>

        {!canSave && <p role="alert" className="text-danger">专业术语最多 50 个，语言提示最多 4 个。</p>}

        <p className="text-faint">
          GeneHub 只提供 UI、连接协议、上下文和反馈接口，不下载模型或创建 Python 环境。可在内置 Agent 中说“安装本地语音模型”，它会按 genehub Skill 的语音 runtime 参考先检查硬件、说明方案并征得确认，再按社区文档安装、探测和登记。
          {[
            [QWEN3_ASR_DOCS, "查看 Qwen3-ASR 社区运行说明"],
            [SPEECH_ADAPTER_DOCS, "查看 Adapter 接入契约"],
          ].map(([url, label]) => <button key={url} type="button"
            className="ml-1 underline decoration-dotted hover:text-accent"
            onClick={() => host.openExternal(url!)}>{label}</button>)}
        </p>

        <div className="flex flex-wrap items-center gap-2">
          <button type="button" data-testid="save-speech-qwen3" disabled={speechBusy || !canSave}
            className="rounded bg-accent px-3 py-1.5 text-white disabled:opacity-40"
            onClick={save}>{savingSpeech ? "保存中…" : "保存语音设置"}</button>
          <button type="button" data-testid="probe-speech-qwen3" disabled={speechBusy}
            className="rounded border border-line px-3 py-1.5 hover:border-accent disabled:opacity-40"
            onClick={() => checkSpeech(async () => setProbe(await onProbe()))}>
            {checkingSpeech ? "检查中…" : "检查语音 runtime"}
          </button>
          <SpeechRuntimeProbeStatus status={probe} />
        </div>
      </div>
    </section>
  );
}

function SpeechRuntimeProbeStatus({ status }: { status: SpeechRuntimeStatus | null }) {
  if (!status) return <span className="text-muted">尚未检查 runtime</span>;
  if (status.state === "ready") return <span role="status" className="text-accent-bright">语音 runtime 就绪</span>;
  return <span role="alert" className="text-danger">{status.message}</span>;
}

function lines(value: string): string[] {
  return value .split(/\r?\n/) .map((line) => line.trim()) .filter(Boolean);
}

function RtcConnection() {
  const client = useWorkbench((state) => state.client);
  const [enabled, setEnabled] = useState(readRtcEnabled);
  const subscribe = useCallback(
    (listener: () => void) => client?.onRtcStateChange?.(listener) ?? (() => {}),
    [client],
  );
  const readState = () => client?.rtcState ?? (enabled ? "standby" : "disabled");
  const state = useSyncExternalStore(subscribe, readState, readState);

  const change = (next: boolean) => {
    setEnabled(next);
    writeRtcEnabled(next);
    client?.setRtcEnabled?.(next);
  };

  return (
    <SettingsSection title="点对点连接">
      <div className="flex items-center gap-3 rounded bg-surface px-3 py-2 text-xs">
        <div className="min-w-0 flex-1">
          <p>优先使用 WebRTC 直连</p>
          <p className="mt-0.5 text-faint" data-testid="rtc-status">
            {rtcLabel(state, client?.identity?.transport, client?.rtcFailure ?? null)}
          </p>
        </div>
        <label className="inline-flex shrink-0 items-center gap-2">
          <span className="sr-only">WebRTC 直连</span>
          <input
            type="checkbox" role="switch" aria-label="WebRTC 直连" checked={enabled}
            onChange={(event) => change(event.currentTarget.checked)} />
          <span>{enabled ? "开" : "关"}</span>
        </label>
      </div>
      <p className="mt-1.5 text-[11px] text-faint">关闭后继续使用端到端加密的基础连接；开关只保存在当前浏览器。</p>
    </SettingsSection>
  );
}

function rtcLabel(state: RtcState, transport?: string, failure: RtcFailure | null = null): string {
  if (state === "standby") return transport === "loopback" ? "当前是本机直连，无需 RTC" : "等待可升级的远程连接";
  if (state === "failed") {
    const detail = failure ? "（" + rtcPhaseLabels[failure.phase] + "：" + failure.message + "，" + failure.durationMs + "ms）" : "";
    return "RTC 直连失败" + detail + "；当前仍使用端到端加密基础连接";
  }
  return rtcLabels[state];
}

const rtcLabels = {
  disabled: "已关闭",
  unavailable: "当前客户端或 daemon 不支持 RTC",
  connecting: "正在建立 RTC 直连…",
  connected: "RTC 已直连；新请求会走点对点通道",
};
const rtcPhaseLabels: Record<RtcFailure["phase"], string> = {
  gather: "收集候选", signal: "交换信令", channel: "打开通道",
  handshake: "通道认证", identity: "身份校验", upgrade: "升级",
};

// The palette is a client preference because several clients can use one daemon.
function Appearance() {
  const { preference, resolved, setPreference } = useTheme();
  const { scale, setScale } = useUiScale();
  return (
    <SettingsSection title="外观">
      <div className="flex flex-col gap-3 rounded bg-surface px-3 py-2 text-xs">
        <AppearanceOptions label="主题" prefix="theme" options={THEME_OPTIONS} selected={preference}
          onChange={setPreference} detail="只对这台设备上的这个客户端生效。同一台机器从手机连过来，那边可以是另一个颜色。">
          {preference === "system" &&
            <span className="text-muted">系统现在是{resolved === "dark" ? "暗色" : "亮色"}。</span>}
        </AppearanceOptions>
        <AppearanceOptions label="界面大小" prefix="ui-scale" options={UI_SCALE_OPTIONS} selected={scale}
          onChange={setScale} showLabel detail="中是现在的尺寸。每档整页放大约 15%，正文字号另加减 2 像素，只影响这个客户端。" />
      </div>
    </SettingsSection>
  );
}

function AppearanceOptions<T extends string>({ label, prefix, options, selected, onChange, detail, showLabel, children }: {
  label: string;
  prefix: string;
  options: ReadonlyArray<{ label: string; value: T }>;
  selected: T;
  onChange(value: T): void;
  detail: string;
  showLabel?: boolean;
  children?: ReactNode;
}) {
  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        {showLabel && <span className="text-muted">{label}</span>}
        <div className="flex gap-1" role="radiogroup" aria-label={label}>
          {options.map(({ value, label }) => <button key={value} type="button" role="radio"
            aria-checked={selected === value} data-testid={prefix + "-" + value}
            className={"rounded border px-2.5 py-1.5 " + (selected === value
              ? "border-accent bg-raised text-fg" : "border-line text-muted hover:border-line-strong hover:text-fg")}
            onClick={() => onChange(value)}>{label}</button>)}
        </div>
        {children}
      </div>
      <p className="text-faint">{detail}</p>
    </div>
  );
}

// Source builds use the unstamped version. Channel labels keep release streams distinguishable.
const UNRELEASED = "0.0.0";
const PREFIX: Record<BuildIdentity, string> = { local: "", dev: "开发版 ", beta: "Beta版 ", stable: "正式版 ", };
const devSuffix = () =>
  CHANNEL === "dev" && import.meta.env.VITE_GENEHUB_DEV_NAME ? ` ${import.meta.env.VITE_GENEHUB_DEV_NAME}` : "";
const shown = (version: string) =>
  `${version === UNRELEASED ? "开发版" : `${PREFIX[CHANNEL] ?? ""}${version}`}${devSuffix()}`;

// App, Web and daemon versions may change independently.
function Version({ host, endpoint, daemonVersion }: { host: Host; endpoint?: Endpoint | null; daemonVersion?: string }) {
  const { checkUpdates, client } = useWorkbench();
  const check = useUpdateCheck(client);
  const [app, setApp] = useState<string | null>(null);
  const localBundle = endpoint?.via === "loopback";
  const versionMismatch = app && daemonVersion && app !== daemonVersion;

  useEffect(() => { void host.appVersion?.().then(setApp); }, [host]);

  return (
    <SettingsSection title="版本">
      <div className="flex flex-col gap-2 rounded bg-surface px-3 py-2 text-xs">
        <div className="flex flex-wrap items-center gap-3">
          {host.appVersion ? app && <span data-testid="app-version">应用 {shown(app)}</span>
            : <span className="text-muted" data-testid="browser-no-app">浏览器（无安装包版本）</span>}
          <span className="text-muted" data-testid="daemon-version">
            {localBundle ? "本机 daemon" : "daemon"}{" "}
            {daemonVersion ? shown(daemonVersion) : "未连接"}
          </span>
          <button
            type="button" data-testid="check-update"
            className="ml-auto rounded border border-line px-2 py-1 hover:border-accent disabled:opacity-40"
            disabled={check?.pending || !client}
            onClick={() => void checkUpdates()} >
            {check?.pending ? "检查中…" : "检查更新"}
          </button>
        </div>
        {/* Report the deployed Web build independently of the daemon and native App. */}
        <code className="select-all break-all font-mono text-faint" data-testid="page-build">
          GeneHub Web {PRODUCT_VERSION ? shown(PRODUCT_VERSION) : "未标记产品版本"} · build {BUILD}
        </code>
        <p className="text-muted" data-testid="manual-update-note">
          应用内自动下载和安装暂未启用。请从官方发布页手动下载，并通过独立可信渠道核对
          SHA256SUMS；同站点提供的校验值只能发现下载损坏。
          <button type="button" data-testid="manual-update-link" className="ml-1 underline decoration-dotted hover:text-accent"
            onClick={() => host.openExternal(OFFICIAL_RELEASES)}>打开官方发布页</button>
        </p>
        {/* An installed App and its running Component can update independently. */}
        {versionMismatch && (localBundle ? app !== UNRELEASED &&
          <p className="text-muted">已安装 App 与当前运行 Component 版本不同；Live 更新后可以保持旧 App。</p>
          : <p className="text-muted" data-testid="remote-version-note">客户端 App 和远程 daemon 分别更新，版本可以不同。</p>)}
        {check?.app && (!localBundle || check.app.newer) ? (
          <Answer status={check.app} component="app" localBundle={localBundle} />
        ) : null}
        <Answer status={check?.daemon ?? null} component="daemon" localBundle={localBundle} />
      </div>
    </SettingsSection>
  );
}

function Answer({ status, component, localBundle }: {
  status: UpdateStatus | null;
  component: "daemon" | "app";
  localBundle: boolean;
}) {
  if (!status) return null;
  const app = component === "app";
  const guestSubject = localBundle ? "整机" : "daemon";
  const subject = app ? (localBundle ? "应用" : "远程应用") : guestSubject;
  if (status.problem) {
    const name = app ? subject : " " + subject + " ";
    return <p role="alert" className="text-danger">没查到{name}有没有新版本：{status.problem}</p>;
  }
  if (status.current !== UNRELEASED && status.newer && !app) {
    return <GuestUpdatePrompt latest={status.latest} subject={guestSubject} />;
  }
  let message: string;
  if (status.current === UNRELEASED) {
    message = app ? subject + "是源码构建的开发版，不跟发布版本比较。"
      : "这是从源码构建的开发版，不跟发布版本比较。最新发布是 " + (status.latest ?? "未知") + "。";
  } else if (status.newer) {
    message = subject + "有新版本 " + status.latest + "。自动下载未启用，请使用上方官方发布页手动更新。";
  } else message = subject + (app ? "" : " ") + "已经是最新的了。";
  return <p className="text-muted">{message}</p>;
}

function GuestUpdatePrompt({ latest, subject, }: { latest?: string; subject: "整机" | "daemon"; }) {
  const apply = useWorkbenchAction("update.download");
  return (
    <div className="space-y-2">
      <p className="text-muted">
        {subject} 有签名更新 {latest}。更新会断开当前连接并结束后台进程。
      </p>
      <button
        type="button" data-testid="apply-guest-update" className="rounded border border-line px-2 py-1 text-sm"
        onClick={() => {
          if (window.confirm("将断开会话并结束后台进程，确认更新？")) void apply(null);
        }} >
        更新并重载
      </button>
    </div>
  );
}

// The expected fingerprint comes from the shell, independently of the answering machine.
function Machine({ identity, expected }: {
  identity: { machineId: string; fingerprint: string } | null;
  expected?: string;
}) {
  if (!identity) return null;
  const mismatched = expected !== undefined && expected !== identity.fingerprint;

  return (
    <SettingsSection title="这台机器">
      <div className="flex flex-col gap-1 rounded bg-surface px-3 py-2 text-xs">
        <div className="flex items-center gap-2">
          <span className="text-muted">公钥指纹</span>
          <code data-testid="fingerprint" className="font-mono text-sm tracking-wider">{identity.fingerprint}</code>
        </div>
        <p className="text-muted">在别的设备上连到这台机器时，核对这串指纹是否一致；不一致说明连的不是这台机器。</p>
        <div className="flex gap-3 text-muted"><span>{identity.machineId}</span></div>
        {mismatched ? (
          <p role="alert" className="text-danger">
            指纹与本机记录的 {expected} 不一致，先不要在这条连接上输入任何密钥。
          </p>
        ) : null}
      </div>
    </SettingsSection>
  );
}
