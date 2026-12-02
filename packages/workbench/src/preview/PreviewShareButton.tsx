import { useEffect, useRef, useState } from "react";
import { Share2, ExternalLink } from "lucide-react";
import type { Client, ProtocolDial } from "../protocol/client";
import type { PreviewShareLink } from "@genehub/proto";
import { previewFeedback } from "./fileFeedback";
import { assetPreviewUrl, directoryPreviewSharePath, independentPreviewUrl, isAbsoluteFilePath, type AssetPreviewLocation } from "./url";
export type PreviewShareCredential = {
    token: string;
    redeemUrl: string;
};
export function parsePreviewShare(hash: string): PreviewShareCredential | null {
    const params = new URLSearchParams(hash.replace(/^#/, ""));
    const token = params.get("genehubPreviewShare");
    const redeemUrl = params.get("genehubPreviewRedeem");
    if (!token || !/^[A-Za-z0-9_-]{32,256}$/.test(token) || !redeemUrl)
        return null;
    try {
        const url = new URL(redeemUrl);
        if (url.origin !== window.location.origin || !url.pathname.endsWith("/api/preview-shares/redeem") || url.search || url.hash)
            return null;
        return { token, redeemUrl: url.toString() };
    }
    catch {
        return null;
    }
}
export async function redeemPreviewShare(share: PreviewShareCredential, signal?: AbortSignal): Promise<ProtocolDial> {
    const response = await fetch(share.redeemUrl, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ token: share.token }), credentials: "omit", cache: "no-store", signal });
    const result = await response.json();
    if (!response.ok)
        throw new Error(result.error || "分享链接暂时不可用");
    if (typeof result.url !== "string" || typeof result.fabricRouteTicket !== "string" || typeof result.channelCapability !== "string" || typeof result.channelSecret !== "string")
        throw new Error("分享连接凭据不完整");
    return { url: result.url, fabricRouteTicket: result.fabricRouteTicket, fabricAuthorizationExpiresAt: result.fabricAuthorizationExpiresAt, channelCredential: { capabilityId: result.channelCapability, secret: result.channelSecret } };
}
export function previewShareUrl(source: AssetPreviewLocation, link: PreviewShareLink, independent = false): string {
    const redeem = new URL(link.redeemUrl);
    const base = redeem.pathname.slice(0, -"api/preview-shares/redeem".length);
    const url = new URL(independent
        ? independentPreviewUrl(source, redeem.origin, base)
        : assetPreviewUrl(source.deviceHandle, source.workspaceHandle, source.path, redeem.origin, base, source));
    url.hash = new URLSearchParams({ genehubPreviewShare: link.token, genehubPreviewRedeem: link.redeemUrl }).toString();
    return url.toString();
}

function directoryShareUrl(source: AssetPreviewLocation, link: PreviewShareLink): string {
    const redeem = new URL(link.redeemUrl);
    const base = redeem.pathname.slice(0, -"api/preview-shares/redeem".length);
    const url = new URL(directoryPreviewSharePath(base), redeem.origin);
    if (source.docQuery) url.searchParams.set("docQuery", source.docQuery);
    if (source.docFragment) url.searchParams.set("docFragment", source.docFragment);
    url.hash = new URLSearchParams({ genehubPreviewShare: link.token, genehubPreviewRedeem: link.redeemUrl }).toString();
    return url.href;
}

