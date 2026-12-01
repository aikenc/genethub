import { useCallback, useRef, useState } from "react";

const stageLabels = {
  "reading-entry": "读取入口文件",
  "entry-read": "入口文件已读取",
  clicked: "从工作区打开",
  "redeeming-share": "兑换分享权限",
  "share-redeemed": "已兑换分享权限",
  "locating-device": "查找源机",
  "device-located": "已找到源机",
  connecting: "连接源机",
  connected: "源机已连接",
  "discovering-service": "查询登记服务",
  "requesting-grant": "申请预览凭证",
  "grant-received": "收到预览凭证",
  "restoring-storage": "恢复作品存档",
  "loading-document": "加载作品",
  "document-loaded": "作品页面已载入",
  "tools-delayed": "预览工具连接超时",
  "tools-ready": "预览工具已就绪",
  failed: "预览启动失败",
} as const;

export type PreviewStage = keyof typeof stageLabels;
export type PreviewTimelineEvent = { stage: PreviewStage; elapsedMs: number; attempt: number };
export type PreviewResourceSummary = {
  requests: number;
  transferredBytes: number;
  repeatedBytes: number;
  unmeasured: number;
  lastCompletedMs: number;
};
export const previewClickKey = "genehub:preview-click";

const handoffKey = "genehub:preview-timeline-handoff";

function readTimelineHandoff(): { previewId: string; start: number; attempt: number; events: PreviewTimelineEvent[] } | null {
  if (!new URLSearchParams(location.search).has("previewCompatibility")) return null;
  try {
    const value = JSON.parse(sessionStorage.getItem(handoffKey) ?? "null");
    if (value && typeof value.previewId === "string" && Number.isFinite(value.start)
      && Number.isInteger(value.attempt) && Array.isArray(value.events) && Date.now() - value.savedAt < 5_000) return value;
  } catch { /* Storage may be disabled. */ }
  return null;
}

export function usePreviewTimeline() {
  const [handoff] = useState(readTimelineHandoff);
  const [clicked] = useState(() => {
    try {
      const value = Number(sessionStorage.getItem(previewClickKey));
      if (value > 0 && value <= Date.now() && Date.now() - value < 120_000) return value;
    } catch { /* Direct entries may have storage disabled. */ }
    return null;
  });
  const [start] = useState(() => handoff?.start ?? clicked ?? Date.now());
  const attempt = useRef(handoff?.attempt ?? 1);
  const [previewId] = useState(() => handoff?.previewId ?? globalThis.crypto?.randomUUID?.() ?? `preview-${Date.now()}-${Math.random().toString(36).slice(2)}`);
  const [events, setEvents] = useState<PreviewTimelineEvent[]>(() => handoff?.events ?? (clicked
    ? [{ stage: "clicked", elapsedMs: 0, attempt: 1 }] : []));
  const mark = useCallback((stage: PreviewStage) => {
    const elapsedMs = Math.round(performance.timeOrigin + performance.now() - start);
    const number = attempt.current;
    setEvents(prior => prior.some(event => event.stage === stage && event.attempt === number)
      ? prior : [...prior, { stage, elapsedMs: Math.max(0, elapsedMs), attempt: number }]);
  }, [start]);
  const nextAttempt = useCallback(() => { attempt.current++; }, []);
  const saveForCompatibility = () => {
    try {
      sessionStorage.setItem(handoffKey, JSON.stringify({
        previewId, start, events, attempt: attempt.current + 1, savedAt: Date.now(),
      }));
    } catch { /* Compatibility can still open. */ }
  };
  return { previewId, events, mark, nextAttempt, saveForCompatibility };
}

export function previewStageLabel(event: PreviewTimelineEvent | undefined) {
  return stageLabels[event?.stage ?? "connecting"];
}

export function PreviewTimeline({ previewId, events, resources }: {
  previewId: string;
  events: PreviewTimelineEvent[];
  resources?: PreviewResourceSummary;
}) {
  const payload = JSON.stringify({ previewId, events, resources }, null, 2);
  return <section className="space-y-2" aria-label="加载时间线">
    <div className="flex items-center justify-between gap-2">
      <strong>加载时间线</strong>
      <a className="text-accent underline" download="preview-timeline.json"
        href={`data:application/json;charset=utf-8,${encodeURIComponent(payload)}`}>导出 JSON</a>
    </div>
    <ol className="space-y-1">
      {events.map(event => <li key={`${event.attempt}:${event.stage}`} className="flex justify-between gap-2">
        <span>{event.attempt > 1 ? `尝试 ${event.attempt} · ` : ""}{previewStageLabel(event)}</span>
        <span className="whitespace-nowrap tabular-nums">{event.elapsedMs} ms</span>
      </li>)}
    </ol>
    {resources ? <p className="text-muted">
      作品主页面 · 同源资源 {resources.requests} 次 · 实传 {resources.transferredBytes.toLocaleString()} B ·
      重复传输 {resources.repeatedBytes.toLocaleString()} B · 无传输数据 {resources.unmeasured} 次
    </p> : null}
  </section>;
}
