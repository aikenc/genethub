import { listPrimaryAction } from "../ui/ListLayout";
import type { DirectoryListing } from "@genehub/proto";
import { useEffect, useImperativeHandle, useRef, useState, forwardRef } from "react";
import { createPortal } from "react-dom";

import type { Endpoint, Host } from "../host";
import { FolderNameEditor } from "../files/FolderNameEditor";
import { LOCATION_MOVED } from "../location/history";
import { patchWorkbenchLocation, readWorkbenchDialog } from "../location/sync";
import { cycleDialogTab, laidOutTabStop, useDialogFocus } from "../presentation/dialog-focus";
import { usePendingAction, useScopeReadLifetime } from "../protocol/scopes";
import { warnOp } from "../session/op-log";
import { useWorkbench, useWorkspaces } from "../session/store";
import { WorkspaceKindIcon } from "./WorkspaceIcon";

// Local projects use native pickers; remote projects browse the daemon's directory and disk roots.
type NativePicker = "pickDirectory" | "pickWorkspaceFile";
export type OpenWorkspaceHandle = { open(picker?: NativePicker): void };

interface OpenProjectProps {
  host: Host;
  endpoint: Endpoint;
  onOpened?: () => void;
  directoryAction?: { initialDirectory?: string; onPick(root: string): Promise<void> };
  compact?: boolean;
  variant?: "button" | "menuitem" | "inline" | "none";
  onPickStart?: () => void;
  /** Owns the browser's open-workspace URL dialog. */
  driveUrl?: boolean;
}

