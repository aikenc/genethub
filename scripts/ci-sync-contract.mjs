import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const sources = {
  requests: "packages/proto/src/rpc.rs",
  viewRoutes: "packages/proto/bindings/sync-registry.json",
  calls: "packages/proto/src/call.rs",
  endpoint: "apps/daemon/src/dataplane/endpoint.rs",
  streamMethods: "apps/daemon/src/authz.rs",
  router: "apps/daemon/src/router.rs",
};

const syncReads = [
  "workspace.list", "session.list", "session.page", "session.changes", "session.get",
  "session.drafts", "session.previewAnnotations.get", "agentSpace.children", "agent.list",
  "agent.requests", "provider.list", "settings.get", "device.list", "access.list",
  "fileAccess.list", "hub.status", "process.list", "process.workspaceList",
  "speech.capabilities", "session.components", "session.rounds", "session.context",
  "git.status", "file.tree", "hub.machines",
  "session.inspect", "session.narrative", "round.trunk.list", "round.trunk.get", "round.trunk.batchGet",
];

const removedRequests = [
  "agent.list", "agent.requests", "agent.reload", "agent.reset", "agent.logs", "caller.authority", "diagnostics.snapshot", "log.tail", "directory.list",
  "speech.context.preview", "catalog.sync", "update.downloadState", "pty.open", "pty.write", "pty.resize", "pty.close",
  "session.setModel", "session.setMode", "session.setEffort", "session.setFast", "session.setRuntimeAxis",
  "session.rename", "session.label", "session.describe", "session.archive",
  "session.components", "session.inspect", "session.narrative", "session.rounds", "session.context",
  "round.trunk.get", "round.trunk.batchGet",
  "settings.setProvider", "settings.forgetProvider",
  "session.importList",
  "session.list",
  "session.drafts",
  "session.previewAnnotations.get", "session.previewAnnotations.upsert", "session.previewAnnotations.remove",
  "blob.get", "blob.batchGet",
  "device.list", "device.remoteAttach", "device.remoteDetach",
  "process.list", "process.workspaceList", "process.kill", "process.killAll", "speech.runtime.probe", "workspace.remove", "workspace.terminate", "workspace.resume",
  "file.write", "file.mkdir", "file.move", "file.copy", "file.delete",
  "session.createRouted", "session.forkRouted", "session.forkImportRouted",
];

const retiredFeatures = new Set([
  "catalog.sync", "session.page", "session.active-page", "session.changes", "session.summary",
  "session.previewAnnotations", "workspace.terminate", "process.services", "access.status",
  "provider.configuration", "session.switch-agent", "preview.feedback", "preview.feedback.list", "preview.feedback.visitor",
  "preview.feedback.media-time", "preview.share.view-only",
]);

function bodyOf(source, declaration) {
  const start = source.indexOf(declaration);
  const end = source.indexOf("\n}", start);
  if (start < 0 || end < 0) throw Error(`mechanism inventory cannot find ${declaration}`);
  return source.slice(start, end);
}

export function checkSyncContract(input) {
  const findings = [];
  const requests = new Map();
  const requestBody = bodyOf(input.requests, "pub enum Request {");
  for (const [, name, args] of requestBody.matchAll(/#\[serde\(\s*rename\s*=\s*"([^"]+)"([^\]]*)\)\]/g)) {
    requests.set(name, args);
  }
  const routes = JSON.parse(input.viewRoutes);
  const nativeActions = routes.call?.nativeActions ?? [];
  for (const name of nativeActions) {
    if (requests.has(name)) findings.push(`native action ${name} also has a handwritten Request`);
  }
  const routedReads = new Set([...Object.keys(routes.reads), ...routes.history]);
  const callChecksViews = /if\s+crate::session_views::view_scope\(&self\.name\)\.is_some\(\)\s*\{\s*return Err\(/.test(input.calls);
  for (const name of syncReads) {
    const attrs = requests.get(name);
    if (attrs !== undefined && !attrs.includes("skip_deserializing") &&
        !(callChecksViews && routedReads.has(name))) {
      findings.push(`state read ${name} can be decoded on call; use sync`);
    }
  }
  for (const name of ["subscribe", "unsubscribe"]) {
    if (requests.has(name) && !requests.get(name).includes("skip_deserializing")) {
      findings.push(`retired wire operation ${name} is still deserializable`);
    }
  }
  const aliases = new Set([...requestBody.matchAll(/alias\s*=\s*"([^"]+)"/g)].map(([, name]) => name));
  for (const name of removedRequests) {
    if (requests.has(name) || aliases.has(name)) findings.push(`retired request ${name} was restored`);
  }
  if (/\benum\s+ServerFrame\b/.test(input.requests)) findings.push("legacy ServerFrame was restored");

  for (const dispatch of [
    bodyOf(input.streamMethods, "pub fn parse(method: &str)"),
    bodyOf(input.endpoint, "async fn serve_stream("),
  ]) {
    for (const method of ["rpc", "events"]) {
      if (dispatch.includes(JSON.stringify(method))) findings.push(`retired exchange ${method} was restored`);
    }
  }

  const start = input.router.indexOf("features: Some(vec![");
  const end = input.router.indexOf(".collect())", start);
  if (start < 0 || end < 0) throw Error("mechanism inventory cannot find the connection feature advertisement");
  const advertised = [];
  for (const [, feature] of input.router.slice(start, end).matchAll(/"([^"]+)"/g)) {
    advertised.push(feature);
    if (retiredFeatures.has(feature.replace(/\.v\d+$/, ""))) {
      findings.push(`retired capability ${feature} was restored`);
    }
  }

  return {
    ok: findings.length === 0,
    findings,
    inventory: {
      namedRequests: requests.size,
      callNames: [...nativeActions, ...[...requests].filter(([name, attrs]) => !attrs.includes("skip_deserializing")
        && !(callChecksViews && routedReads.has(name))).map(([name]) => name)].sort(),
      syncScopes: [...routes.scopes].sort(),
      advertisedLiteralFeatures: advertised,
      guardedReadOperations: syncReads.length,
    },
  };
}

export function readSyncContractSources() {
  const root = new URL("../", import.meta.url);
  return Object.fromEntries(Object.entries(sources).map(([key, path]) =>
    [key, readFileSync(new URL(path, root), "utf8")],
  ));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const report = checkSyncContract(readSyncContractSources());
  console.log(JSON.stringify(report, null, 2));
  if (!report.ok) process.exitCode = 1;
}
