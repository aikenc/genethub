import { useCallback, useMemo, useState } from "react";
import { PreviewRuntimeControls, createPreviewRuntimeLog, type RuntimeArtifactSubmit } from "./PreviewRuntimeControls";
import { VideoTimeAnnotation } from "./PreviewAnnotation";
import type { PixelSnapshot } from "./runtimeCapture";

export function PreviewVideo({ url, path, version, allowCapture, onSubmit }: {
  url: string;
  path: string;
  version: string;
  allowCapture: boolean;
  onSubmit?: RuntimeArtifactSubmit;
}) {
  const [video, setVideo] = useState<HTMLVideoElement | null>(null);
  const player = useMemo(() => ({ current: video }), [video]);
  const [ready, setReady] = useState(false);
  const [runtimeLog] = useState(createPreviewRuntimeLog);
  const log = (media: HTMLVideoElement, message: string, kind = "log") =>
    runtimeLog.record({ at: Date.now(), kind, detail: {
      topic: "media", message, timeMs: Math.round(media.currentTime * 1000),
    } });

  const requestDomSnapshot = useCallback(async () => {
    const media = player.current;
    if (!media) throw new Error("视频未加载");
    // The current playback state is useful evidence. The object URL stays in this document.
    return {
      capturedAt: Date.now(), html: `<video data-time-ms="${Math.round(media.currentTime * 1000)}"></video>`,
      title: "", location: "", truncated: false, viewportWidth: media.clientWidth,
      viewportHeight: media.clientHeight, scrollX: 0, scrollY: 0, activeElement: "", mutationCount: 0,
    };
  }, [player]);

  const requestRenderedSnapshot = useCallback(async (): Promise<PixelSnapshot> => {
    const media = player.current;
    if (!media?.videoWidth || !media.videoHeight) throw new Error("等待视频首帧后再采集");
    const scale = Math.min(1, 1280 / Math.max(media.videoWidth, media.videoHeight));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(media.videoWidth * scale));
    canvas.height = Math.max(1, Math.round(media.videoHeight * scale));
    const context = canvas.getContext("2d");
    if (!context) throw new Error("浏览器无法保存当前视频帧");
    context.drawImage(media, 0, 0, canvas.width, canvas.height);
    const blob = await new Promise<Blob | null>(resolve => canvas.toBlob(resolve, "image/webp", 0.83));
    if (!blob) throw new Error("视频帧编码失败");
    return { blob, width: canvas.width, height: canvas.height, mode: "dom-render", capturedAt: Date.now() };
  }, [player]);

  return <div className="gh-preview-viewport relative flex min-h-0 min-w-0 flex-1 items-center justify-center bg-black p-4">
    <video ref={setVideo} src={url} controls playsInline className="max-h-full max-w-full"
      onLoadedData={event => { setReady(true); log(event.currentTarget, "视频首帧已加载"); }}
      onPlay={event => log(event.currentTarget, "播放")}
      onPause={event => log(event.currentTarget, "暂停")}
      onSeeked={event => log(event.currentTarget, "跳转时间点")}
      onError={event => { setReady(false); log(event.currentTarget, "视频无法播放", "error"); }} />
    <VideoTimeAnnotation video={video} />
    <PreviewRuntimeControls frameRef={player} ready={ready} entryPath={path} sourceVersion={version}
      runtimeLog={runtimeLog} requestDomSnapshot={requestDomSnapshot}
      requestRenderedSnapshot={requestRenderedSnapshot} allowCapture={allowCapture} onSubmit={onSubmit} />
  </div>;
}