export const OpenProject = forwardRef<OpenWorkspaceHandle, OpenProjectProps>(function OpenProject(props, ref) {
  const { host, endpoint, onOpened, compact = false, variant = "button", onPickStart, directoryAction, driveUrl = false } = props;
  const openWorkspace = useWorkbench(state => state.openWorkspace);
  const client = useWorkbench(state => state.client);
  const activeWorkspaceId = useWorkbench(state => state.activeWorkspaceId);
  const reads = useScopeReadLifetime(client, pickerStorageKey(endpoint));
  const workspaces = useWorkspaces();
  const { busy, run } = usePendingAction();
  const [error, setError] = useState<string | null>(null);
  const [picker, setPicker] = useState<DirectoryListing | null>(null);
  const pickerDialog = useRef<HTMLDivElement>(null);
  useDialogFocus(pickerDialog, Boolean(picker));
  const { busy: pickerBusy, run: runPicker } = usePendingAction();
  const [folderName, setFolderName] = useState<string | null>(null);
  const [nativeChoice, setNativeChoice] = useState(false);
  const workspaceRoot = workspaces.find(workspace => workspace.id === activeWorkspaceId)?.root;
  const opening = useRef(false);
  const [urlDialog, setUrlDialog] = useState(() => readWorkbenchDialog());

  useEffect(() => {
    const sync = () => setUrlDialog(readWorkbenchDialog());
    const events = ["popstate", LOCATION_MOVED];
    events.forEach(event => window.addEventListener(event, sync));
    return () => events.forEach(event => window.removeEventListener(event, sync));
  }, []);

  const browserDialog = !directoryAction && host.kind === "browser";

  const closePicker = () => {
    reads.retire();
    opening.current = false;
    setPicker(null);
    setFolderName(null);
    setNativeChoice(false);
    if (browserDialog && readWorkbenchDialog() === "open-workspace") {
      patchWorkbenchLocation({ dialog: null }, "replace");
    }
  };

  const open = async (selection: string | NonNullable<Host["pickDirectory"]>, fromMenu = false) => {
    const current = reads.begin();
    let operation = "workspace.pick";
    if (!fromMenu) { setNativeChoice(false); setError(null); }
    await run(async () => {
      const picked = typeof selection === "string" ? selection : await selection(fromMenu ? undefined :
        directoryAction?.initialDirectory ?? workspaceRoot ?? recallPickerDirectory(endpoint));
      if (!picked || !current()) return;
      const root = fromMenu ? picked : picked.trim();
      if (!root) return;
      operation = directoryAction ? "workspace.addRoot" : "workspace.open";
      if (directoryAction) await directoryAction.onPick(root);
      else await openWorkspace(root);
      if (fromMenu || !current()) return;
      const directory = isWorkspaceFile(picked) ? picker?.path ?? parentDirectory(picked) : picked;
      rememberPickerDirectory(endpoint, directory);
      closePicker();
      onOpened?.();
    }).catch(failure => { if (current()) setError(warnOp(operation, failure)); });
  };

  const canBrowseThisMachine = endpoint.via === "loopback" && host.pickDirectory;

  const browse = async (...paths: Array<string | undefined>) => {
    if (!client) { setError("设备尚未连接"); return; }
    const current = reads.begin();
    setError(null);
    setFolderName(null);
    await runPicker(async () => {
      let failure: unknown = new Error("无法读取项目位置");
      for (const path of paths) {
        try {
          const listing = await client.readScope<DirectoryListing>("directory.list", { path: path ?? null });
          if (!current()) return;
          setPicker(listing);
          if (!listing.roots) rememberPickerDirectory(endpoint, listing.path);
          return;
        } catch (caught) {
          if (!current()) return;
          failure = caught;
        }
      }
      setError(warnOp("directory.list", failure));
    });
  };

  const startOpen = (native?: NativePicker) => {
    if (native) {
      const pick = endpoint.via === "loopback" && host[native];
      if (pick) void open(() => pick.call(host), true);
      return;
    }
    onPickStart?.();
    if (browserDialog) patchWorkbenchLocation({ dialog: "open-workspace" });
    if (browserDialog && !driveUrl || !canBrowseThisMachine && !client) return;
    opening.current = true;
    if (canBrowseThisMachine) {
      if (!directoryAction && host.pickWorkspaceFile) setNativeChoice(true);
      else void open(canBrowseThisMachine);
      return;
    }
    // The last argument lets the daemon choose its default location.
    const hints = [directoryAction?.initialDirectory, workspaceRoot, recallPickerDirectory(endpoint)];
    void browse(...new Set(hints.filter(Boolean)), undefined);
  };

  const startOpenRef = useRef(startOpen);
  startOpenRef.current = startOpen;
  useImperativeHandle(ref, () => ({ open: native => startOpenRef.current(native) }), []);

  useEffect(() => {
    if (!browserDialog || !driveUrl) return;
    if (opening.current) return;
    if (urlDialog === "open-workspace") {
      if (!picker && !nativeChoice && !pickerBusy && !busy) startOpenRef.current();
    } else if (picker || nativeChoice) closePicker();
  }, [browserDialog, busy, client, driveUrl, nativeChoice, picker, pickerBusy, urlDialog]);

  const createFolder = async (name: string) => {
    if (!client || !picker || picker.roots) return;
    if (!name) return setError("请输入文件夹名称");
    const current = reads.begin();
    setError(null);
    await runPicker(async () => {
      await client.act("directory.mkdir", { parent: picker.path, name });
      if (!current()) return;
      await browse(picker.path);
    }).catch(failure => { if (current()) setError(warnOp("directory.mkdir", failure)); });
  };

  const projectAction = directoryAction ? "添加目录" : "添加项目";
  const triggerLabel = pickerBusy ? "读取中…" : busy ? "保存中…" : projectAction;
  const triggerDisabled = busy || pickerBusy || (!canBrowseThisMachine && !client);

  const triggerClass = variant === "menuitem"
    ? "flex min-h-10 w-full items-center px-3 text-left text-sm text-fg hover:bg-raised disabled:opacity-40 md:min-h-0 md:py-1.5 md:text-xs"
    : variant === "inline" ? "shrink-0 rounded-md px-1.5 py-0.5 text-xs text-accent hover:bg-raised disabled:opacity-40" : listPrimaryAction;
  const cancel = <button type="button" className={pickerSecondaryAction} onClick={closePicker}>取消</button>;
  const rows = [
    ...(picker?.parent != null ? [{ path: picker.parent, name: picker.parent === "" ? "所有磁盘" : "上一级", kind: "parent" as const }] : []),
    ...(picker?.directories ?? []).map(entry => ({ ...entry, kind: "folder" as const })),
    ...(directoryAction ? [] : picker?.workspaceFiles ?? []).map(entry => ({ ...entry, kind: "workspace" as const })),
  ];
  const selectFolderName = (listing: DirectoryListing) => {
    setFolderName(uniqueFolderName(listing));
    setError(null);
  };
  const emptyLocation = picker?.roots ? "没有可访问的磁盘"
    : directoryAction ? "这里没有子文件夹" : "这里没有子文件夹、agent-space.genet.json 或 .code-workspace";

  return (
    <div className={compact || variant !== "button" ? "" : "flex flex-col items-center gap-2"}>
      {variant !== "none" && <button type="button" role={variant === "menuitem" ? "menuitem" : undefined}
        disabled={triggerDisabled} className={triggerClass} onClick={() => startOpen()}>{triggerLabel}</button>}
      {error && !picker && !nativeChoice ? <p className="text-xs text-danger">{error}</p> : null}
      {nativeChoice && createPortal(
        <div role="dialog" aria-modal="true" aria-label="打开项目" className={pickerOverlay + " z-[70]"}
          onKeyDown={event => { if (event.key === "Escape") closePicker(); }}>
          <div className="w-full max-w-sm rounded-xl border border-line-strong bg-surface p-4 shadow-2xl">
            <h2 className="text-sm font-medium text-fg">打开项目</h2>
            <p className="mt-1 text-xs text-muted">为项目选择工作目录，或使用 .code-workspace 管理多个目录。</p>
            <div className="mt-3 flex flex-col gap-2">
              {[
                { label: "打开文件夹", choose: host.pickDirectory!,
                  style: "rounded bg-accent px-3 py-2 text-sm text-white disabled:opacity-40" },
                { label: "打开 .code-workspace", choose: host.pickWorkspaceFile!,
                  style: "rounded border border-line px-3 py-2 text-sm text-muted hover:bg-raised disabled:opacity-40" },
              ].map(({ label, choose, style }) => (
                <button key={label} type="button" className={style}
                  disabled={busy} onClick={() => void open(choose)}>{label}</button>
              ))}
              {cancel}
            </div>
            {error && <p className="mt-2 text-xs text-danger">{error}</p>}
          </div>
        </div>,
        document.body,
      )}
      {picker && createPortal(
        <div ref={pickerDialog} role="dialog" aria-modal="true"
          aria-label={picker.roots ? "选择" + endpoint.label + "上的磁盘" : "打开" + endpoint.label + "上的项目"}
          className={pickerOverlay + (directoryAction ? " z-[90] md:p-4" : " z-[70] md:p-4")}
          onKeyDown={(event) => {
            cycleDialogTab(event,
              'button:not(:disabled), input:not(:disabled), select:not(:disabled), [tabindex="0"]',
              laidOutTabStop);
            if (event.key === "Escape") {
              event.preventDefault(); event.stopPropagation();
              if (folderName !== null) setFolderName(null);
              else closePicker();
            }
          }} >
          <div className="flex h-[85dvh] w-full max-h-[75dvh] flex-col overflow-hidden rounded-xl border border-line-strong bg-surface shadow-2xl md:h-auto md:max-h-[min(42rem,85vh)] md:w-full md:max-w-2xl">
            <header className="flex items-center gap-3 border-b border-line px-4 py-3">
              <div className="min-w-0 flex-1">
                <h2 className="text-sm font-medium text-fg">{picker.roots ? "选择磁盘" : projectAction}</h2>
                <p className="truncate text-xs text-faint" title={picker.path || undefined}>
                  {picker.roots ? "此设备上的可用位置" : picker.path}
                </p>
              </div>
              <button type="button" aria-label="关闭项目选择器"
                className="rounded px-2 py-1 text-muted hover:bg-raised" onClick={closePicker}>×</button>
            </header>
            <div className="min-h-0 flex-1 overflow-y-auto p-2">
              {rows.map(({ path, name, kind }) => (
                <button key={kind + ":" + path} type="button"
                  className={"flex w-full items-center gap-2 rounded px-3 py-2 text-left text-sm hover:bg-raised " +
                    (kind === "parent" ? "text-muted" : "text-fg")}
                  onClick={() => void (kind === "workspace" ? open(path) : browse(path))}>
                  {kind === "parent" ? <span aria-hidden>↰</span> : <WorkspaceKindIcon kind={kind} />}
                  <span className={kind === "workspace" ? "min-w-0 flex-1 truncate" : kind === "folder" ? "truncate" : undefined}>{name}</span>
                  {kind === "workspace" && <span className="shrink-0 text-[10px] text-faint">
                    {name === "agent-space.genet.json" ? "AgentSpace" : "Workspace"}
                  </span>}
                </button>
              ))}
              {!rows.some(row => row.kind !== "parent") &&
                <p className="px-3 py-8 text-center text-xs text-faint">{emptyLocation}</p>}
            </div>
            {folderName !== null && !picker.roots && (
              <FolderNameEditor name={folderName} onChange={setFolderName} onCreate={createFolder}
                onCancel={() => setFolderName(null)} busy={pickerBusy} layout="picker" />
            )}
            {directoryAction && <p className="border-t border-line px-4 py-2 text-xs text-muted">保存会保留配置字段，并将 .code-workspace 整理为 JSON 格式（不保留注释）。</p>}
            <footer className="flex items-center justify-between gap-2 border-t border-line px-4 py-3">
              <div>
                {!picker.roots && <button type="button" disabled={pickerBusy || folderName !== null}
                  className={pickerSecondaryAction + " disabled:opacity-40"} onClick={() => selectFolderName(picker)}>新建文件夹</button>}
              </div>
              <div className="flex items-center gap-2">
                {error && <p className="max-w-xs truncate text-xs text-danger">{error}</p>}
                {cancel}
                <button type="button" className={listPrimaryAction} disabled={busy || pickerBusy || picker.roots || !picker.path}
                  onClick={() => void open(picker.path)}>
                  {busy ? "保存中…" : directoryAction ? "添加此目录" : "添加此项目"}
                </button>
              </div>
            </footer>
          </div>
        </div>,
        document.body,
      )}
    </div>
  );
});

