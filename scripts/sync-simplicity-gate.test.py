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


def mutated(change):
    budget = copy.deepcopy(BUDGET)
    change(budget)
    return gate.validate_budget(budget)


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


class BudgetCannotBeLoosened(unittest.TestCase):
    def test_committed_budget_is_valid(self):
        self.assertEqual(gate.validate_budget(BUDGET), [])

    def test_ceiling_cannot_rise_above_adopted(self):
        def change(b):
            row = b["metrics"]["lines.cli-front"]
            row["ceiling"] = row["adopted"] + 1
        self.assertTrue(any("may not exceed adopted" in e for e in mutated(change)))

    def test_previously_reduced_ceiling_cannot_increase(self):
        previous = copy.deepcopy(BUDGET)
        previous["metrics"]["lines.cli-front"]["ceiling"] -= 1
        self.assertIn("lines.cli-front", gate.validate_ratchet(BUDGET, previous)[0])
        self.assertEqual(gate.validate_ratchet(previous, BUDGET), [])

    def test_metric_cannot_be_dropped(self):
        self.assertTrue(mutated(lambda b: b["metrics"].pop("cli.replyMatches")))

    def test_structural_targets_stay_zero(self):
        def change(b):
            b["metrics"]["workbench.scopeWrappers"]["target"] = 1
        self.assertTrue(any("must be 0" in e for e in mutated(change)))

    def test_whole_repo_target_keeps_minimum_reduction(self):
        def change(b):
            b["metrics"]["lines.product"]["target"] = b["metrics"]["lines.product"]["main"] - 2000
        self.assertTrue(any("15000 below main" in e for e in mutated(change)))

    def test_unregistered_target_revision_is_refused(self):
        self.assertTrue(any("not registered" in e for e in mutated(lambda b: b.update(targetRevision="self-approved"))))

    def test_target_rises_only_with_a_newly_adopted_revision(self):
        metric = "lines.daemon-state"
        revision = "20261124-inventory"
        plan = gate.TARGET_REVISIONS[revision]
        maximum = plan["targets"][metric]
        previous = copy.deepcopy(BUDGET)
        previous.pop("targetRevision", None)
        previous["metrics"][metric].update(ceiling=maximum + 1, target=maximum - 1)

        raised = copy.deepcopy(previous)
        raised["metrics"][metric]["target"] = maximum
        self.assertTrue(gate.validate_ratchet(raised, previous))
        adopted = copy.deepcopy(raised)
        adopted["targetRevision"] = revision
        self.assertEqual(gate.validate_ratchet(adopted, previous, plan["parent"]), [])
        self.assertTrue(gate.validate_ratchet(adopted, previous, "0" * 40))
        self.assertTrue(gate.validate_ratchet(previous, adopted, plan["parent"]))

        above_maximum = copy.deepcopy(adopted)
        above_maximum["metrics"][metric]["target"] = maximum + 1
        self.assertTrue(gate.validate_ratchet(above_maximum, adopted))
        self.assertTrue(gate.validate_ratchet(above_maximum, previous, plan["parent"]))

    def test_proposal_depth_targets_stay_zero(self):
        for metric in ("protocol.requestNames", "protocol.replyVariants",
                       "workbench.requestLiterals", "daemon.cursorCodecs"):
            def change(b, metric=metric):
                b["metrics"][metric]["target"] = 1
            self.assertTrue(any("must be 0" in e for e in mutated(change)), metric)

    def test_state_model_targets_stay_zero(self):
        for metric in ("arch.forbiddenSymbols", "arch.forbiddenFiles", "arch.clientDataMethods"):
            def change(b, metric=metric):
                b["metrics"][metric]["target"] = 1
            self.assertTrue(any("must be 0" in e for e in mutated(change)), metric)

    def test_state_broadcast_target_stays_zero(self):
        def change(b):
            b["metrics"]["daemon.stateBroadcasts"]["target"] = 1
        self.assertTrue(any("must be 0" in e for e in mutated(change)))

    def test_new_metric_may_be_introduced_but_then_only_ratchets(self):
        previous = copy.deepcopy(BUDGET)
        del previous["metrics"]["daemon.cursorCodecs"]
        self.assertEqual(gate.validate_ratchet(BUDGET, previous), [])
        raised = copy.deepcopy(BUDGET)
        raised["metrics"]["daemon.cursorCodecs"]["ceiling"] += 1
        self.assertTrue(gate.validate_ratchet(raised, BUDGET))

    def test_new_metric_baseline_is_pinned(self):
        def change(b):
            b["metrics"]["workbench.requestLiterals"]["adopted"] += 10
            b["metrics"]["workbench.requestLiterals"]["ceiling"] += 10
        self.assertTrue(any("measured" in e for e in mutated(change)))

    def test_exceptions_are_refused(self):
        self.assertTrue(mutated(lambda b: b["exceptions"].append({"metric": "lines.product"})))

    def test_generated_growth_is_capped(self):
        def change(b):
            row = b["metrics"]["lines.generated"]
            row["ceiling"] = row["target"] = gate.GROWTH_ALLOWED["lines.generated"] + 1
        self.assertTrue(mutated(change))

    def test_baseline_is_pinned(self):
        self.assertTrue(mutated(lambda b: b["baseline"].update(adopted="0" * 40)))

    def test_budget_file_cannot_move_its_starting_point(self):
        def change(b):
            b["metrics"]["lines.product"]["adopted"] += 500
            b["metrics"]["lines.product"]["ceiling"] += 500
        self.assertTrue(any("measured" in e for e in mutated(change)))

    def test_recorded_adopted_must_match_measurement(self):
        measured = {name: BUDGET["metrics"][name]["adopted"] for name in gate.METRICS}
        measured["lines.protocol"] += 1
        errors = gate.validate_budget(BUDGET, measured)
        self.assertTrue(any("measured" in e for e in errors))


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


