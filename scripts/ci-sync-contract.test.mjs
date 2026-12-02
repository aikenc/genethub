import assert from "node:assert/strict";
import test from "node:test";
import { checkSyncContract, readSyncContractSources } from "./ci-sync-contract.mjs";

const fixture = {
  requests: `pub enum Request {
    #[serde(rename = "session.page", rename_all = "camelCase", skip_deserializing)]
    SessionPage,
    #[serde(rename = "subscribe", rename_all = "camelCase", skip_deserializing)]
    Subscribe,
}
`,
  viewRoutes: '{"scopes":["session.history"]}',
  endpoint: "async fn serve_stream() {\n    if stream.head.method == CALL_METHOD {}\n}",
  streamMethods: `impl StreamMethod {
    pub fn parse(method: &str) {
        Self::registration(method);
    }
    fn registration(method: &str) {
        const STREAMS: &[(&str, StreamMethod, bool)] = &[];
    }
}`,
  router: 'const PEER_FEATURES_BASE: &[&str] = &["fabric.channels.v1"];',
};

function rejected(field, previous, next, finding) {
  assert.ok(fixture[field].includes(previous), "mutation target is absent");
  const input = { ...fixture, [field]: fixture[field].replace(previous, next) };
  const report = checkSyncContract(input);
  assert.equal(report.ok, false);
  assert.ok(report.findings.some(item => item.includes(finding)), JSON.stringify(report.findings));
}

test("canonical sync routes satisfy the retirement contract", () => {
  assert.deepEqual(checkSyncContract(fixture).findings, []);
  const report = checkSyncContract(readSyncContractSources());
  assert.deepEqual(report.findings, []);
  assert.equal(report.inventory.namedRequests, 0);
  assert.ok(report.inventory.callNames.includes("preview.feedback.write"));
  assert.ok(!report.inventory.callNames.includes("preview.feedback"));
});

test("old transports and frames cannot return", () => {
  rejected("streamMethods", "&[];", '&[("events", StreamMethod::Live, false)];', "retired exchange events");
  rejected("endpoint", "if stream.head.method == CALL_METHOD", 'if stream.head.method == "rpc"', "retired exchange rpc");
  rejected("requests", "pub enum Request {", "pub enum ServerFrame {}\npub enum Request {", "legacy ServerFrame");
});

test("state reads cannot come back through the action decoder", () => {
  rejected("requests", '"session.page", rename_all = "camelCase", skip_deserializing', '"session.page", rename_all = "camelCase"', "state read session.page");
  rejected("requests", "pub enum Request {", 'pub enum Request {\n    #[serde(rename = "session.get")]\n    SessionGet,', "state read session.get");
  rejected("requests", '"subscribe", rename_all = "camelCase", skip_deserializing', '"subscribe", rename_all = "camelCase"', "retired wire operation subscribe");
  rejected("requests", "pub enum Request {", 'pub enum Request {\n    #[serde(rename = "pty.open")]\n    PtyOpen,', "retired request pty.open");
});

test("renumbering a retired capability still fails", () => {
  rejected("router", '&["fabric.channels.v1"]', '&[\n"catalog.sync.v2", "fabric.channels.v1"\n]', "retired capability catalog.sync.v2");
});
