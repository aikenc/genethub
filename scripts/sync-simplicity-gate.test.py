import copy
import importlib.util
import json
import unittest
from pathlib import Path

_path = Path(__file__).with_name("sync-simplicity-gate.py")
_spec = importlib.util.spec_from_file_location("sync_simplicity_gate", _path)
gate = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(gate)

BUDGET = json.loads(gate.BUDGET.read_text())


class MilestoneBudget(unittest.TestCase):
    def setUp(self):
        self.measured = dict.fromkeys(gate.METRICS, 0)

    def test_committed_budget_is_valid_and_anchored(self):
        self.assertEqual(gate.validate_budget(BUDGET), [])
        budget = copy.deepcopy(BUDGET)
        budget["baseline"]["main"] = "1fc916f7"
        self.assertTrue(gate.validate_budget(budget))

    def test_milestone_limits_cannot_rise_or_disappear(self):
        for name, maximum in gate.MILESTONE_LIMITS.items():
            budget = copy.deepcopy(BUDGET)
            budget["milestoneLimits"][name] = maximum + 1
            self.assertTrue(gate.validate_budget(budget))
            del budget["milestoneLimits"][name]
            self.assertTrue(gate.validate_budget(budget))

    def test_normal_checks_expose_size_and_entry_counts_without_gating_them(self):
        for name in (*gate.MILESTONE_LIMITS, "protocol.entryPoints", "protocol.callNames"):
            if name != "lines.generated":
                self.measured[name] = 200_000
        rows = {row["metric"]: row for row in gate.evaluate(BUDGET, self.measured, False)}
        self.assertTrue(all(row["ok"] for row in rows.values()))
        milestone = {row["metric"]: row for row in gate.evaluate(BUDGET, self.measured, True)}
        for name in gate.MILESTONE_LIMITS:
            if name != "lines.generated":
                self.assertFalse(milestone[name]["ok"])
        self.assertTrue(milestone["protocol.entryPoints"]["ok"])
        self.assertTrue(milestone["protocol.callNames"]["ok"])

    def test_zero_targets_and_generated_cap_apply_on_every_candidate(self):
        for name in (*gate.ZERO_TARGETS, "lines.generated"):
            with self.subTest(name=name):
                measured = {**self.measured, name: BUDGET["milestoneLimits"].get(name, 0) + 1}
                for milestone in (False, True):
                    failed = [row["metric"] for row in gate.evaluate(BUDGET, measured, milestone) if not row["ok"]]
                    self.assertEqual(failed, [name])


class MilestoneStructure(unittest.TestCase):
    def test_wire_entries_do_not_depend_on_handler_names(self):
        source = {
            gate.ACTION_REGISTRY: b"""
"session.drafts.edit" => (Draft, new_writer);
"round.trunk.list" => (Round, new_reader);
"session.summary" => (Summary, new_reader);
""",
        }
        self.assertTrue(all(gate.final_phase_exits(source.get).values()))

    def test_retired_sync_parallel_paths_and_read_tunnels_are_rejected_at_milestone(self):
        for path, source, key in (
            (gate.SESSION_MANAGER, b"fn history_snapshot() {}", "history-expansion"),
            (gate.CLIENT_FILE, b"private fillGap() {}", "history-page-install"),
            ("apps/daemon/src/dataplane/sync.rs", b"struct SessionPageScope {}", "generic-sync"),
            ("packages/proto/src/provider_control.rs", b"enum Command {\n    Get { id: String },\n}", "honest-reads"),
            (gate.ACTION_REGISTRY, b'"preview.feedback" => (Tunnel, writer);', "honest-reads"),
        ):
            with self.subTest(path=path):
                self.assertFalse(gate.final_phase_exits({path: source}.get)[key])


