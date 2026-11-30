import type { GitChangeKind } from "@genehub/proto";
import { useEffect, useMemo, useRef, useState } from "react";

import { collectBody, finishRequest } from "../dataplane/exchange";
import { MAX_RPC_BODY_BYTES, ProtocolError_ } from "../protocol/client";
import { scopeReadFence, sourceScopeCache } from "../protocol/scope-cache";
import { usePendingAction, useScopeHandle } from "../protocol/scopes";
import { gitStatusFromSync } from "../protocol/sync";
import { currentWorkspace, useWorkbench } from "../session/store";

/**
 * What the agent actually changed, and a way to commit it.
 *
 * This is the panel people look at before they trust anything: a diff they can
 * read beats a paragraph claiming the work is done. Committing is here for the
 * same reason — reviewing and recording a change belong in the same place.
 */
export function ChangesPanel({ workspaceId }: { workspaceId?: string } = {}) {
  const client = useWorkbench(state => state.client);
  const target = useWorkbench(state => workspaceId ?? currentWorkspace(state));
  const [diff, setDiff] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const selection = useMemo(() => ({ diff: Symbol() }), [client, target]);
  const owner = useRef(selection);
  owner.current = selection;
  const ownsSelection = () => owner.current === selection;
  const sourceFence = (owns: () => boolean | symbol) =>
    scopeReadFence(sourceScopeCache(client), "", client?.identity?.daemonInstanceId, owns);
  const [selected, setSelected] = useState<string | null>(null);
  const [message, setMessage] = useState("");
  const { busy, run } = usePendingAction();

  const { value: objects, refresh } = useScopeHandle(target ? client : null,
    "git-status", { workspaceId: target }, setError);
  const git = objects ? gitStatusFromSync(objects) : null;

  useEffect(() => { setDiff(null); setSelected(null); setError(null); }, [client, target]);
  useEffect(() => { if (objects) setError(null); }, [objects]);
  const refreshGit = () => void refresh().catch(cause => setError(String(cause)));

  const loadDiff = async (path?: string) => {
    if (!client || !target) return;
    selection.diff = Symbol();
    const current = sourceFence(() => ownsSelection() ? selection.diff : false);
    try {
      const stream = client.stream({ method: "git.diff", metadata: { workspaceId: target, path: path ?? null },
        bodyLength: 0, timeoutMs: 60_000 }, "bulk");
      try {
        const head = await finishRequest(stream);
        if (head.error) throw new ProtocolError_(head.error);
        if (head.status !== 200) throw new Error("读取文件差异失败");
        const data = await collectBody(stream.body(), MAX_RPC_BODY_BYTES);
        if (current()) setDiff(new TextDecoder().decode(data));
      } finally { stream.reset(); }
    } catch (cause) {
      if (current()) setError(String(cause));
    }
  };

  const commit = async (message: string) => {
    if (!client || !target) return;
    const current = sourceFence(ownsSelection);
    try {
      await client.act("git.commit", { workspaceId: target, message, paths: [] });
      if (!current()) return;
      selection.diff = Symbol();
      setDiff(null);
      setMessage("");
      setSelected(null);
    } catch (cause) {
      if (current()) setError(String(cause));
    }
  };

  return (
    <div className="flex h-full min-h-0 flex-col md:flex-row">
      <div className="flex max-h-56 shrink-0 flex-col border-b border-line md:max-h-none md:w-72 md:border-b-0 md:border-r">
        <div className="flex items-center gap-2 border-b border-line px-3 py-1.5 text-xs">
          <span className="truncate">{git?.branch ?? "（无分支）"}</span>
          <button
            type="button"
            className="ml-auto text-muted hover:text-fg"
            onClick={() => void refreshGit()}
          >
            刷新
          </button>
        </div>

        {error ? <p role="alert" className="p-2 text-xs text-danger">{error}</p> : null}
        <ul className="flex-1 overflow-y-auto p-1 text-sm">
          {(git?.changes ?? []).map((change) => (
            <li key={`${change.path}:${String(change.staged)}`}>
              <button
                type="button"
                aria-current={selected === change.path}
                className={`flex w-full items-center gap-2 truncate rounded px-2 py-1 text-left hover:bg-raised ${
                  selected === change.path ? "bg-raised" : ""
                }`}
                onClick={() => {
                  setSelected(change.path);
                  void loadDiff(change.path);
                }}
              >
                <span className={`w-3 shrink-0 font-mono text-xs ${tone(change.kind)}`}>
                  {mark(change.kind)}
                </span>
                <span className="truncate font-mono text-xs">{change.path}</span>
              </button>
            </li>
          ))}
          {git?.clean ? <li className="p-2 text-xs text-muted">工作区干净</li> : null}
        </ul>

        <div className="border-t border-line p-2">
          <textarea
            aria-label="提交说明"
            className="h-16 w-full resize-none rounded border border-line bg-bg p-2 text-xs outline-none focus:border-accent"
            placeholder="提交说明"
            value={message}
            onChange={(event) => setMessage(event.target.value)}
          />
          <button
            type="button"
            className="mt-1 w-full rounded bg-accent px-3 py-1.5 text-xs text-white disabled:opacity-40"
            disabled={busy || message.trim().length === 0 || (git?.clean ?? true)}
            onClick={() => run(() => commit(message.trim()))}
          >
            {busy ? "提交中…" : "提交全部改动"}
          </button>
        </div>
      </div>

      <div className="min-h-0 flex-1 overflow-auto bg-bg">
        {diff ? (
          <Diff text={diff} />
        ) : (
          <p className="m-auto p-4 text-sm text-muted">
            选一个文件看它的改动，或者
            <button
              type="button"
              className="px-1 text-accent underline"
              onClick={() => {
                setSelected(null);
                void loadDiff();
              }}
            >
              看全部
            </button>
          </p>
        )}
      </div>
    </div>
  );
}

function Diff({ text }: { text: string }) {
  return (
    <pre className="p-3 font-mono text-xs leading-relaxed" data-testid="diff">
      {text.split("\n").map((line, index) => (
        <div
          key={index}
          className={
            line.startsWith("+") && !line.startsWith("+++")
              ? "text-ok"
              : line.startsWith("-") && !line.startsWith("---")
                ? "text-danger"
                : line.startsWith("@@")
                  ? "text-accent"
                  : "text-muted"
          }
        >
          {line || " "}
        </div>
      ))}
    </pre>
  );
}

function mark(kind: GitChangeKind): string {
  return { added: "A", modified: "M", deleted: "D", renamed: "R", untracked: "?" }[kind];
}

function tone(kind: GitChangeKind): string {
  return kind === "deleted" ? "text-danger" : kind === "added" ? "text-ok" : "text-muted";
}