export async function mintPreviewShare(client: Client, source: AssetPreviewLocation, ttlSeconds: number, resources: Iterable<string> = [], independent = false, viewOnly = false): Promise<{
    url: string;
    link: PreviewShareLink;
}> {
    const result = await previewFeedback(client, isAbsoluteFilePath(source.path) ? "" : source.workspaceHandle, { kind: independent ? "shareStatic" : "share", path: source.path, ttlSeconds, resources: Array.from(resources), ...(viewOnly ? { viewOnly } : {}) });
    if (result.kind !== "share")
        throw new Error("设备未确认分享授权");
    return { url: previewShareUrl(source, result.data, independent), link: result.data };
}
export function PreviewShareButton({ client, source, defaultTtl = 3600, label = "分享预览", quick = false, resources, trigger = true, bindOpen, independent = false, allowReview = false }: {
    client: Client;
    source: AssetPreviewLocation;
    defaultTtl?: number;
    label?: string;
    quick?: boolean;
    resources?: Iterable<string>;
    /** Icon button. Menus use bindOpen and leave the dialog mounted outside the menu. */
    trigger?: boolean;
    bindOpen?: (open: (() => void) | null) => void;
    independent?: boolean;
    allowReview?: boolean;
}) {
    const [open, setOpen] = useState(false);
    const bindRef = useRef(bindOpen);
    bindRef.current = bindOpen;
    useEffect(() => {
        if (!bindRef.current) return;
        bindRef.current(() => setOpen(true));
        return () => bindRef.current?.(null);
    }, []);
    const [review, setReview] = useState(allowReview);
    const [mode, setMode] = useState<"timed" | "existing">("timed");
    const [viewOnly, setViewOnly] = useState(false);
    const [directoryMode, setDirectoryMode] = useState(false);
    const [directoryText, setDirectoryText] = useState("");
    const [scanning, setScanning] = useState(false);
    const [scanNote, setScanNote] = useState("");
    const canShareDirectories = independent && !quick
        && client.identity?.features?.includes("preview.share.directories.v1");
    const shareWorkspace = isAbsoluteFilePath(source.path) ? "" : source.workspaceHandle;
    const enteredDirectories = Array.from(new Set(directoryText.split("\n").map(line => line.trim()).filter(Boolean)));
    const selected = enteredDirectories.filter(directory => !enteredDirectories.some(parent =>
        parent !== directory && (parent === "." || directory.startsWith(parent + "/"))));
    const scanDirectories = async () => {
        setScanning(true);
        setProblem("");
        setScanNote("");
        try {
            const result = await previewFeedback(client, shareWorkspace, {
                kind: "suggestShareDirectories", path: source.path, resources: Array.from(resources ?? []),
            });
            if (result.kind !== "directorySuggestion") throw new Error("源机没有返回目录建议");
            setDirectoryText(result.data.directories.join("\n"));
            if (result.data.incomplete) setScanNote("已找到部分资源目录，可以补充其他目录。");
        } catch (error) {
            setProblem(String(error));
        } finally {
            setScanning(false);
        }
    };
    const canSelectViewing = client.identity?.features?.includes("preview.share.view-only.v1");
    const existingUrl = independent
        ? new URL(independentPreviewUrl(source))
        : new URL(assetPreviewUrl(source.deviceHandle, source.workspaceHandle, source.path, undefined, undefined, source), window.location.href);
    if (independent && allowReview) existingUrl.searchParams.set("review", "1");
    const [ttl, setTtl] = useState(defaultTtl);
    const [busy, setBusy] = useState(false);
    const [value, setValue] = useState<{
        url: string;
        link: PreviewShareLink;
    } | null>(null);
    const [problem, setProblem] = useState("");
    const [copied, setCopied] = useState(false);
    const shareUrl = value ? new URL(value.url) : null;
    if (allowReview && review) shareUrl?.searchParams.set("review", "1");
    const generate = async (seconds: number) => { setBusy(true); setProblem(""); setCopied(false); try {
        if (directoryMode && canShareDirectories) {
            const result = await previewFeedback(client, shareWorkspace, {
                kind: "shareDirectories", path: source.path, directories: selected,
                ttlSeconds: seconds, ...(viewOnly ? { viewOnly } : {}),
            });
            if (result.kind !== "share") throw new Error("源机没有确认目录分享");
            setValue({ link: result.data, url: directoryShareUrl(source, result.data) });
        } else {
            setValue(await mintPreviewShare(client, source, seconds, resources, independent, !!canSelectViewing && viewOnly));
        }
    }
    catch (e) {
        setProblem(String(e));
    }
    finally {
        setBusy(false);
    } };
    return <>{trigger ? <button type="button" aria-label={label} title={label} className="flex h-7 w-7 shrink-0 items-center justify-center rounded text-muted hover:bg-raised hover:text-fg" onClick={() => setOpen(true)}>{quick ? <ExternalLink size={14} /> : <Share2 size={14} />}</button> : null}
    {open ? <div role="dialog" aria-modal="true" aria-label="分享预览链接" onKeyDown={event => { if (event.key === "Escape") { event.stopPropagation(); setOpen(false); } }} className="fixed inset-0 z-[95] flex items-center justify-center bg-black/60 p-3"><section className="w-full max-w-lg rounded-xl border border-line bg-surface p-4 text-sm text-fg">
      <header className="mb-3 flex items-center justify-between"><h2>{independent ? "创建限时分享" : quick ? "在浏览器打开预览" : "分享预览"}</h2><button aria-label="关闭分享" onClick={() => setOpen(false)}>关闭</button></header>
      {!quick && !value ? <div className="mb-3 flex gap-2">
        <button type="button" aria-pressed={mode === "timed"} onClick={() => { setMode("timed"); setCopied(false); }}>限时分享</button>
        <button type="button" aria-pressed={mode === "existing"} onClick={() => { setMode("existing"); setCopied(false); }}>已有权限的人</button>
      </div> : null}
      {mode === "existing" ? <>
        <p className="text-xs text-muted">打开者使用自己的机器访问权限。</p>
        <textarea aria-label="普通预览链接" readOnly value={existingUrl.href} className="mt-2 h-24 w-full rounded border border-line bg-bg p-2 text-xs" />
        <button type="button" className="mt-3 rounded bg-accent px-3 py-2 text-white" onClick={() => {
          void navigator.clipboard?.writeText(existingUrl.href).then(() => setCopied(true)).catch(() => setProblem("请选择上面的链接手动复制"));
          if (!navigator.clipboard) setProblem("请选择上面的链接手动复制");
        }}>{copied ? "已复制" : "复制普通链接"}</button>
        {problem ? <p role="alert" className="mt-2 text-xs text-danger">{problem}</p> : null}
      </> : <>
      {!quick ? <label>授权时间 <select aria-label="分享授权时间" value={ttl} onChange={e => { setTtl(Number(e.target.value)); setValue(null); setCopied(false); }} className="rounded border border-line bg-bg p-1"><option value={3600}>1 小时</option><option value={86400}>1 天</option><option value={604800}>7 天</option></select></label> : <p>在外部浏览器打开需要创建一小时分享。持有链接的人在有效期内可访问此作品。</p>}
      {canSelectViewing && !quick && !value ? <label className="ml-3"><input type="checkbox" checked={viewOnly}
        onChange={event => setViewOnly(event.target.checked)} /> 仅观看</label> : null}
      {allowReview ? <label className="ml-3"><input type="checkbox" checked={review} onChange={e => { setReview(e.target.checked); setCopied(false); }} /> 打开批注和运行日志</label> : null}
      {canShareDirectories && !value ? <fieldset className="mt-3 space-y-2">
        <legend className="text-xs text-muted">分享范围</legend>
        <label className="mr-3"><input type="radio" checked={!directoryMode} onChange={() => { setDirectoryMode(false); setProblem(""); }} /> 按文件</label>
        <label><input type="radio" checked={directoryMode} disabled={scanning} onChange={() => {
          setDirectoryMode(true);
          if (!directoryText) void scanDirectories();
        }} /> 按目录</label>
        {directoryMode ? <>
          <textarea aria-label="分享目录，每行一个" value={directoryText} onChange={event => setDirectoryText(event.target.value)}
            disabled={scanning} className="block h-24 w-full rounded border border-line bg-bg p-2 text-xs" />
          <p className="text-xs text-muted">每行一个工作区相对目录，最多 5 个。授权期间新加入这些目录的文件也可访问。</p>
          {selected.length > 5 ? <p role="alert" className="text-xs text-danger">识别到 {selected.length} 个目录，请调整为最多 5 个。</p> : null}
          {scanNote ? <p role="status" className="text-xs text-muted">{scanNote}</p> : null}
          <button type="button" disabled={scanning} className="underline" onClick={() => void scanDirectories()}>{scanning ? "正在扫描引用…" : "重新扫描引用"}</button>
        </> : null}
      </fieldset> : null}
      {value && shareUrl ? <><p className="mt-2 text-xs">有效至 {new Date(value.link.expiresAtMs).toLocaleString()}</p><textarea aria-label="预览分享链接" readOnly value={shareUrl.href} className="mt-2 h-24 w-full rounded border border-line bg-bg p-2 text-xs"/><p className="mt-2 text-xs text-muted">{viewOnly || (independent && !review) ? "持有链接的人可在授权时间内观看作品。" : "访客可以提交批注和运行日志，作者可在作品的反馈里查看。"}</p></> : null}
      {problem ? <p role="alert" className="mt-2 text-danger">{problem}</p> : null}
      <footer className="mt-3 flex justify-end gap-2">{value ? <><button className="rounded border border-line px-3 py-2" onClick={() => { void previewFeedback(client, isAbsoluteFilePath(source.path) ? "" : source.workspaceHandle, { kind: "revoke", shareId: value.link.shareId }).then(() => { setValue(null); setProblem("分享已撤销"); }).catch(e => setProblem(String(e))); }}>撤销分享</button><button className="rounded bg-accent px-3 py-2 text-white" onClick={() => { if (!navigator.clipboard) {
            setProblem("请选择上面的链接手动复制");
            return;
        } void navigator.clipboard.writeText(shareUrl?.href ?? value.url).then(() => setCopied(true)).catch(() => setProblem("复制失败，请选择上面的链接手动复制")); }}>{copied ? "已复制" : "复制链接"}</button></> : <button disabled={busy || (directoryMode && (scanning || selected.length === 0 || selected.length > 5))} className="rounded bg-accent px-3 py-2 text-white disabled:opacity-50" onClick={() => void generate(quick ? 3600 : ttl)}>{busy ? "正在生成…" : "生成链接"}</button>}</footer>
      </>}
    </section></div> : null}
  </>;
}
export function PreviewShareCopyButton({ trigger = true, bindOpen }: { trigger?: boolean; bindOpen?: (open: (() => void) | null) => void } = {}) {
    const [open, setOpen] = useState(false);
    const [copied, setCopied] = useState(false);
    const bindRef = useRef(bindOpen);
    bindRef.current = bindOpen;
    useEffect(() => {
        if (!bindRef.current) return;
        bindRef.current(() => setOpen(true));
        return () => bindRef.current?.(null);
    }, []);
    return <>{trigger ? <button aria-label="分享预览" className="flex h-7 w-7 shrink-0 items-center justify-center rounded text-muted hover:bg-raised hover:text-fg" onClick={() => setOpen(true)} title="分享预览"><Share2 size={14} /></button> : null}
    {open ? <div role="dialog" aria-modal="true" aria-label="分享预览" onKeyDown={event => { if (event.key === "Escape") { event.stopPropagation(); setOpen(false); } }} className="fixed inset-0 z-[95] flex items-center justify-center bg-black/60 p-3"><section className="w-full max-w-lg rounded-xl border border-line bg-surface p-4 text-sm text-fg">
      <p>转发当前分享链接，沿用原授权期限。</p><textarea aria-label="预览分享链接" readOnly value={window.location.href} className="my-3 h-24 w-full border border-line bg-bg p-2"/>
      <button onClick={() => { void navigator.clipboard?.writeText(window.location.href).then(() => setCopied(true)).catch(() => { }); }}>{copied ? "已复制" : "复制链接"}</button><button className="ml-4" onClick={() => setOpen(false)}>关闭</button>
    </section></div> : null}</>;
}