class PublishedContracts(unittest.TestCase):
    def test_schema_baseline_contents_are_pinned(self):
        raw = (gate.ROOT / gate.CLI_SCHEMA_BASELINE).read_text()
        self.assertIsNone(gate.verify_schema_baseline(raw))
        changed = json.loads(raw)
        changed["commands"][0]["inputSchema"].pop("required")
        self.assertIsNotNone(gate.verify_schema_baseline(json.dumps(changed)))
        self.assertIsNotNone(gate.verify_schema_baseline(None))

    def test_loss_of_active_rust_or_typescript_test_requires_explicit_replacement(self):
        before = gate.test_counts([
            ("src/lib.rs", b"#[test]\nfn old() {}\n#[tokio::test]\nasync fn other() {}"),
            ("src/panel.test.tsx", b"  it('previous', () => {});\n  test.each([1])('matrix', () => {});"),
        ])
        after = gate.test_counts([
            ("src/lib.rs", b"#[test]\nfn old() {}"),
            ("src/panel.test.tsx", b"  it.skip('previous', () => {});\n  test.each([1])('matrix', () => {});"),
            ("testing/deprecated/archive/panel.test.tsx", b"it('previous', () => {});"),
        ])
        self.assertEqual(before, {"Rust": 2, "TypeScript": 2})
        self.assertEqual(after, {"Rust": 1, "TypeScript": 1})
        self.assertEqual(len(gate.test_reductions(before, after, "Remove unused harness")), 2)
        self.assertEqual(len(gate.test_reductions(before, after, "Test-Replaced: previous -> previous")), 2)
        msg = "Strengthen parity\n\nTest-Replaced: previous -> actual browser parity"
        self.assertEqual(gate.test_reductions(before, after, msg), [])


class StructureIsCounted(unittest.TestCase):
    def metrics(self, path, text, family):
        metrics = dict.fromkeys(gate.METRICS, 0)
        gate.count_structure(path, text, family, metrics)
        return metrics

    def test_cli_mirrors(self):
        m = self.metrics("apps/daemon/src/cli_front/x.rs",
                         "let r = Request::AgentList;\nmatch x { Reply::Agents(a) => a }", "cli-front")
        self.assertEqual((m["cli.requestConstructions"], m["cli.replyMatches"]), (1, 1))

    def test_workbench_scope_wrapper_and_timer(self):
        m = self.metrics("packages/workbench/src/protocol/client.ts",
                         'this.followSync("devices", f);\nsetInterval(refresh, 30_000);', "workbench-state")
        self.assertEqual((m["workbench.scopeWrappers"], m["workbench.stateTimers"]), (1, 1))

    def test_ui_clock_is_not_a_state_timer(self):
        m = self.metrics("packages/workbench/src/session/TimelineView.tsx", "setInterval(tick, 1000);", None)
        self.assertEqual(m["workbench.stateTimers"], 0)

    def test_scope_dispatch_arm(self):
        text = 'match s {\n        "agents" if known.is_none() => a(),\n        "file-tree" | "git-status" => b(),\n'
        m = self.metrics("apps/daemon/src/dataplane/sync.rs", text, "daemon-sync")
        self.assertEqual(m["registry.scopeDispatchArms"], 2)

    def test_cursor_codecs_outside_the_framework(self):
        text = ("struct CliPageCursor {\n}\nfn encode_page_cursor(c: String) -> String {}\n"
                "pub(crate) fn parse_trunk_cursor<'a>(c: &'a str) {}\nlet cursor = next;\n")
        self.assertEqual(self.metrics("apps/daemon/src/cli_front/query.rs", text, "cli-front")["daemon.cursorCodecs"], 3)
        self.assertEqual(self.metrics("apps/daemon/src/dataplane/sync.rs", text, "daemon-sync")["daemon.cursorCodecs"], 0)

    def test_forbidden_symbols_and_files(self):
        text = "fn handle_directory() {}\nlet e: SequencedEvent; let catalog_synced = 1; // DirectoryBatchX\n"
        m = self.metrics("apps/daemon/src/dataplane/sync.rs", text, "daemon-sync")
        self.assertEqual(m["arch.forbiddenSymbols"], 2)
        self.assertEqual(self.metrics("apps/daemon/src/session/catalog.rs", "", "daemon-state")["arch.forbiddenFiles"], 1)

    def test_published_cli_alias_may_keep_since_seq(self):
        text = '        sinceSeq: Count = "--since-seq" @ ["type" => x],\n        let since_seq = 1;\n'
        self.assertEqual(self.metrics("apps/daemon/src/cli_front/generic.rs", text, "cli-front")["arch.forbiddenSymbols"], 1)
        self.assertEqual(self.metrics("apps/daemon/src/cli_front/converse.rs", text, "cli-front")["arch.forbiddenSymbols"], 2)

    def test_client_data_methods(self):
        text = ("export class Client {\n  constructor(o) {}\n  connect(): void {}\n  readScope(s) {}\n"
                "  async call(r) {}\n  followCatalog<T>(h) {}\n  private pump() {}\n  watchScope(s) {}\n}\n")
        self.assertEqual(gate.client_data_methods(text), 2)
        self.assertEqual(self.metrics(gate.CLIENT_FILE, text, "workbench-state")["arch.clientDataMethods"], 2)

    def test_state_broadcasts_count_only_daemon_state(self):
        text = "events: broadcast::Sender<E>,\nlet (tx, _) = broadcast::channel(8);\nuse tokio::sync::broadcast;\n"
        self.assertEqual(self.metrics("apps/daemon/src/devices.rs", text, "daemon-state")["daemon.stateBroadcasts"], 2)
        self.assertEqual(self.metrics("apps/daemon/src/adapter/mod.rs", text, None)["daemon.stateBroadcasts"], 0)


