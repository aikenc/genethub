import { useCallback, useMemo } from "react";

import { resolveArtifactRef } from "../preview/resolveArtifactRef";
import type { MarkdownArtifactProps } from "./Markdown";
import { inlineImagesFromTrunks } from "./roundGallery";
import { loadSessionImage } from "./imagePreviewRequests";
import { useHistoryObjects, useSessionSummary, useWorkbench, useWorkspaces, type PreviewFloatRequest } from "./store";

/** Stable empty snapshot so zustand selectors do not infinite-loop on miss. */
const NO_FOLDERS: MarkdownArtifactProps["folders"] = [];

/** Workspace binding for chat Markdown path rewrite and authenticated images. */
export function useSessionArtifact(): MarkdownArtifactProps | null {
  const client = useWorkbench((state) => state.client);
  const deviceHandle = client?.identity?.machineId ?? null;
  const sessionId = useWorkbench(state => state.activeSessionId);
  const session = useSessionSummary(sessionId);
  const cwd = session?.cwd;
  const machineFiles = !!client?.identity?.features?.includes("asset.preview.machine-file.v1");
  const workspace = useWorkbench(state => state.activeWorkspaceId ?? state.draft?.workspaceId);
  const workspaceHandle = session?.workspaceId ?? workspace;
  const folders = useWorkspaces().find((entry) => entry.id === workspaceHandle)?.folders ?? NO_FOLDERS;
  const roundTrunks = useHistoryObjects(objects => objects.trunks);
  const inlineImages = useMemo(
    () => inlineImagesFromTrunks(roundTrunks),
    [roundTrunks],
  );

  const loadPreview = useCallback(
    async (path: string, signal?: AbortSignal) => {
      if (!client || !workspaceHandle) return null;
      return loadSessionImage(client, workspaceHandle, path, signal);
    },
    [client, workspaceHandle],
  );

  return useMemo(() => {
    if (!deviceHandle || !workspaceHandle || folders.length === 0) return null;
    return {
      deviceHandle,
      workspaceHandle,
      machineFiles,
      cwd,
      folders: folders.map((folder) => ({
        root: folder.root,
        rootHandle: folder.rootHandle,
      })),
      ...(sessionId ? { sessionId } : {}),
      ...(inlineImages.length > 0 ? { inlineImages } : {}),
      loadPreview,
    };
  }, [deviceHandle, folders, inlineImages, loadPreview, sessionId, workspaceHandle, cwd, machineFiles]);
}

/** Resolve a stored attachment against the session that owns its files. */
export function sessionPreviewTarget(raw: string | undefined, artifact: MarkdownArtifactProps | null): PreviewFloatRequest | null {
  if (!raw || !artifact) return null;
  const resolved = resolveArtifactRef(raw, artifact);
  if (resolved.kind !== "preview") return null;
  const { deviceHandle, workspaceHandle, sessionId } = artifact;
  return { deviceHandle, workspaceHandle, path: resolved.path, sessionId: sessionId ?? null };
}
