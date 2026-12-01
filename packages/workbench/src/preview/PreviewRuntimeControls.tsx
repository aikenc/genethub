import { Camera } from "lucide-react";
import { useCallback, useContext, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";

import { PreviewLogsVisibleContext, PreviewProductFeedbackContext, previewTextButton, PreviewToolbarPortal } from "./PreviewToolbar";
import {
  PreviewPixelCapture,
  supportsDisplayCapture,
  type PixelRecording,
  type PixelSnapshot,
} from "./runtimeCapture";

import { PreviewRuntimeLog, type PreviewRuntimeEvent } from "./PreviewRuntimeLog";
export type { PreviewRuntimeEvent } from "./PreviewRuntimeLog";

export function isPreviewDiagnosticKind(kind: unknown): kind is string {
  return kind === "console" || kind === "error" || kind === "resource" || kind === "csp" || kind === "log";
}

/** One bounded log for the on-screen inspector and the submitted artifacts. */
export function createPreviewRuntimeLog() {
  return new PreviewRuntimeLog();
}

export type PreviewDomSnapshot = {
  capturedAt: number;
  html: string;
  truncated: boolean;
  title: string;
  location: string;
  viewportWidth: number;
  viewportHeight: number;
  scrollX: number;
  scrollY: number;
  activeElement: string;
  mutationCount: number;
};

export type RuntimeArtifactSubmission = {
  files: Array<{ name: string; mime: string; blob: Blob }>;
  metadata: RuntimeArtifactJson;
  summary: {
    eventCount: number;
    frameCount: number;
    recording: null | { durationMs: number; bytes: number };
  };
};

export type RuntimeArtifactJson =
  | null
  | boolean
  | number
  | string
  | RuntimeArtifactJson[]
  | { [key: string]: RuntimeArtifactJson };

export type RuntimeArtifactSaveResult = {
  relativePath: string;
  addedToDraft: boolean;
  feedbackSaved?: boolean;
  draftError?: string;
};

export type RuntimeArtifactSubmit = (
  artifact: RuntimeArtifactSubmission,
  onProgress: (uploadedBytes: number, totalBytes: number) => void,
) => Promise<RuntimeArtifactSaveResult>;

type RuntimeFrame = {
  at: number;
  reason: "manual" | "recording-start" | "recording-sample" | "recording-end" | "upload";
  pixel: PixelSnapshot | null;
  pixelError: string | null;
  dom: PreviewDomSnapshot;
};

export type RuntimeRecording =
  | ({ kind: "video" } & PixelRecording)
  | {
      kind: "frame-sequence";
      durationMs: number;
      requestedFps: number;
      actualFps: number | null;
      mode: "dom-render";
    };

const RECORDING_FPS = 30;
const FRAME_SEQUENCE_FPS = 1;
const DOM_SAMPLE_MS = 1_000;
const MAX_RECORDING_MS = 60_000;
const MAX_RUNTIME_FRAMES = 60;

export function PreviewRuntimeControls({
  frameRef,
  ready,
  entryPath,
  sourceVersion,
  runtimeLog,
  requestDomSnapshot,
  requestRenderedSnapshot,
  onSubmit,
  allowCapture = true,
}: {
  frameRef: React.RefObject<HTMLElement>;
  ready: boolean;
  entryPath: string;
  sourceVersion?: string;
  runtimeLog: PreviewRuntimeLog;
  requestDomSnapshot(): Promise<PreviewDomSnapshot>;
  requestRenderedSnapshot(): Promise<PixelSnapshot>;
  onSubmit?: RuntimeArtifactSubmit;
  allowCapture?: boolean;
}) {
  const reportProduct = useContext(PreviewProductFeedbackContext);
  const captureHandle = useMemo(
    () => runtimeId("capture"),
    [entryPath, sourceVersion],
  );
  const engineRef = useRef<PreviewPixelCapture | null>(null);
  const menuRef = useRef<HTMLDetailsElement>(null);
  useEffect(() => {
    const close = (event: PointerEvent) => {
      if (menuRef.current && !menuRef.current.contains(event.target as Node)) menuRef.current.open = false;
    };
    document.addEventListener("pointerdown", close);
    return () => document.removeEventListener("pointerdown", close);
  }, []);
  const framesRef = useRef<RuntimeFrame[]>([]);
  const frameInFlight = useRef(false);
  const recordingRef = useRef(false);
  const recordingStartedAt = useRef(0);
  const captureStrategyRef = useRef<"display" | "dom-render">(
    supportsDisplayCapture() ? "display" : "dom-render",
  );
  const recordingKindRef = useRef<RuntimeRecording["kind"] | null>(null);
  const sampleTimer = useRef<number | null>(null);
  const elapsedTimer = useRef<number | null>(null);
  const maximumTimer = useRef<number | null>(null);
  const [, setFrameCount] = useState(0);
  const [captureActive, setCaptureActive] = useState(false);
  const [busy, setBusy] = useState<"screenshot" | "recording" | "upload" | null>(null);
  const [recording, setRecording] = useState(false);
  const [elapsedSeconds, setElapsedSeconds] = useState(0);
  const [recordingResult, setRecordingResult] = useState<RuntimeRecording | null>(null);
  const [latestScreenshot, setLatestScreenshot] = useState<PixelSnapshot>();
  const [screenshotUrl, setScreenshotUrl] = useState<string>();
  const [showCaptures, setShowCaptures] = useState(false);
  const [recordingUrl, setRecordingUrl] = useState<string | null>(null);
  const [notice, setNotice] = useState("正在连接日志采集…");

  const clearRecordingTimers = useCallback(() => {
    for (const timer of [sampleTimer, elapsedTimer, maximumTimer]) {
      if (timer.current !== null) window.clearInterval(timer.current);
      timer.current = null;
    }
  }, []);

  useEffect(() => {
    const engine = new PreviewPixelCapture(captureHandle, () => {
      recordingRef.current = false;
      setRecording(false);
      setCaptureActive(false);
      clearRecordingTimers();
      setNotice("浏览器已停止共享 Preview");
    });
    engineRef.current = engine;
    framesRef.current = [];
    recordingRef.current = false;
    setRecording(false);
    captureStrategyRef.current = supportsDisplayCapture() ? "display" : "dom-render";
    recordingKindRef.current = null;
    setFrameCount(0);
    setCaptureActive(false);
    setLatestScreenshot(undefined);
    setShowCaptures(false);
    setRecordingResult(null);
    setRecordingUrl(null);
    setNotice("正在连接日志采集…");
    return () => {
      clearRecordingTimers();
      engine.dispose();
      engineRef.current = null;
    };
  }, [captureHandle, clearRecordingTimers]);

  useEffect(() => {
    setNotice(
      ready
        ? "日志已开始记录"
        : onSubmit
          ? "可先保存当前日志；截图与录制正在就绪…"
          : "尚未连接可保存反馈的设备",
    );
  }, [onSubmit, ready]);

  useEffect(() => {
    if (!recordingResult || recordingResult.kind !== "video") {
      setRecordingUrl(null);
      return;
    }
    const url = URL.createObjectURL(recordingResult.blob);
    setRecordingUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [recordingResult]);

  useEffect(() => {
    if (!latestScreenshot) {
      setScreenshotUrl(undefined);
      return;
    }
    const url = URL.createObjectURL(latestScreenshot.blob);
    setScreenshotUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [latestScreenshot]);

  const captureFrame = useCallback(
    async (
      reason: RuntimeFrame["reason"],
      {
        allowDomOnly = false,
        nonInteractive = false,
      }: { allowDomOnly?: boolean; nonInteractive?: boolean } = {},
    ): Promise<RuntimeFrame | null> => {
      if (frameInFlight.current) return null;
      const target = frameRef.current;
      const engine = engineRef.current;
      if (!target || !engine || !ready) throw new Error("Preview 尚未准备好");
      frameInFlight.current = true;
      try {
        const capturePixel = async (): Promise<PixelSnapshot> => {
          if (nonInteractive || captureStrategyRef.current === "dom-render") {
            return requestRenderedSnapshot();
          }
          try {
            return await engine.capture(target);
          } catch (error) {
            if (!shouldFallBackToDomRender(error)) throw error;
            engine.dispose();
            captureStrategyRef.current = "dom-render";
            setCaptureActive(false);
            return requestRenderedSnapshot();
          }
        };
        const pixelPromise = capturePixel().then(
          (pixel) => ({ pixel, error: null }),
          (error: unknown) => ({ pixel: null, error }),
        );
        const domPromise = requestDomSnapshot().catch((error) =>
          failedDomSnapshot(error, target),
        );
        const [{ pixel, error }, dom] = await Promise.all([pixelPromise, domPromise]);
        if (engineRef.current !== engine) return null;
        if (!pixel && !allowDomOnly) throw error;
        const frame = {
          at: Date.now(),
          reason,
          pixel,
          pixelError: pixel ? null : errorMessage(error),
          dom,
        } satisfies RuntimeFrame;
        const next = [...framesRef.current, frame].slice(-MAX_RUNTIME_FRAMES);
        framesRef.current = next;
        setFrameCount(next.length);
        return frame;
      } finally {
        frameInFlight.current = false;
      }
    },
    [frameRef, ready, requestDomSnapshot, requestRenderedSnapshot],
  );

  const takeScreenshot = useCallback(async () => {
    setBusy("screenshot");
    setNotice(
      captureStrategyRef.current === "display"
        ? "请选择共享当前标签页…"
        : "正在生成 Preview 画面…",
    );
    try {
      const frame = await captureFrame("manual");
      if (frame?.pixel) {
        setLatestScreenshot(frame.pixel);
        setShowCaptures(true);
        setCaptureActive(Boolean(engineRef.current?.active));
        setNotice(
          frame.pixel.mode === "dom-render"
            ? `已截取 Preview 画面 ${frame.pixel.width}×${frame.pixel.height} 和 DOM 状态`
            : `已截取真实渲染图 ${frame.pixel.width}×${frame.pixel.height} 和 DOM 状态`,
        );
      }
    } catch (error) {
      setNotice(errorMessage(error));
    } finally {
      setBusy(null);
    }
  }, [captureFrame]);

  const stopRecording = useCallback(async () => {
    if (!recordingRef.current) return recordingResult;
    setBusy("recording");
    clearRecordingTimers();
    try {
      await captureFrame("recording-end", { allowDomOnly: true }).catch(() => null);
      const durationMs = Math.max(0, Date.now() - recordingStartedAt.current);
      let result: RuntimeRecording | null = null;
      if (recordingKindRef.current === "video") {
        const video = await engineRef.current?.stopRecording();
        if (video) result = { kind: "video", ...video };
      } else if (recordingKindRef.current === "frame-sequence") {
        const imageCount = framesRef.current.filter(
          (frame) => frame.at >= recordingStartedAt.current && frame.pixel,
        ).length;
        result = {
          kind: "frame-sequence",
          durationMs,
          requestedFps: FRAME_SEQUENCE_FPS,
          actualFps: durationMs > 0 ? imageCount / (durationMs / 1_000) : null,
          mode: "dom-render",
        };
      }
      recordingRef.current = false;
      recordingKindRef.current = null;
      setRecording(false);
      if (menuRef.current) menuRef.current.open = true;
      setCaptureActive(Boolean(engineRef.current?.active));
      if (result) {
        setRecordingResult(result);
        setShowCaptures(true);
        setNotice(
          result.kind === "video"
            ? `体验录制完成：${formatSeconds(result.durationMs)}，视频 ${displayFps(result)}，DOM 1fps`
            : `体验录制完成：${formatSeconds(result.durationMs)}，画面与 DOM 1fps`,
        );
      }
      return result ?? null;
    } catch (error) {
      recordingRef.current = false;
      recordingKindRef.current = null;
      setRecording(false);
      setNotice(errorMessage(error));
      return null;
    } finally {
      setBusy(null);
    }
  }, [captureFrame, clearRecordingTimers, recordingResult]);

  const startRecording = useCallback(async () => {
    const target = frameRef.current;
    const engine = engineRef.current;
    if (!target || !engine || !ready) return;
    setBusy("recording");
    let displayCapture = captureStrategyRef.current === "display";
    setNotice(displayCapture ? "请选择共享当前标签页…" : "正在启动移动端画面采样…");
    try {
      if (displayCapture) {
        try {
          await engine.startRecording(target, RECORDING_FPS);
        } catch (error) {
          if (!shouldFallBackToDomRender(error)) throw error;
          engine.dispose();
          captureStrategyRef.current = "dom-render";
          displayCapture = false;
        }
      }
      if (engineRef.current !== engine) {
        engine.dispose();
        return;
      }
      recordingKindRef.current = displayCapture ? "video" : "frame-sequence";
      setCaptureActive(displayCapture);
      recordingStartedAt.current = Date.now();
      recordingRef.current = true;
      setRecording(true);
      setElapsedSeconds(0);
      setRecordingResult(null);
      await captureFrame("recording-start", { allowDomOnly: true });
      if (engineRef.current !== engine || !recordingRef.current) return;
      sampleTimer.current = window.setInterval(() => {
        void captureFrame("recording-sample", { allowDomOnly: true }).catch((error) =>
          setNotice(errorMessage(error)),
        );
      }, DOM_SAMPLE_MS);
      elapsedTimer.current = window.setInterval(() => {
        setElapsedSeconds(Math.floor((Date.now() - recordingStartedAt.current) / 1_000));
      }, 500);
      maximumTimer.current = window.setTimeout(() => {
        void stopRecording();
      }, MAX_RECORDING_MS);
      setNotice(
        displayCapture
          ? "体验录制中：视频 30fps，DOM 与关键帧 1fps"
          : "体验录制中：画面与 DOM 1fps，日志持续记录",
      );
    } catch (error) {
      recordingRef.current = false;
      recordingKindRef.current = null;
      setRecording(false);
      engine.dispose();
      setCaptureActive(false);
      setNotice(errorMessage(error));
      if (menuRef.current) menuRef.current.open = true;
    } finally {
      setBusy(null);
    }
  }, [captureFrame, frameRef, ready, stopRecording]);

  const uploadArtifact = useCallback(async () => {
    if (!onSubmit) {
      setNotice("请在会话内打开 Preview 后上传运行产物");
      return;
    }
    setBusy("upload");
    try {
      let recordingForReport = recordingResult;
      if (recordingRef.current) recordingForReport = await stopRecording();
      // Saving must never open a screen-share picker. A picker can remain pending
      // forever in a popout and prevent the artifact receipt from being shown.
      await captureFrame("upload", {
        allowDomOnly: true,
        nonInteractive: true,
      }).catch((error) => {
        runtimeLog.record({
          at: Date.now(),
          kind: "error",
          detail: { topic: "artifact-capture", message: errorMessage(error) },
        }, { counted: false });
      });
      const artifact = await buildRuntimeArtifactSubmission({
        entryPath,
        sourceVersion,
        events: runtimeLog.events(1_000),
        frames: framesRef.current,
        recording: recordingForReport,
      });
      const saved = await onSubmit(artifact, (uploadedBytes, totalBytes) => {
        const percentage = totalBytes > 0 ? Math.floor((uploadedBytes / totalBytes) * 100) : 100;
        setNotice(`正在写入 daemon 当前 session… ${percentage}%`);
      });
      engineRef.current?.dispose();
      setCaptureActive(false);
      setNotice(
        saved.feedbackSaved
          ? "已保存到文件反馈草稿，请在反馈中选择并提交"
          : saved.addedToDraft
          ? `已保存到 ${saved.relativePath}，已加入输入框`
          : `已保存到 ${saved.relativePath}；${saved.draftError ?? "未加入输入框"}`,
      );
    } catch (error) {
      setNotice(errorMessage(error));
    } finally {
      setBusy(null);
    }
  }, [captureFrame, entryPath, runtimeLog, onSubmit, recordingResult, sourceVersion, stopRecording]);

  const captureDisabled = !ready || busy !== null;
  const saveDisabled = busy !== null || !onSubmit;
  const idleNotice = notice === "正在连接日志采集…" || notice === "日志已开始记录";
  const menuItem = "rounded px-2 py-1 text-left text-fg hover:bg-raised disabled:opacity-45";
  const videoExtension =
    recordingResult?.kind === "video" && recordingResult.mimeType.includes("mp4")
      ? "mp4"
      : "webm";

  return (
    <>
    <PreviewToolbarPortal slot="logs">
      <PreviewRuntimeLogList log={runtimeLog} onAttach={onSubmit && (async event => {
        const artifact = await buildRuntimeArtifactSubmission({ entryPath, sourceVersion, events: [event], frames: [], recording: null });
        await onSubmit(artifact, () => {});
      })} />
    </PreviewToolbarPortal>
    {reportProduct ? <PreviewToolbarPortal slot="feedback"><button type="button" data-preview-dismiss className={previewTextButton}
      onClick={reportProduct}>报告预览问题</button></PreviewToolbarPortal> : null}
    {allowCapture ? <PreviewToolbarPortal slot="capture">
      {recording ? <button type="button" className="h-7 shrink-0 rounded border border-red-500/60 px-2 text-xs text-red-500" aria-label="停止录制" disabled={busy !== null} onClick={() => void stopRecording()}>停止 · {elapsedSeconds}s</button> : null}
      <details hidden={recording} ref={menuRef} className="relative text-xs text-muted" onKeyDown={(event) => {
        if (event.key === "Escape" && event.currentTarget.open) {
          event.stopPropagation();
          event.currentTarget.open = false;
          event.currentTarget.querySelector("summary")?.focus();
        }
      }}>
      <summary aria-label="采集" title="截图、录制和采集记录" className="flex h-8 px-2 cursor-pointer list-none items-center justify-center rounded-md border border-line bg-surface text-fg hover:bg-raised [&::-webkit-details-marker]:hidden">
        <Camera size={14} className="hidden max-[359px]:block" aria-hidden="true" />
        <span className="max-[359px]:hidden">采集</span>
      </summary>
      <div className="absolute right-0 top-full z-50 mt-1 flex max-h-[calc(100dvh-4rem)] w-48 max-w-[calc(100vw-1rem)] flex-col overflow-y-auto gap-1 rounded-lg border border-line bg-surface p-2 text-fg shadow-lg">
      {idleNotice ? null : <span className="break-words px-2 py-1 text-muted" role="status">{notice}</span>}
      {captureActive && !recording ? (
        <button
          type="button"
          className={menuItem}
          disabled={busy !== null}
          onClick={() => {
            engineRef.current?.dispose();
            setCaptureActive(false);
            setNotice("已结束 Preview 像素共享；日志继续记录");
          }}
          title="结束浏览器的 Preview 像素共享"
        >
          结束共享
        </button>
      ) : null}
      <button
        type="button"
        className={menuItem}
        disabled={captureDisabled || recording}
        onClick={() => void takeScreenshot()}
        title={
          captureStrategyRef.current === "display"
            ? "截取 Preview 的真实渲染像素和当前 DOM"
            : "截取 Preview 的 DOM 渲染画面和当前 DOM"
        }
      >
        截图
      </button>
      <button
        type="button"
        className={menuItem}
        disabled={!ready || busy !== null}
        onClick={() => {
          if (menuRef.current) menuRef.current.open = false;
          void startRecording();
        }}
        title={
          recording
            ? "停止体验录制"
            : captureStrategyRef.current === "display"
              ? "以 30fps 录制真实像素，1fps 采集 DOM"
              : "以 1fps 采集 Preview 画面和 DOM，日志持续记录"
        }
      >
        开始录制
      </button>
      <button type="button" className={menuItem} aria-expanded={showCaptures}
        onClick={() => setShowCaptures(previous => !previous)}>采集记录</button>
      {showCaptures ? <div className="space-y-1 border-t border-line p-1">
        {!latestScreenshot && !recordingResult ? <p className="text-muted">还没有采集画面</p> : null}
        {screenshotUrl && latestScreenshot ? <>
          <img src={screenshotUrl} className="max-h-36 w-full rounded object-contain" alt="最近一张截图" />
          <a className={`${menuItem} block`} href={screenshotUrl}
            download={`preview-${latestScreenshot.capturedAt}.${imageExtension(latestScreenshot.blob.type)}`}>保存截图</a>
        </> : null}
      {recordingUrl ? <>
        <video controls playsInline preload="metadata" src={recordingUrl} className="w-full rounded" aria-label="回放本次录制" />
        <a
          className={menuItem}
          href={recordingUrl}
          download={`preview-experience-${Date.now()}.${videoExtension}`}
          title="保存完整高帧率体验视频"
        >
          保存视频
        </a>
      </> : null}
        {recordingResult?.kind === "frame-sequence" ? <p className="px-2 py-1 text-muted">已记录画面帧，可保存为运行产物。</p> : null}
      </div> : null}
      <button
        type="button"
        className={menuItem}
        disabled={saveDisabled}
        onClick={() => void uploadArtifact()}
        title={
          onSubmit
            ? ready
              ? "保存日志、DOM、截图和体验录制，供反馈时选择"
              : "先把当前日志写入 daemon；截图和 DOM 会在采集就绪后加入"
            : "需要连接设备后保存"
        }
      >
        保存运行产物
      </button>
      </div>
      </details>
    </PreviewToolbarPortal> : null}
    </>
  );
}

function PreviewRuntimeLogList({ log, onAttach }: {
  log: PreviewRuntimeLog;
  onAttach?: (event: PreviewRuntimeEvent) => Promise<void>;
}) {
  const visible = useContext(PreviewLogsVisibleContext);
  const [snapshot, setSnapshot] = useState({ version: 0, events: [] as PreviewRuntimeEvent[], discarded: 0, count: 0 });
  const [paused, setPaused] = useState(false);
  const [query, setQuery] = useState("");
  const [errorsOnly, setErrorsOnly] = useState(false);
  const [offset, setOffset] = useState(0);
  const needle = useDeferredValue(query.trim().toLowerCase());
  const [status, setStatus] = useState("");
  const [attaching, setAttaching] = useState(false);
  useEffect(() => {
    if (!visible || paused || offset > 0) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refresh = () => {
      timer = undefined;
      setSnapshot({ version: log.version(), events: log.events(), discarded: log.discarded, count: log.count });
    };
    refresh();
    const stop = log.subscribe(() => { timer ??= setTimeout(refresh, 200); });
    return () => { stop(); clearTimeout(timer); };
  }, [log, offset, paused, visible]);
  const rows = useMemo(() => {
    if (!visible) return [];
    const matches: { event: PreviewRuntimeEvent; key: number }[] = [];
    let skip = offset;
    for (let index = snapshot.events.length - 1; index >= 0 && matches.length <= 50; index--) {
      const event = snapshot.events[index]!;
      if (errorsOnly && !["error", "resource", "csp"].includes(event.kind)) continue;
      if (needle && !Object.values(event.detail).some(value => String(value).toLowerCase().includes(needle))
        && !event.kind.toLowerCase().includes(needle)) continue;
      if (skip > 0) {
        skip--;
        continue;
      }
      matches.push({ event, key: snapshot.version - snapshot.events.length + index });
    }
    return matches;
  }, [errorsOnly, needle, offset, snapshot, visible]);
  const download = () => {
    const url = URL.createObjectURL(log.export());
    const link = document.createElement("a");
    link.href = url;
    link.download = "preview-runtime.jsonl";
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 1_000);
  };
  const attach = async (event: PreviewRuntimeEvent) => {
    if (attaching || !onAttach) return;
    setAttaching(true);
    try {
      await onAttach(event);
      setStatus("已加入反馈附件，可在「意见」中打开反馈并提交。");
    } catch (error) {
      setStatus(errorMessage(error));
    } finally {
      setAttaching(false);
    }
  };
  return <>
    <input type="search" aria-label="搜索运行日志" placeholder="搜索本次运行日志" value={query}
      onChange={event => { setQuery(event.target.value); setOffset(0); }} className="w-full rounded border border-line bg-bg p-2" />
    <div className="my-1 flex flex-wrap items-center gap-1">
      <button type="button" className={previewTextButton} aria-pressed={errorsOnly} onClick={() => { setErrorsOnly(!errorsOnly); setOffset(0); }}>错误</button>
      <button type="button" className={previewTextButton} onClick={() => setPaused(!paused)}>{paused ? "继续更新" : "暂停更新"}</button>
      <button type="button" className={previewTextButton} onClick={download}>导出日志</button>
      <span className="text-muted">{snapshot.count} 条{snapshot.discarded > 0 ? ` · 已丢弃 ${snapshot.discarded} 条` : ""}</span>
    </div>
    {status ? <p className="my-2 text-muted" role="status">{status}</p> : null}
    {rows.length === 0 ? <p className="text-muted">暂无匹配日志</p> : null}
    {rows.slice(0, 50).map(({ event, key }) => {
      const summary = String(event.detail.message ?? event.detail.text ?? event.detail.topic ?? event.kind).slice(0, 160);
      return <details key={`${event.at}-${key}`} className="border-b border-line py-2">
        <summary className="cursor-pointer break-words"><time>{new Date(event.at).toLocaleTimeString()}</time> · {summary}</summary>
        <PreviewRuntimeLogDetail event={event} attach={onAttach ? attach : undefined} attaching={attaching} />
      </details>;
    })}
    {offset > 0 ? <button type="button" className={previewTextButton} onClick={() => setOffset(offset - 50)}>较新日志</button> : null}
    {rows.length > 50 ? <button type="button" className={previewTextButton} onClick={() => setOffset(offset + 50)}>较早日志</button> : null}
  </>;
}

function PreviewRuntimeLogDetail({ event, attach, attaching }: {
  event: PreviewRuntimeEvent;
  attach?: (event: PreviewRuntimeEvent) => Promise<void>;
  attaching: boolean;
}) {
  const [detail, setDetail] = useState<string>();
  const view = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const parent = view.current?.parentElement;
    const format = () => setDetail(parent?.hasAttribute("open") ? JSON.stringify(event.detail, null, 2) : undefined);
    format();
    parent?.addEventListener("toggle", format);
    return () => parent?.removeEventListener("toggle", format);
  }, [event]);
  return <div ref={view}>
    {detail ? <pre className="my-2 whitespace-pre-wrap break-all">{detail}</pre> : null}
    {attach ? <button type="button" className={previewTextButton} disabled={attaching} onClick={() => void attach(event)}>附进反馈</button> : null}
  </div>;
}

