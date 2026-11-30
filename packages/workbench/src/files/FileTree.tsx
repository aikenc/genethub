import type { FileNode } from "@genehub/proto";
import { useEffect, useMemo, useState } from "react";
import type { Client } from "../protocol/client";
import { useScopeHandle } from "../protocol/scopes";
import { fileTreeFromSync } from "../protocol/sync";

export const fileTreeQuery = (workspaceId: string, path: string | null) => ({ workspaceId, path, depth: 1 });

type FileTreeSource = { client: Client | null; workspaceId: string; report(problem: string | null): void };

export function useFileTree({ client, workspaceId, report }: FileTreeSource, path: string | null) {
  const { value: objects, refresh } = useScopeHandle(workspaceId ? client : null,
    "file-tree", fileTreeQuery(workspaceId, path), report);
  const decoded = useMemo(() => {
    if (!objects) return { tree: null, problem: null };
    try {
      const tree = fileTreeFromSync(objects);
      if (path !== null && tree.path !== path) throw new Error("file view answered for another path");
      return { tree, problem: null };
    } catch (error) {
      return { tree: null, problem: String(error) };
    }
  }, [objects, path]);
  useEffect(() => {
    if (objects) report(decoded.problem);
  }, [objects, decoded, report]);
  return { tree: decoded.tree, refresh };
}

type TreeControls = {
  selected?: string | null;
  checked?: ReadonlySet<string>;
  selecting: boolean;
  onOpen(path: string): void;
  /** Normal-mode focus for paste / new-folder targets (folders and files). */
  onActivate?(path: string, node: FileNode): void;
  onToggle?(path: string): void;
};

/**
 * The project tree.
 *
 * Children arrive lazily: `children` being absent means "not expanded yet",
 * which is a different thing from an empty directory, and conflating the two
 * would make every empty folder look like a loading bug.
 *
 * In `selecting` mode, row clicks toggle membership instead of opening a file,
 * so copy/cut/delete never race the Preview float.
 */
export function FileTree({ root, source, ...controls }: {
  root: FileNode;
  source: FileTreeSource;
} & TreeControls) {
  return (
    <ul className="select-none text-sm" role="tree" aria-label="文件树">
      {(root.children ?? []).map((child) => (
        <Node
          key={child.path}
          node={child}
          depth={0}
          source={source}
          {...controls}
        />
      ))}
    </ul>
  );
}

type TreeNodeProps = { node: FileNode; depth: number; source: FileTreeSource } & TreeControls;

function Node({ node, depth, source, ...controls }: TreeNodeProps) {
  const { selected, checked, selecting, onOpen, onActivate, onToggle } = controls;
  const [open, setOpen] = useState(false);
  const isChecked = checked?.has(node.path) ?? false;
  const highlighted = selecting ? isChecked : selected === node.path;

  return (
    <li role="none">
      <div
        className={`flex w-full items-center gap-1 truncate rounded pr-2 text-left hover:bg-raised ${
          highlighted ? "bg-raised" : ""
        }`}
        style={{ paddingLeft: `${depth * 12 + 4}px` }}
      >
        <button
          type="button"
          className="flex h-7 w-5 shrink-0 items-center justify-center text-muted"
          aria-label={node.isDir ? (open ? `折叠 ${node.name}` : `展开 ${node.name}`) : undefined}
          aria-hidden={!node.isDir}
          tabIndex={node.isDir ? 0 : -1}
          disabled={!node.isDir}
          onClick={(event) => {
            event.stopPropagation();
            if (!node.isDir) return;
            setOpen(!open);
          }}
        >
          {node.isDir ? (open ? "▾" : "▸") : ""}
        </button>
        <button
          type="button"
          role="treeitem"
          aria-expanded={node.isDir ? open : undefined}
          aria-selected={highlighted}
          aria-checked={selecting ? isChecked : undefined}
          className="flex min-w-0 flex-1 items-center gap-1 truncate py-1 text-left"
          onClick={() => {
            if (selecting) {
              onToggle?.(node.path);
              return;
            }
            onActivate?.(node.path, node);
            if (!node.isDir) {
              onOpen(node.path);
              return;
            }
            setOpen(!open);
          }}
        >
          {selecting ? (
            <span
              className={`flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded border text-[9px] ${
                isChecked
                  ? "border-accent bg-accent text-white"
                  : "border-line-strong text-transparent"
              }`}
              aria-hidden
            >
              ✓
            </span>
          ) : null}
          <span className="truncate">{node.name}</span>
        </button>
      </div>

      {node.isDir && open ? <FolderChildren node={node} depth={depth} source={source} {...controls} /> : null}
    </li>
  );
}

function FolderChildren({ node, depth, source, ...controls }: TreeNodeProps) {
  const { tree: branch } = useFileTree(source, node.path);
  const children = branch?.children ?? node.children;
  return children ? (
    <ul role="group">
      {children.map(child => <Node key={child.path} node={child} depth={depth + 1} source={source} {...controls} />)}
    </ul>
  ) : (
    <p className="py-1 pl-8 text-xs text-muted">载入中…</p>
  );
}