class Evaluation(unittest.TestCase):
    def test_check_uses_ceiling_and_complete_uses_target(self):
        measured = {name: BUDGET["metrics"][name]["ceiling"] for name in gate.METRICS}
        self.assertTrue(all(row["ok"] for row in gate.evaluate(BUDGET, measured, "check")))
        measured["lines.cli-front"] += 1
        failed = [r["metric"] for r in gate.evaluate(BUDGET, measured, "check") if not r["ok"]]
        self.assertEqual(failed, ["lines.cli-front"])
        done = {name: BUDGET["metrics"][name]["target"] for name in gate.METRICS}
        self.assertTrue(all(row["ok"] for row in gate.evaluate(BUDGET, done, "complete")))
        done["registry.handwrittenTables"] = 1
        self.assertFalse(all(row["ok"] for row in gate.evaluate(BUDGET, done, "complete")))



class Focus(unittest.TestCase):
    def state(self, **values):
        row = {name: BUDGET["metrics"][name]["target"] + 10 for name in gate.FOCUS_METRICS}
        row["lines.product"] = 1000
        row.update(values)
        return row

    def test_product_change_must_advance_a_focus_metric(self):
        before = self.state()
        same = dict(before)
        self.assertTrue(any("no focus metric went down" in f
                            for f in gate.focus_findings(BUDGET, before, same, True, "")))
        moved = dict(before, **{"daemon.stateBroadcasts": before["daemon.stateBroadcasts"] - 1})
        self.assertEqual(gate.focus_findings(BUDGET, before, moved, True, ""), [])

    def test_tests_or_docs_only_commit_is_not_judged(self):
        before = self.state()
        self.assertEqual(gate.focus_findings(BUDGET, before, dict(before), False, ""), [])

    def test_focus_metric_may_not_rise_even_with_progress_elsewhere(self):
        before = self.state()
        after = dict(before, **{"arch.forbiddenSymbols": before["arch.forbiddenSymbols"] + 1,
                                "lines.daemon-state": before["lines.daemon-state"] - 50})
        self.assertTrue(any("went up" in f for f in gate.focus_findings(BUDGET, before, after, True, "")))

    def test_exemption_is_bounded(self):
        before = self.state()
        small = dict(before, **{"lines.product": before["lines.product"] + gate.FOCUS_EXEMPT_GROWTH})
        big = dict(before, **{"lines.product": before["lines.product"] + gate.FOCUS_EXEMPT_GROWTH + 1})
        message = "Fix\n\nFocus-Exempt: crash in preview feedback\n"
        self.assertEqual(gate.focus_findings(BUDGET, before, small, True, message), [])
        self.assertTrue(gate.focus_findings(BUDGET, before, big, True, message))
        self.assertTrue(gate.focus_findings(BUDGET, before, small, True, "Focus-Exempt:\n"))

    def test_rule_ends_when_focus_targets_are_met(self):
        done = {name: BUDGET["metrics"][name]["target"] for name in gate.FOCUS_METRICS}
        done["lines.product"] = 1000
        self.assertEqual(gate.focus_findings(BUDGET, done, dict(done), True, ""), [])

    def test_unratcheted_headroom_is_reported(self):
        measured = {name: BUDGET["metrics"][name]["ceiling"] for name in gate.METRICS}
        self.assertEqual(gate.unratcheted(BUDGET, measured), [])
        measured["lines.cli-front"] -= 1
        self.assertEqual(gate.unratcheted(BUDGET, measured), ["lines.cli-front"])

if __name__ == "__main__":
    unittest.main()
