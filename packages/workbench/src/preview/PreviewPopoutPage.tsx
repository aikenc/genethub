import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { SessionArtifactBundle } from "@genehub/proto";

import { emitClientDiagnostic, registerDiagnosticClient } from "../diagnostics";
import type { Host } from "../host";
import { Client } from "../protocol/client";
import { readRtcEnabled } from "../settings/rtc";
import { redeemPreviewShare, type PreviewShareCredential } from "./PreviewShareButton";
import { AssetPreviewPage } from "./AssetPreviewPage";
import { IndependentPreviewLaunch } from "./IndependentPreviewLaunch";
import { previewFeedback } from "./fileFeedback";
import { PreviewReturn } from "./independentPreviewTab";
import { PreviewTimeline, usePreviewTimeline } from "./PreviewTimeline";
import { PreviewShell, PreviewProductFeedbackContext } from "./PreviewToolbar";
import {
  createPreviewPopoutChannel,
  previewPopoutArtifact,
  previewPopoutReady,
  takePreviewPopoutBridge,
  type PortablePreviewTicket,
  type PreviewPopoutContext,
} from "./popout";
import { runtimeArtifactDraftLine } from "./sessionArtifactUpload";
import type { AssetPreviewLocation } from "./url";

export function PreviewPopoutPage({
  source,
  context,
  portableTicket = null,
  shareCredential = null,
  host,
  onReportProduct = null,
  independent = false,
}: {
  source: AssetPreviewLocation;
  context: PreviewPopoutContext | null;
  portableTicket?: PortablePreviewTicket | null;
  shareCredential?: PreviewShareCredential | null;
  host?: Host;
  onReportProduct?: (() => void) | null;
  independent?: boolean;
}) {
  const directoryShare = source.directoryShare === true;
  const timeline = usePreviewTimeline();
  const mark = timeline.mark;
  const channelRef = useRef<ReturnType<typeof createPreviewPopoutChannel> | null>(null);
  const [savedWorkspacePath, setSavedWorkspacePath] = useState<string | null>(null);
  const usesShare = independent && !!shareCredential;
  const inherited = useMemo(
    () => (context && !usesShare && !directoryShare ? takePreviewPopoutBridge(context, source) : null),
    [context, source.deviceHandle, source.path, source.workspaceHandle, usesShare, directoryShare],
  );
  const effectiveContext = inherited?.context ?? context;
  const sharedClient = inherited?.client ?? null;
  const malformedShare = independent && !shareCredential
    && (directoryShare || new URLSearchParams(window.location.hash.slice(1)).has("genehubPreviewShare"));

  // The feedback launcher is a sibling of this page in a standalone preview,
  // outside the normal workbench store. Publish the inherited client through
  // the same explicit diagnostics registry used by portable preview links so
  // feedback can attach the source session after the user confirms it.
  useEffect(() => {
    if (!sharedClient) return;
    return registerDiagnosticClient(sharedClient);
  }, [sharedClient]);

  // A copied link opened in a fresh browser has no opener to inherit from;
  // the fragment-carried one-time Hub ticket is its whole credential. The
  // ticket is spent by this dial, so reconnect after a drop is impossible —
  // the page then says the link expired instead of silently retrying.
  const [portable, setPortable] = useState<
    | { kind: "connecting" }
    | { kind: "ready"; client: Client; directorySource?: AssetPreviewLocation }
    | { kind: "failed"; message: string }
    | null
  >(null);
  useEffect(() => {
    if ((!portableTicket && !shareCredential) || sharedClient) {
      setPortable(null);
      return;
    }
    const cancellation = new AbortController();
    const { signal } = cancellation;
    let cancelled = false;
    let owned: Client | null = null;
    let unregisterDiagnosticClient: (() => void) | null = null;
    setPortable({ kind: "connecting" });
    void (async () => {
      try {
        await Promise.resolve();
        if (cancelled) return;
        if (shareCredential) mark("redeeming-share");
        const shareDial = shareCredential ? await redeemPreviewShare(shareCredential, signal) : null;
        if (cancelled) return;
        if (shareCredential) mark("share-redeemed");
        mark("connecting");
        owned = new Client({
          url: shareDial?.url ?? portableTicket!.url,
          fabricRouteTicket: shareDial?.fabricRouteTicket ?? portableTicket?.fabricRouteTicket,
          channelCredential: shareDial?.channelCredential ?? (portableTicket ? {
            capabilityId: portableTicket.channelCapability,
            secret: portableTicket.channelSecret,
          } : undefined),
          fabricAuthorizationExpiresAt: shareDial?.fabricAuthorizationExpiresAt,
          redial: shareCredential ? signal => redeemPreviewShare(shareCredential, signal) : undefined,
          rtcEnabled: shareCredential ? false : readRtcEnabled(),
          onDiagnostic: emitClientDiagnostic,
        });
        unregisterDiagnosticClient = registerDiagnosticClient(owned);
        owned.connect();
        await untilReady(owned);
        const deviceHandle = owned.identity?.machineId;
        if (!deviceHandle || (!directoryShare && deviceHandle !== source.deviceHandle)) {
          throw new Error("链接指向的设备与当前连接不一致");
        }
        let directorySource: AssetPreviewLocation | undefined;
        if (directoryShare) {
          const result = await previewFeedback(owned, "", { kind: "directoryShareTarget" });
          if (result.kind !== "directoryTarget") throw new Error("目录分享入口不可用");
          const params = new URLSearchParams(window.location.search);
          directorySource = {
            deviceHandle, workspaceHandle: result.data.workspaceId, path: result.data.path,
            directorySitePrefix: result.data.sitePrefix, docQuery: params.get("docQuery") ?? undefined,
            docFragment: params.get("docFragment") ?? undefined,
          };
        }
        if (cancelled) {
          owned.close();
          return;
        }
        mark("connected");
        setPortable({ kind: "ready", client: owned, directorySource });
      } catch (error) {
        unregisterDiagnosticClient?.();
        owned?.close();
        if (!cancelled) {
          mark("failed");
          const message = error instanceof Error ? error.message : "";
          setPortable({
            kind: "failed",
            message: shareCredential ? `分享预览暂时不可用：${message}。可刷新页面重试。` : `预览链接已失效，请回到原设备重新复制。${message}`.trim(),
          });
        }
      }
    })();
    return () => {
      cancelled = true;
      cancellation.abort();
      unregisterDiagnosticClient?.();
      owned?.close();
    };
  }, [
    portableTicket,
    shareCredential,
    sharedClient,
    mark,
    source.deviceHandle,
    directoryShare,
  ]);

  useEffect(() => {
    if (!effectiveContext) return;
    const channel = createPreviewPopoutChannel(() => {});
    channelRef.current = channel;
    return () => {
      channelRef.current = null;
      channel.close();
    };
  }, [effectiveContext]);

  const reportReady = useCallback(() => {
    if (!effectiveContext) return;
    channelRef.current?.post(previewPopoutReady(effectiveContext));
  }, [effectiveContext]);

  const reportSaved = useCallback(
    (bundle: SessionArtifactBundle) => {
      if (!effectiveContext?.sessionId) return;
      setSavedWorkspacePath(bundle.workspacePath);
      channelRef.current?.post(
        previewPopoutArtifact(
          { id: effectiveContext.id, sessionId: effectiveContext.sessionId },
          bundle.workspacePath,
        ),
      );
    },
    [effectiveContext],
  );

  const portableClient = portable?.kind === "ready" ? portable.client : null;

  if (malformedShare || ((portableTicket || shareCredential) && !sharedClient && portable?.kind !== "ready")) {
    const problem = malformedShare ? "分享链接无效" : portable?.kind === "failed" ? portable.message : null;
    return <main className="flex h-full min-h-0 flex-col bg-bg text-fg">
      <PreviewShell showFeedback={false} navigation={<PreviewReturn owner={!shareCredential && !malformedShare} />}
        information={<PreviewTimeline previewId={timeline.previewId} events={timeline.events} />}>
        <p role={problem ? "alert" : "status"} className="m-auto p-6 text-center text-sm text-muted">
          {problem || "正在连接资源所在的设备…"}
        </p>
      </PreviewShell>
    </main>;
  }
  if (independent) {
    return <IndependentPreviewLaunch
      source={portable?.kind === "ready" && portable.directorySource ? portable.directorySource : source}
      timeline={timeline}
      host={host}
      client={sharedClient ?? portableClient}
      staticOnly={new URLSearchParams(window.location.search).get("service") === "0"}
      review={new URLSearchParams(window.location.search).get("review") === "1"}
      feedbackScope={shareCredential ? shareStorageScope(shareCredential.token) : "owner"}
    />;
  }

  return (
    <PreviewProductFeedbackContext.Provider value={onReportProduct}>
    <>
      <AssetPreviewPage
        source={source}
        timeline={timeline}
        host={host}
        client={sharedClient ?? portableClient}
        runtimeSessionId={effectiveContext?.sessionId ?? null}
        annotationWrite={sharedClient != null || !!shareCredential}
        shareAccess={!!shareCredential}
        preferIndependent={!context && !portableTicket && !shareCredential && !window.location.hash
          && !new URLSearchParams(window.location.search).has("previewCompatibility")}
        feedbackAccessScope={shareCredential ? shareStorageScope(shareCredential.token) : "owner"}
        navigation={<PreviewReturn owner={!shareCredential} />}
        onRuntimeArtifactSaved={effectiveContext?.sessionId ? reportSaved : undefined}
        onRuntimeReady={effectiveContext ? reportReady : undefined}
      />
      {savedWorkspacePath ? (
        <RuntimeArtifactReceipt
          key={savedWorkspacePath}
          workspacePath={savedWorkspacePath}
          onClose={() => setSavedWorkspacePath(null)}
        />
      ) : null}
    </>
    </PreviewProductFeedbackContext.Provider>
  );
}