class RustfmtNormalizedLines(unittest.TestCase):
    def test_equivalent_rust_formatting_has_identical_production_loc(self):
        compact = b"fn value() { let item = 1; assert_eq!(item, 1); }\n"
        formatted = b"fn value() {\n    let item = 1;\n    assert_eq!(item, 1);\n}\n"
        self.assertEqual(
            gate.ledger.production_lines("apps/daemon/src/example.rs", compact),
            gate.ledger.production_lines("apps/daemon/src/example.rs", formatted),
        )

    def test_rustfmt_version_is_pinned(self):
        self.assertEqual(gate.ledger.RUSTFMT_VERSION, "rustfmt 1.9.0-stable (59807616e1 2026-04-14)")

    def test_request_literals_only_count_request_names(self):
        files = {
            "packages/workbench/src/session/store.ts": 'client.call({ type: "session.send", payload }); x({type: "pty.write"})',
            "packages/workbench/src/a.tsx": 'call({type:"workspace.open", payload: {}})',
            "apps/daemon/src/x.rs": 'type: "session.send"',
        }
        self.assertEqual(gate.request_literals(files, {"session.send", "workspace.open"}), 2)

    def test_protocol_names(self):
        rpc = ('pub enum Request {\n    #[serde(rename = "a.list")]\n    AList,\n'
               '    #[serde(rename = "b.set", skip_deserializing)]\n    BSet,\n'
               '    #[serde(rename = "c.do")]\n    CDo,\n}\npub enum Reply {\n    Agents(X),\n    Ack,\n}\n')
        views = '{"reads": {"a.list": "a"}, "history": []}'
        call = "if crate::session_views::view_scope(&self.name).is_some() { return Err(e); }"
        self.assertEqual(gate.protocol_names(rpc, views, call), (3, 1, 2))


class Retirement(unittest.TestCase):
    def test_rejects_retired_parallel_paths_on_every_candidate(self):
        for path, source, key in (
            (gate.ACTION_REGISTRY, b'"session.read" => (History, reader);', "round-timeline"),
            ("apps/daemon/src/dataplane/live.rs", b"stream.write_message(update.as_ref()).await?;", "round-timeline"),
            (gate.ACTION_REGISTRY, b'"session.drafts.replace" => (Draft, writer);', "draft-keyed-commit"),
            (gate.WORKBENCH_STATE, b"const adoptCatalog = () => null;", "workbench-cache"),
        ):
            with self.subTest(path=path, key=key):
                result = gate.ownership_report({path: source}.get)
                self.assertFalse(result[key]["ok"])
                self.assertTrue(result[key]["findings"])


if __name__ == "__main__":
    unittest.main()
