import type { CallerAuthority, PermissionRequest, ProviderOperationReceipt } from "@genehub/proto";
import { useEffect, useRef, useState } from "react";
import { settleScopeRead } from "../protocol/scope-cache";
import { useSourceCache } from "../protocol/scopes";
import { historySource, useWorkbench, useWorkbenchAction } from "../session/store";

type ConfirmedRequest = {
  actionId: string;
  operation: ProviderOperationReceipt;
  principal: CallerAuthority["principalType"];
  current(): boolean;
};

/** The secret belongs to this component until submitted directly to daemon. */
export function ProviderConfigurationCard({ request, sessionId }: { request: PermissionRequest; sessionId: string }) {
  const client = useWorkbench(state => state.client);
  const submit = useWorkbenchAction("provider.operation", receipt => {
    if (receipt.state === "saved") return receipt.validation.status === "ready"
      ? "模型服务已保存，认证与模型调用已验证。" : `模型服务已保存；${receipt.validation.detail}`;
  });
  const [requestView, setRequestView] = useState<ConfirmedRequest | null>(null);
  const [key, setKey] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const inFlight = useRef(false);
  const actionId = request.id.slice("provider-".length);
  const instance = client?.identity?.daemonInstanceId;
  const confirmed = () => requestView?.actionId === actionId && requestView.current() ? requestView : null;
  const visible = useSourceCache(client, confirmed, () => null);
  const operation = visible?.operation;
  const canSubmit = visible != null && authorized(visible.principal);
  useEffect(() => {
    setKey(""); setRequestView(null); setError(null);
    if (!client) return;
    let disposed = false;
    const current = historySource(useWorkbench.getState, client, sessionId, () => !disposed);
    void settleScopeRead(current, () => Promise.all([
      client.act("provider.operation", { sessionId, type: "get", actionId }),
      client.readScope<CallerAuthority>("caller.authority"),
    ]), ([operation, access]) => setRequestView({ actionId, operation, principal: access.principalType, current }),
    () => setError("无法读取配置请求，请重新连接后再试。"));
    return () => { disposed = true; };
  }, [client, instance, sessionId, actionId]);
  const answer = async (approved: boolean) => {
    const pending = confirmed();
    if (inFlight.current || !pending || !authorized(pending.principal)) return;
    const { operation, current } = pending;
    if (approved && (operation.state !== "pending" || (operation.keyRequired && !key))) return;
    inFlight.current = true; setBusy(true); setError(null);
    const credential = key || undefined;
    setKey("");
    try {
      await settleScopeRead(current, async () => {
        if (!approved && ["unknown", "applying", "saved"].includes(operation.state)) {
          await client?.act("session.respondPermission", { sessionId, requestId: request.id, outcome: { outcome: "canceled" } });
          return null;
        }
        return submit({ sessionId, type: "submit", actionId, approved, ...(approved && credential ? { apiKey: credential } : {}) });
      }, receipt => {
        if (receipt) setRequestView({ ...pending, operation: receipt });
        else if (receipt !== null) setError("未完成提交。请查看上方错误；需要时重新输入密钥。");
      }, () => setError("未完成操作，请重新连接并检查原配置回执。"));
    } finally { inFlight.current = false; setBusy(false); }
  };
  return <section className="rounded-xl border border-accent/60 bg-raised px-4 py-4" aria-label="模型服务配置确认">
    <h2 className="text-base font-semibold">{request.title}</h2>
    <p className="mt-1 text-sm text-muted">确认后保存到当前连接的机器，并验证模型调用；原会话会自动继续。</p>
    <p className="mt-3 whitespace-pre-wrap break-words text-sm">{request.detail}</p>
    <form className="mt-3 space-y-3" onSubmit={event => { event.preventDefault(); void answer(true); }}>
      <label className="block text-sm">API Key
        <input type="password" aria-label="Provider API Key" autoComplete="off" spellCheck={false}
          value={key} onChange={event => setKey(event.target.value)} disabled={busy || !canSubmit} maxLength={16384}
          placeholder={operation?.keyRequired ? "请输入密钥" : "留空沿用已保存的密钥"}
          className="mt-1 block w-full rounded border border-line bg-surface px-3 py-2" />
      </label>
      <p className="text-xs text-muted">密钥直接交给机器保存，不发送给 Agent，也不写入对话记录。</p>
      {visible && !canSubmit && <p role="status" className="text-sm text-muted">请在用户界面确认模型配置。</p>}
      {operation?.state === "unknown" && <p role="alert" className="text-sm text-muted">保存结果不确定，请核查机器配置；本请求不会重复执行。</p>}
      {error && <p role="alert" className="text-sm text-danger">{error}</p>}
      <div className="flex gap-3">
        <button type="submit" disabled={busy || !canSubmit || !operation || operation.state !== "pending" || (operation.keyRequired && !key)}
          className="min-h-11 rounded-lg bg-accent px-4 py-2 text-sm text-white disabled:opacity-50">{busy ? "正在保存并验证…" : "保存并验证"}</button>
        <button type="button" disabled={busy || !canSubmit || !operation} onClick={() => void answer(false)}
          className="min-h-11 rounded-lg border border-line-strong px-4 py-2 text-sm">取消配置</button>
      </div>
    </form>
  </section>;
}

function authorized(principal: CallerAuthority["principalType"]): boolean {
  return principal === "localUser" || principal === "pairedDevice" || principal === "channel";
}