function untilReady(client: Client): Promise<void> {
  if (client.connectionState === "ready") return Promise.resolve();
  return new Promise((resolve, reject) => {
    let stop = () => {};
    const timer = setTimeout(() => {
      stop();
      reject(new Error("连接超时"));
    }, 15_000);
    stop = client.onStateChange((state) => {
      if (state === "ready") {
        clearTimeout(timer);
        stop();
        resolve();
      } else if (state === "closed") {
        clearTimeout(timer);
        stop();
        reject(new Error(client.failure?.message ?? "设备拒绝了连接"));
      }
    });
  });
}

function RuntimeArtifactReceipt({
  workspacePath,
  onClose,
}: {
  workspacePath: string;
  onClose: () => void;
}) {
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const draftLine = runtimeArtifactDraftLine(workspacePath);

  const copy = async () => {
    try {
      if (!navigator.clipboard?.writeText) throw new Error("clipboard unavailable");
      await navigator.clipboard.writeText(draftLine);
      setCopyState("copied");
    } catch {
      setCopyState("failed");
    }
  };

  return (
    <div className="fixed inset-0 z-[70] flex items-center justify-center bg-black/45 p-4">
      <section
        role="dialog"
        aria-modal="true"
        aria-label="运行产物已保存"
        className="w-full max-w-lg rounded-xl border border-line bg-surface p-4 text-fg shadow-2xl"
      >
        <h2 className="text-sm font-medium">运行产物已保存</h2>
        <p className="mt-1 text-xs text-muted">
          原窗口在线时会自动加入输入框；也可以复制下面这行手动粘贴。
        </p>
        <textarea
          aria-label="运行产物引用"
          className="mt-3 h-20 w-full resize-none rounded border border-line bg-bg p-2 font-mono text-xs text-fg outline-none focus:border-accent"
          readOnly
          value={draftLine}
          onFocus={(event) => event.currentTarget.select()}
        />
        {copyState === "failed" ? (
          <p role="alert" className="mt-2 text-xs text-danger">
            自动复制失败，请长按或选中上面的内容复制。
          </p>
        ) : null}
        <div className="mt-3 flex justify-end gap-2">
          <button
            type="button"
            className="rounded border border-line px-3 py-1.5 text-xs hover:bg-raised"
            onClick={onClose}
          >
            关闭
          </button>
          <button
            type="button"
            className="rounded bg-accent px-3 py-1.5 text-xs text-white hover:opacity-90"
            onClick={() => void copy()}
          >
            {copyState === "copied" ? "已复制" : "复制"}
          </button>
        </div>
      </section>
    </div>
  );
}

// A storage discriminator, never an authorization proof. Do not persist the link token.
function shareStorageScope(token: string): string {
  let hash = 2166136261;
  for (const char of token) hash = Math.imul(hash ^ char.charCodeAt(0), 16777619);
  return `share:${(hash >>> 0).toString(16)}`;
}
