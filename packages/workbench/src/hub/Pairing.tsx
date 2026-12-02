import type { HubClaim, HubStatus } from "@genehub/proto";
import { useEffect, useState } from "react";

import type { Host } from "../host";
import { usePendingAction } from "../protocol/scopes";

import { openAccount } from "./account";
import { Claim } from "./Claim";

const PANEL = "rounded-lg border border-line bg-surface p-4";
const SMALL_ACTION = "rounded border border-line px-3 py-1.5 text-xs";
const CONNECT_ACTION = "rounded border border-line px-4 text-sm hover:border-accent disabled:opacity-40";
function openSignIn(host: Host, url: string): void {
  if (host.openWindow) host.openWindow(url);
  else host.openExternal(url);
}

export function Pairing({ status, claim, host, onPair, onTrial, onClaimLink, onUnpair, defaultHubUrl = "" }: {
  status: HubStatus | null;
  /** The current source’s one-time claim, which the tray can request too. */
  claim?: HubClaim | null;
  host: Host;
  onPair(hubUrl: string): Promise<void>;
  onTrial?(hubUrl: string): Promise<unknown>;
  onClaimLink?(): Promise<unknown>;
  onUnpair(): Promise<void>;
  defaultHubUrl?: string;
}) {
  const [hubUrl, setHubUrl] = useState(defaultHubUrl);
  const { busy, run } = usePendingAction();

  useEffect(() => { if (status && "hubUrl" in status) setHubUrl(status.hubUrl); }, [status]);
  if (!status) return null;

  const claimCard = claim && <Claim claim={claim} host={host} />;
  if (status.state === "paired") {
    const actions = [
      { label: "打开我的账户", run: () => openAccount(host) },
      { label: "在别的设备上打开", run: onClaimLink },
      { label: "断开连接", run: onUnpair, danger: true },
    ];
    return (
      <section className={"space-y-2 " + PANEL}>
        <Row label="已连接" value={status.hubUrl} />
        <Row label="机器 ID" value={status.machineId} />
        <p className="text-xs text-muted">{status.online
          ? "远程可达：手机和其他浏览器现在能找到这台电脑。"
          : "已配对，但当前连不上 Hub。同机 loopback 仍可用；跨设备需要 Relay。"}</p>
        {claimCard}
        <div className="flex flex-wrap gap-2">
          {actions.map(({ label, run: action, danger }) => action && (
            <button key={label} type="button" disabled={busy} onClick={() => void run(action)}
              className={SMALL_ACTION + (danger ? " hover:border-danger hover:text-danger" : " hover:border-accent")}>
              {label}
            </button>
          ))}
        </div>
      </section>
    );
  }

  if (status.state === "pairing") return (
    <section className="space-y-3 rounded-lg border border-accent/50 bg-accent/5 p-4 text-center">
      <p className="text-sm text-muted">在浏览器里打开下面的地址，输入这个配对码：</p>
      <p className="font-mono text-3xl tracking-[0.3em]" data-testid="user-code">{status.userCode}</p>
      <button type="button" className="rounded bg-accent px-4 py-2 text-sm text-white"
        onClick={() => openSignIn(host, status.verificationUriComplete)}>打开授权页面</button>
      <p className="text-xs text-muted">{status.verificationUri}</p>
    </section>
  );

  const address = hubUrl.trim(), defaultAddress = defaultHubUrl.trim();
  const automatic = onTrial && defaultAddress.length > 0;
  const connect = (action: (url: string) => Promise<unknown>, url: string) => () => void run(() => action(url));
  return (
    <section className={"space-y-3 " + PANEL}>
      <p className="text-sm">连接之后，手机和其他电脑上的浏览器就能远程使用这台机器。不连接也不影响本机使用。</p>
      {status.state === "failed" && <p className="text-xs text-danger" role="alert">{status.message}</p>}
      {claimCard}
      {automatic && (
        <div className="space-y-2">
          <div className="flex flex-wrap gap-2">
            <button type="button" data-testid="connect-hub" disabled={busy}
              className="rounded bg-accent px-4 py-2 text-sm text-white disabled:opacity-40"
              onClick={connect(onTrial, defaultAddress)}>{busy ? "连接中…" : "先试用，不注册"}</button>
            <button type="button" data-testid="pair-hub" disabled={busy}
              className={CONNECT_ACTION + " py-2"} onClick={connect(onPair, defaultAddress)}>用已有身份连接</button>
          </div>
          <p className="text-xs text-muted">
            已经有账号就走右边那个，这台电脑会记到你名下。先试用不用注册，但它会给这台电脑新建一个
            <b>临时身份</b>
            ，这台电脑<b>不会</b>进入你已有的账号；之后可以在官网用恢复密钥把它认领回去。
          </p>
        </div>
      )}
      <Custom expanded={!automatic}>
        <div className="flex gap-2">
          <input aria-label="Hub 地址" placeholder="https://hub.example.com" value={hubUrl}
            className="flex-1 rounded border border-line bg-bg px-3 py-1.5 text-sm outline-none focus:border-accent"
            onChange={event => setHubUrl(event.target.value)} />
          <button type="button" className={CONNECT_ACTION + " py-1.5"} disabled={busy || !address}
            onClick={connect(onPair, address)}>获取配对码</button>
        </div>
        <p className="text-xs text-muted">连自建的 Hub 用这里。会给一个配对码，需要在浏览器里确认一次。</p>
        {onTrial && <button type="button" className="text-xs text-accent disabled:opacity-40"
          disabled={busy || !address} onClick={connect(onTrial, address)}>先体验：不注册，直接连上</button>}
      </Custom>
    </section>
  );
}

function Custom({ expanded, children }: { expanded: boolean; children: React.ReactNode }) {
  const [open, setOpen] = useState(expanded);
  return open ? <div className="space-y-2 border-t border-line pt-3">{children}</div> : (
    <button type="button" data-testid="custom-hub" className="text-xs text-muted underline decoration-dotted hover:text-fg"
      onClick={() => setOpen(true)}>连到自己的 Hub（用配对码）</button>
  );
}

function Row({ label, value }: { label: string; value: string }) {
  return <p className="flex justify-between gap-4 text-sm">
    <span className="text-muted">{label}</span>
    <span className="truncate font-mono text-xs">{value}</span>
  </p>;
}
