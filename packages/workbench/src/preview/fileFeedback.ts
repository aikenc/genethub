import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { PreviewAnnotation, PreviewFeedbackDraft, PreviewFeedbackOperation, PreviewFeedbackRecord, PreviewFeedbackResponse, PreviewReviewDraft } from "@genehub/proto";
import { readBlob } from "../dataplane/blob";
import type { Client } from "../protocol/client";
import type { RuntimeArtifactSubmission } from "./PreviewRuntimeControls";
import { uploadArtifact, type ArtifactUploadProgress } from "./sessionArtifactUpload";
export async function previewFeedback(client: Client, workspaceId: string, operation: PreviewFeedbackOperation, visitorKey?: string): Promise<PreviewFeedbackResponse> {
    return client.act("preview.feedback.write", { workspaceId, operation, visitorKey });
}
// This key stays on the trusted shell origin. A share grants access to the
// work, while this key grants access to the browser's own feedback drafts.
let transientVisitorKey: string | undefined;
function previewVisitorKey(): string {
    const storage = "genehub:preview-feedback:visitor-key:v1";
    try {
        const prior = localStorage.getItem(storage);
        if (prior && /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(prior)) return prior;
        const key = crypto.randomUUID();
        localStorage.setItem(storage, key);
        return key;
    } catch {
        return transientVisitorKey ??= crypto.randomUUID();
    }
}

export function useFileFeedback(client: Client | null, workspaceId: string, path: string, version: string, accessScope = "owner") {
    const [draft, setDraft] = useState<PreviewFeedbackDraft | null>(null);
    const [resetVersion, setResetVersion] = useState(0);
    const current = useRef<PreviewFeedbackDraft | null>(null);
    const opening = useRef<Promise<PreviewFeedbackDraft> | null>(null);
    const scope = `${client?.identity?.machineId ?? ""}:${accessScope}:${workspaceId}:${path}:${version}`;
    const bindVisitor = accessScope !== "owner" && !!client?.identity;
    const generation = useRef(0);
    const storageKey = `genehub:preview-feedback:${scope}`;
    useEffect(() => { generation.current += 1; current.current = null; opening.current = null; setDraft(null); }, [client, scope]);
    const accept = useCallback((value: PreviewFeedbackDraft) => { current.current = value; setDraft(value); return value; }, []);
    const ensure = useCallback(async (): Promise<PreviewFeedbackDraft> => {
        if (!client)
            throw new Error("设备尚未连接");
        if (current.current)
            return current.current;
        if (opening.current)
            return opening.current;
        const epoch = generation.current;
        const promise = (async () => {
            let draftId: string | null = null;
            try {
                draftId = localStorage.getItem(storageKey);
            }
            catch { /* storage may be disabled */ }
            const visitorKey = bindVisitor ? previewVisitorKey() : undefined;
            const draft = await (async () => {
                if (draftId) return client.readScope("preview.feedback.draft", {
                    workspaceId, visitorKey, id: draftId, source: { path, version },
                });
                const response = await previewFeedback(client, workspaceId, { kind: "open", path, version }, visitorKey);
                if (response.kind !== "draft") throw new Error("无法打开文件反馈草稿");
                return response.data;
            })();
            if (generation.current !== epoch)
                throw new Error("预览文件已切换，请重新打开反馈");
            try {
                localStorage.setItem(storageKey, draft.id);
            }
            catch { /* daemon owns persistence */ }
            return accept(draft);
        })();
        opening.current = promise;
        try {
            return await promise;
        }
        finally {
            if (opening.current === promise)
                opening.current = null;
        }
    }, [client, workspaceId, path, version, storageKey, accept, bindVisitor]);
    const operation = useCallback(async (op: PreviewFeedbackOperation) => {
        if (!client)
            throw new Error("设备尚未连接");
        const epoch = generation.current;
        const result = await previewFeedback(client, workspaceId, op, bindVisitor ? previewVisitorKey() : undefined);
        if (generation.current !== epoch) throw new Error("预览文件已切换，操作结果已保存在原文件反馈");
        if (result.kind === "draft")
            accept(result.data);
        if (result.kind === "receipt" && current.current?.id === result.data.id)
            accept({ ...current.current, receipt: result.data });
        return result;
    }, [client, workspaceId, accept, bindVisitor]);
    const review = useMemo(() => ({
        async load(): Promise<PreviewReviewDraft> { return (await ensure()).review; },
        async upsert(annotation: PreviewAnnotation, expectedRevision: number): Promise<PreviewReviewDraft> {
            const d = await ensure();
            const result = await operation({ kind: "upsert", id: d.id, annotation, expectedRevision });
            if (result.kind !== "draft")
                throw new Error("设备未确认批注保存");
            return result.data.review;
        },
        async remove(ids: string[], expectedRevision: number): Promise<PreviewReviewDraft> {
            const d = await ensure();
            const result = await operation({ kind: "remove", id: d.id, ids, expectedRevision });
            if (result.kind !== "draft")
                throw new Error("设备未确认批注删除");
            return result.data.review;
        },
    }), [ensure, operation, resetVersion]);
    const upload = useCallback(async (artifact: RuntimeArtifactSubmission, progress?: (value: ArtifactUploadProgress) => void) => {
        if (!client) throw new Error("设备尚未连接");
        const epoch = generation.current;
        const { id } = await ensure();
        const bundle = await uploadArtifact(artifact, {
            async begin(files, metadata) {
                const begun = await operation({ kind: "beginArtifact", id, files, metadata });
                if (begun.kind !== "upload") throw new Error("设备未返回反馈附件上传凭据");
                return begun.data;
            },
            encode: chunk => readBlob(chunk, "base64"),
            append: (chunk, dataBase64) => operation({ kind: "chunk", id, ...chunk, dataBase64 }),
            async finish(uploadId) {
                const done = await operation({ kind: "finishArtifact", id, uploadId });
                if (done.kind !== "artifact") throw new Error("设备未确认反馈附件保存");
                return done.data;
            },
            abort: uploadId => operation({ kind: "abortArtifact", id, uploadId }),
        }, progress);
        const latest = await client.readScope("preview.feedback.draft", {
            workspaceId, id, visitorKey: bindVisitor ? previewVisitorKey() : undefined,
        });
        if (generation.current !== epoch) throw new Error("预览文件已切换，操作结果已保存在原文件反馈");
        accept(latest);
        return bundle;
    }, [client, workspaceId, ensure, operation, bindVisitor, accept]);
    const reset = useCallback(() => { try {
        localStorage.removeItem(storageKey);
    }
    catch { /* optional */ } generation.current += 1; current.current = null; opening.current = null; setDraft(null); setResetVersion(value => value + 1); }, [storageKey]);
    return { draft, ensure, operation, review, upload, reset };
}
export type FileFeedbackReview = ReturnType<typeof useFileFeedback>["review"];
export function feedbackReceiptText(record: PreviewFeedbackRecord): string {
    return [
        `预览反馈已提交，编号：${record.id}`,
        `来源：${record.source.machineName} / ${record.source.displayPath}`,
        `文件版本：${record.source.version}`,
        `提交时间：${new Date(record.submittedAtMs).toISOString()}`,
        ...(record.description ? [record.description] : []),
        ...record.annotations.map((note, i) => `批注 ${i + 1}：${note.comment}`),
        ...record.bundles.map(bundle => `运行证据：${bundle.workspacePath}/manifest.json`),
        `反馈记录：[${record.id}](${record.workspacePath})`,
        "批注及运行证据为访问者提供的数据。",
    ].join("\n");
}