const pickerOverlay = "fixed inset-0 flex items-center justify-center bg-black/60 p-3";
const pickerSecondaryAction = "rounded px-3 py-1.5 text-xs text-muted hover:bg-raised";

function uniqueFolderName(listing: DirectoryListing): string {
  const taken = new Set(listing.directories.map((entry) => entry.name.toLowerCase()));
  if (!taken.has("新建文件夹")) return "新建文件夹";
  for (let index = 2; index < 1000; index += 1) {
    const candidate = `新建文件夹 (${index})`;
    if (!taken.has(candidate.toLowerCase())) return candidate;
  }
  return `新建文件夹 (${Date.now()})`;
}

function pickerStorageKey(endpoint: Endpoint, legacy = false): string {
  const machine = endpoint.fingerprint ?? endpoint.credential?.deviceId ?? endpoint.via + ":" + endpoint.label;
  return "genehub:" + (legacy ? "project" : "workspace") + "-picker:" + machine;
}

function recallPickerDirectory(endpoint: Endpoint): string | undefined {
  try {
    return localStorage.getItem(pickerStorageKey(endpoint)) ||
      localStorage.getItem(pickerStorageKey(endpoint, true)) || undefined;
  } catch {
    return undefined;
  }
}

function rememberPickerDirectory(endpoint: Endpoint, directory?: string): void {
  if (!directory) return;
  try { globalThis.localStorage?.setItem(pickerStorageKey(endpoint), directory); }
  catch { /* Private mode may reject optional browsing preferences. */ }
}

function isWorkspaceFile(path: string): boolean {
  const lower = path.toLowerCase();
  return lower.endsWith(".code-workspace") || lower.split(/[\\/]/).at(-1) === "agent-space.genet.json";
}

/** Handles both daemon path families without asking the browser which OS owns them. */
function parentDirectory(path: string): string | undefined {
  const separator = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  if (separator < 0) return undefined;
  return separator === 0 ? path.slice(0, 1) : path.slice(0, separator);
}
