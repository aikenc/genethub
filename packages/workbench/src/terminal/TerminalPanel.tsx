import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { useEffect, useRef, useState } from "react";

import { useWorkbench } from "../session/store";
import { openTerminal } from "./stream";

/**
 * A terminal on the machine, in the browser.
 *
 * Output comes over its own frame type rather than the session event stream:
 * a build printing thousands of lines a second would otherwise flood the
 * timeline's sequence numbers and make replay useless.
 */
export function TerminalPanel({ workspaceId }: { workspaceId?: string } = {}) {
  const client = useWorkbench((state) => state.client);
  const workspaces = useWorkbench((state) => state.workspaces);
  const activeWorkspaceId = useWorkbench((state) => state.activeWorkspaceId);
  const selectedId = workspaceId ?? activeWorkspaceId;
  const workspace = workspaces.find((item) => item.id === selectedId);
  const host = useRef<HTMLDivElement | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const element = host.current;
    if (!client || !element || !workspace) return;

    const foreground = getComputedStyle(element).color;
    const terminal = new Terminal({
      convertEol: true,
      fontSize: 12,
      fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
      theme: { background: "#00000000", foreground, cursor: foreground },
    });
    const fit = new FitAddon();
    terminal.loadAddon(fit);
    terminal.open(element);
    fit.fit();

    let disposed = false;
    const opened = openTerminal(client, {
      type: "open", workspaceId: workspace.id, cols: terminal.cols, rows: terminal.rows,
    }, data => {
      if (disposed) return;
      if (data === null) terminal.writeln("\r\n[进程已退出]");
      else terminal.write(data);
    });
    let source: Awaited<typeof opened> | undefined;
    void opened.then(handle => {
      if (disposed) return handle.close();
      source = handle;
    }).catch(cause => { if (!disposed) setError(String(cause)); });

    terminal.onData(data => {
      void source?.write(data).catch(cause => { if (!disposed) terminal.writeln(String(cause)); });
    });
    const resize = () => {
      if (!element.clientWidth || !element.clientHeight) return;
      fit.fit();
      void source?.resize(terminal.cols, terminal.rows).catch(() => {});
    };
    const observer = new ResizeObserver(resize);
    observer.observe(element);

    return () => {
      disposed = true;
      observer.disconnect();
      void source?.close().catch(() => {});
      terminal.dispose();
    };
  }, [client, workspace?.id]);

  if (error) return <p className="p-4 text-sm text-danger">终端打不开：{error}</p>;
  return <div ref={host} className="h-full w-full p-2" data-testid="terminal" />;
}