export async function buildRuntimeArtifactSubmission({
  entryPath,
  sourceVersion,
  events,
  frames,
  recording,
}: {
  entryPath: string;
  sourceVersion?: string;
  events: PreviewRuntimeEvent[];
  frames: RuntimeFrame[];
  recording: RuntimeRecording | null;
}): Promise<RuntimeArtifactSubmission> {
  const eventLines = events.map((event) =>
    JSON.stringify({
      at: new Date(event.at).toISOString(),
      kind: event.kind,
      detail: event.detail,
    }),
  );
  const domLines = frames.map((frame, index) =>
    JSON.stringify({
      frame: index + 1,
      at: new Date(frame.at).toISOString(),
      atMs: relativeMs(frame.at, frames),
      reason: frame.reason,
      pixel: frame.pixel
        ? {
            width: frame.pixel.width,
            height: frame.pixel.height,
            capturedAt: new Date(frame.pixel.capturedAt).toISOString(),
            mode: frame.pixel.mode,
          }
        : null,
      pixelError: frame.pixelError,
      dom: frame.dom,
    }),
  );
  const files: RuntimeArtifactSubmission["files"] = [
    {
      name: "events.jsonl",
      mime: "application/x-ndjson",
      blob: new Blob([`${eventLines.join("\n")}${eventLines.length ? "\n" : ""}`], {
        type: "application/x-ndjson",
      }),
    },
    {
      name: "dom.jsonl",
      mime: "application/x-ndjson",
      blob: new Blob([`${domLines.join("\n")}${domLines.length ? "\n" : ""}`], {
        type: "application/x-ndjson",
      }),
    },
  ];
  const frameSummary = frames.map((frame, index) => {
    const pixel = frame.pixel;
    let name: string | null = null;
    if (pixel) {
      const extension = imageExtension(pixel.blob.type);
      name = `frame-${String(index + 1).padStart(3, "0")}.${extension}`;
      files.push({
        name,
        mime: pixel.blob.type || "image/webp",
        blob: pixel.blob,
      });
    }
    return {
      file: name,
      atMs: relativeMs(frame.at, frames),
      reason: frame.reason,
      width: pixel?.width ?? null,
      height: pixel?.height ?? null,
      captureMode: pixel?.mode ?? "dom-only",
      pixelError: frame.pixelError,
      domMutations: frame.dom.mutationCount,
    };
  });
  if (recording?.kind === "video") {
    const extension = recording.mimeType.includes("mp4") ? "mp4" : "webm";
    files.push({
      name: `recording.${extension}`,
      mime: recording.mimeType || `video/${extension}`,
      blob: recording.blob,
    });
  }
  const sampledFrames = frames.filter(
    (frame) => frame.reason.startsWith("recording-") && frame.pixel,
  );
  const sampledBytes = sampledFrames.reduce(
    (total, frame) => total + (frame.pixel?.blob.size ?? 0),
    0,
  );
  const recordingSummary: RuntimeArtifactJson = recording
    ? recording.kind === "video"
      ? {
          kind: recording.kind,
          file: recording.mimeType.includes("mp4") ? "recording.mp4" : "recording.webm",
          durationMs: recording.durationMs,
          mimeType: recording.mimeType,
          bytes: recording.blob.size,
          requestedFps: recording.requestedFps,
          actualFps: recording.actualFps,
          captureMode: recording.mode,
          frameCount: null,
        }
      : {
          kind: recording.kind,
          file: null,
          durationMs: recording.durationMs,
          mimeType: null,
          bytes: sampledBytes,
          requestedFps: recording.requestedFps,
          actualFps: recording.actualFps,
          captureMode: recording.mode,
          frameCount: sampledFrames.length,
        }
    : null;
  return {
    files,
    metadata: {
      schema: "genehub.preview-runtime.v3",
      source: { path: entryPath, version: sourceVersion ?? null },
      capturedAt: new Date().toISOString(),
      eventCount: events.length,
      frameCount: frames.length,
      frames: frameSummary,
      recording: recordingSummary,
    },
    summary: {
      eventCount: events.length,
      frameCount: frames.length,
      recording: recording
        ? {
            durationMs: recording.durationMs,
            bytes: recording.kind === "video" ? recording.blob.size : sampledBytes,
          }
        : null,
    },
  };
}

function relativeMs(at: number, frames: RuntimeFrame[]): number {
  return Math.max(0, at - (frames[0]?.at ?? at));
}

function runtimeId(prefix: string): string {
  try {
    return `genehub-${prefix}-${crypto.randomUUID()}`;
  } catch {
    return `genehub-${prefix}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  }
}

function imageExtension(mime: string): "jpg" | "png" | "webp" {
  if (mime === "image/png") return "png";
  if (mime === "image/jpeg") return "jpg";
  return "webp";
}

function displayFps(recording: PixelRecording): string {
  const actual = recording.actualFps;
  return `${actual ? Math.round(actual) : recording.requestedFps}fps`;
}

function formatSeconds(milliseconds: number): string {
  return `${(milliseconds / 1_000).toFixed(1)}s`;
}

function errorMessage(error: unknown): string {
  if (error instanceof DOMException && error.name === "NotAllowedError") {
    return "未获得捕获权限；请重试并选择当前标签页";
  }
  return error instanceof Error ? error.message : "运行产物采集失败";
}

function shouldFallBackToDomRender(error: unknown): boolean {
  if (error instanceof DOMException && error.name === "NotSupportedError") return true;
  if (!(error instanceof Error)) return false;
  return (
    error.message.includes("没有向网页开放系统屏幕流") ||
    error.message.includes("不支持 MediaRecorder") ||
    error.message.includes("请选择“当前标签页”")
  );
}

function failedDomSnapshot(error: unknown, target: HTMLElement): PreviewDomSnapshot {
  const message = errorMessage(error);
  return {
    capturedAt: Date.now(),
    html: `<!-- DOM snapshot failed: ${message.replaceAll("--", "—")} -->`,
    truncated: false,
    title: "",
    location: "",
    viewportWidth: Math.max(0, Math.round(target.clientWidth)),
    viewportHeight: Math.max(0, Math.round(target.clientHeight)),
    scrollX: 0,
    scrollY: 0,
    activeElement: "unknown",
    mutationCount: 0,
  };
}
