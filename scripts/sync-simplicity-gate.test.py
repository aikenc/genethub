import copy
import importlib.util
import json
import unittest
from pathlib import Path
from unittest.mock import patch

_path = Path(__file__).with_name("sync-simplicity-gate.py")
_spec = importlib.util.spec_from_file_location("sync_simplicity_gate", _path)
gate = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(gate)

BUDGET = json.loads(gate.BUDGET.read_text())


def mutated(change):
    budget = copy.deepcopy(BUDGET)
    change(budget)
    return gate.validate_budget(budget)


class FinalPhase(unittest.TestCase):
    def test_final_product_limit_is_hard(self):
        measured = {name: row["target"] for name, row in BUDGET["metrics"].items()}
        measured["lines.product"] += 1
        evaluated = {row["metric"]: row for row in gate.evaluate(BUDGET, measured, "complete")}
        self.assertFalse(evaluated["lines.product"]["ok"])
        self.assertEqual(evaluated["lines.product"]["targetGap"], 1)

    def test_module_plan_allocates_the_entire_measured_gap(self):
        import hashlib
        raw = (gate.ROOT / gate.FINAL_PHASE_PATH).read_bytes()
        self.assertEqual(hashlib.sha256(raw).hexdigest(), gate.FINAL_PHASE_DIGEST)
        policy = json.loads(raw)
        self.assertEqual(policy["baseline"], gate.FINAL_PHASE_BASE)
        rows = policy["modules"]
        self.assertEqual(len({row["id"] for row in rows}), 14)
        self.assertEqual(sum(len(row["items"]) for row in rows), 40)
        self.assertEqual(sum(row["baseline"] for row in rows), 57_958)
        self.assertEqual(sum(sum(row["items"]) for row in rows), 8_661)
        self.assertEqual(sum(row["baseline"] - row["target"] for row in rows), 8_661)
        for row in rows:
            self.assertEqual(row["baseline"] - row["target"], sum(row["items"]))

    def test_renaming_a_retired_route_cannot_replace_the_new_read_and_write_owners(self):
        registry = "packages/proto/src/registry.rs"
        exits = gate.final_phase_exits({registry: b'"session.drafts.old" "round.latest"'}.get)
        self.assertFalse(exits["draft-keyed-commit"])
        self.assertFalse(exits["history-expansion"])

    def test_current_round_and_finite_pages_share_one_registered_reader(self):
        registry = "packages/proto/src/registry.rs"
        manager = "apps/daemon/src/session/manager.rs"
        source = {
            registry: b'"round.trunk.list" => (RoundLayerQuery, (session read_round_layer, limit), "layer", true, SessionWatch: session);',
            manager: b'impl Manager {\n    async fn read_round_layer(&self) -> Result<Option<RoundLayer>> {\n        Ok(None)\n    }\n}',
        }
        self.assertTrue(gate.final_phase_exits(source.get)["history-expansion"])
        source[registry] += b'\n"round.latest" => (Legacy, old_reader);'
        self.assertFalse(gate.final_phase_exits(source.get)["history-expansion"])

    def test_superseded_module_quotas_are_diagnostic_but_exit_checks_still_gate(self):
        raw = (gate.ROOT / gate.FINAL_PHASE_PATH).read_bytes()
        counts = {row["id"]: row["target"] + 1 for row in json.loads(raw)["modules"]}
        exits = {name: True for name in gate.final_phase_exits(lambda _: b"\"session.drafts.edit\" \"round.latest\"")}
        with patch.object(gate, "read_blob_bytes", return_value=raw), \
             patch.object(gate, "final_phase_counts", return_value=counts), \
             patch.object(gate, "final_phase_exits", return_value=exits):
            report = gate.final_phase_report("candidate-index")
        self.assertTrue(report["ok"])
        self.assertFalse(report["moduleTargetsEnforced"])
        self.assertTrue(all(not row["ok"] for row in report["modules"]))
        exits["draft-keyed-commit"] = False
        with patch.object(gate, "read_blob_bytes", return_value=raw), \
             patch.object(gate, "final_phase_counts", return_value=counts), \
             patch.object(gate, "final_phase_exits", return_value=exits):
            report = gate.final_phase_report("candidate-index")
        self.assertFalse(report["ok"])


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
        self.assertTrue(any("18506 below main" in e for e in mutated(change)))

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

    def test_derived_goal_revision_can_follow_an_existing_target_revision(self):
        revision = "20261127-derived-total"
        plan = gate.TARGET_REVISIONS[revision]
        previous = copy.deepcopy(BUDGET)
        previous["targetRevision"] = "20261124-inventory"
        previous["measurementRevision"] = "rustfmt-1.9.0-edition-2021"
        for metric, target in plan["targets"].items():
            previous["metrics"][metric]["target"] = target + 100
        adopted = copy.deepcopy(previous)
        adopted["targetRevision"] = revision
        for metric, target in plan["targets"].items():
            adopted["metrics"][metric]["target"] = target
        self.assertEqual(gate.validate_ratchet(adopted, previous, plan["parent"]), [])
        self.assertTrue(gate.validate_ratchet(adopted, previous, "0" * 40))

        above = copy.deepcopy(adopted)
        above["metrics"]["lines.product"]["target"] += 1
        self.assertTrue(gate.validate_ratchet(above, previous, plan["parent"]))

    def test_rustfmt_measurement_revision_rebases_only_registered_line_ceilings(self):
        revision = "rustfmt-1.9.0-edition-2021"
        plan = gate.MEASUREMENT_REVISIONS[revision]
        previous = copy.deepcopy(BUDGET)
        previous.pop("measurementRevision", None)
        adopted = copy.deepcopy(previous)
        adopted["measurementRevision"] = revision
        for name, ceiling in plan["ceilings"].items():
            adopted["metrics"][name]["ceiling"] = ceiling
        self.assertEqual(gate.validate_ratchet(adopted, previous, plan["parent"]), [])
        self.assertTrue(gate.validate_ratchet(adopted, previous, "0" * 40))

        wrong_ceiling = copy.deepcopy(adopted)
        wrong_ceiling["metrics"]["lines.product"]["ceiling"] += 1
        self.assertTrue(gate.validate_ratchet(wrong_ceiling, previous, plan["parent"]))
        wrong_target = copy.deepcopy(adopted)
        wrong_target["metrics"]["lines.product"]["target"] += 1
        self.assertTrue(gate.validate_ratchet(wrong_target, previous, plan["parent"]))

    def test_measurement_revision_cannot_be_self_declared_or_changed_later(self):
        previous = copy.deepcopy(BUDGET)
        previous.pop("measurementRevision", None)
        self.assertTrue(gate.validate_ratchet(BUDGET, previous, "0" * 40))
        self.assertEqual(gate.validate_ratchet(BUDGET, previous,
                                              gate.MEASUREMENT_REVISIONS[
                                                  "rustfmt-1.9.0-edition-2021"]["parent"]), [])

        later = copy.deepcopy(BUDGET)
        later["measurementRevision"] = None
        self.assertTrue(gate.validate_ratchet(later, BUDGET))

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


class Evaluation(unittest.TestCase):
    def test_ratchet_writes_only_when_budget_bytes_change(self):
        raw = json.dumps(BUDGET, indent=2, ensure_ascii=False) + "\n"
        measured = {name: row["ceiling"] for name, row in BUDGET["metrics"].items()}
        with patch.object(gate, "BUDGET") as budget_file, \
             patch.object(gate, "read_blob", return_value=raw), \
             patch.object(gate, "measure", return_value=measured), patch("builtins.print"):
            budget_file.exists.return_value = True
            budget_file.read_text.return_value = raw
            self.assertEqual(gate.main(["ratchet", "--rev", "INDEX"]), 0)
            budget_file.write_text.assert_not_called()

            measured["lines.product"] -= 1
            self.assertEqual(gate.main(["ratchet", "--rev", "INDEX"]), 0)
            budget_file.write_text.assert_called_once()
            updated = json.loads(budget_file.write_text.call_args.args[0])
            self.assertEqual(updated["metrics"]["lines.product"]["ceiling"], measured["lines.product"])

    def test_complete_enforces_each_family_even_within_its_ratchet_ceiling(self):
        measured = {name: BUDGET["metrics"][name]["target"] for name in gate.METRICS}
        families = gate.TARGET_REVISIONS["20261127-derived-total"]["targets"].keys() - {"lines.product", "lines.all"}
        for name in families:
            with self.subTest(metric=name):
                budget = copy.deepcopy(BUDGET)
                budget["metrics"][name]["ceiling"] = measured[name] + 1
                over = {**measured, name: measured[name] + 1}
                self.assertTrue(all(row["ok"] for row in gate.evaluate(budget, over, "check")))
                rows = gate.evaluate(budget, over, "complete")
                self.assertEqual([row["metric"] for row in rows if not row["ok"]], [name])

    def test_check_uses_ceiling_and_complete_checks_structural_targets(self):
        measured = {name: BUDGET["metrics"][name]["ceiling"] for name in gate.METRICS}
        self.assertTrue(all(row["ok"] for row in gate.evaluate(BUDGET, measured, "check")))
        measured["lines.cli-front"] += 1
        failed = [r["metric"] for r in gate.evaluate(BUDGET, measured, "check") if not r["ok"]]
        self.assertEqual(failed, ["lines.cli-front"])
        done = {name: BUDGET["metrics"][name]["target"] for name in gate.METRICS}
        self.assertTrue(all(row["ok"] for row in gate.evaluate(BUDGET, done, "complete")))
        done["registry.handwrittenTables"] = 1
        self.assertFalse(all(row["ok"] for row in gate.evaluate(BUDGET, done, "complete")))



class Ownership(unittest.TestCase):
    metadata_store = b"""
    fn save_meta() {
        self.save_meta_checked(meta, || Ok(()));
    }
    fn save_meta_checked() {
        self.save_meta_checked_with_sources(meta, validate, &[], || {});
    }
    fn save_meta_checked_with_sources() {
        self.sync_objects.commit_confirmed_many(
            &sources,
            || {
                save_private_confirmed()?;
                Ok(candidate)
            },
            |confirmed| {
                install_additional(confirmed);
            },
        )
    }
    fn save_live_meta_confirmed() {
        self.save_meta_checked_with_sources(meta, validate, &[source], install_live);
    }
    fn apply_home() {
        install_confirmed();
    }
"""

    object_store = b"""
    fn lock_commit() {
        self.0.commit.lock().unwrap()
    }
    fn commit_confirmed() {
        Self::commit_confirmed_many(&[source], persist, install_confirmed);
    }
    fn commit_confirmed_many() {
        let unique: BTreeMap<_, _> = sources
            .iter()
            .map(|source| (source.identity(), *source))
            .collect();
        let _guards: Vec<_> = unique.values().map(|source| source.lock_commit()).collect();
        let committed = persist()?;
        install_confirmed(committed);
        for source in unique.values() {
            source.advance();
        }
        Ok(())
    }
"""

    def test_multi_projection_commit_rejects_late_lock_and_early_publication(self):
        for unsafe in (
            self.object_store.replace(b"        let committed = persist()?;\n", b"").replace(
                b"        let _guards:", b"        let committed = persist()?;\n        let _guards:"
            ),
            self.object_store.replace(b"install_confirmed(committed);", b"source.advance();"),
            self.object_store.replace(b"self.0.commit.lock()", b"other_lock.lock()"),
        ):
            with self.subTest(unsafe=unsafe):
                self.assertFalse(self.audit(**{gate.OBJECT_STORE: unsafe})["session-metadata"]["ok"])

    def test_delegated_commit_keeps_lock_persist_install_publish_order(self):
        delegated = self.object_store.replace(b"    fn commit_confirmed_many() {", b"""
    fn commit_confirmed_many() {
        Self::commit_sources(sources, || Ok((install_confirmed(persist()?), true)))
    }
    fn commit_sources() {""").replace(
            b"""        let committed = persist()?;
        install_confirmed(committed);
        for source in unique.values() {
            source.advance();
        }
        Ok(())""",
            b"""        let (installed, changed) = commit()?;
        if changed {
            for source in unique.values() {
                source.advance();
            }
        }
        Ok(installed)""",
        )
        self.assertTrue(self.audit(**{gate.OBJECT_STORE: delegated})["session-metadata"]["ok"])
        dependent = delegated.replace(b".map(|source| (source.identity(), *source))", b""".flat_map(|source| {
                std::iter::successors(Some(*source), |source| source.0.dependent.as_ref())
            })
            .map(|source| (source.identity(), source))""")
        self.assertTrue(self.audit(**{gate.OBJECT_STORE: dependent})["session-metadata"]["ok"])
        single_source = dependent.replace(b"fn commit_sources() {", b"""
    fn commit_sources() {
        if let [source] = sources {
            if source.0.dependent.is_none() {
                let _guard = source.lock_commit();
                let (installed, changed) = commit()?;
                if changed {
                    source.advance();
                }
                return Ok(installed);
            }
        }""")
        self.assertTrue(self.audit(**{gate.OBJECT_STORE: single_source})["session-metadata"]["ok"])
        for unsafe in (
            delegated.replace(b"        let (installed, changed) = commit()?;\n", b"").replace(
                b"        let _guards:", b"        let (installed, changed) = commit()?;\n        let _guards:"
            ),
            delegated.replace(b"|| Ok((install_confirmed(persist()?), true))",
                              b"|| { install_confirmed(staged); Ok((persist()?, true)) }"),
            delegated.replace(b"if changed", b"if true"),
            dependent.replace(b"BTreeMap<_, _>", b"HashMap<_, _>"),
            dependent.replace(b"source.0.dependent.as_ref()", b"None"),
            single_source.replace(b"if let [source] = sources", b"if let Some(source) = sources.first()"),
            single_source.replace(b"source.0.dependent.is_none()", b"true"),
            single_source.replace(b"let _guard = source.lock_commit();", b"source.advance();"),
            single_source.replace(b"source.advance();", b"source.advance(); return Ok(None);", 1),
        ):
            with self.subTest(unsafe=unsafe):
                self.assertFalse(self.audit(**{gate.OBJECT_STORE: unsafe})["session-metadata"]["ok"])

    def test_shared_publication_requires_both_single_and_dependent_source_guards(self):
        production = b"""
    fn lock_commit() {
        self.0.commit.lock().unwrap()
    }
    fn commit_confirmed() {
        Self::commit_confirmed_many(&[source], persist, install_confirmed);
    }
    fn commit_confirmed_many() {
        Self::commit_sources(sources, || Ok((install_confirmed(persist()?), true)))
    }
    fn commit_sources() {
        let single = match sources {
            [source] if source.0.dependent.is_none() => Some(*source),
            _ => None,
        };
        let _single_guard = single.map(Self::lock_commit);
        let unique: BTreeMap<_, _> = if single.is_some() {
            BTreeMap::new()
        } else {
            sources.iter()
                .flat_map(|source| {
                    std::iter::successors(Some(*source), |source| source.0.dependent.as_ref())
                })
                .map(|source| (source.identity(), source))
                .collect()
        };
        let multiple = unique.values().copied();
        let _guards: Vec<_> = multiple.clone().map(Self::lock_commit).collect();
        let (installed, changed) = commit()?;
        if changed {
            for source in single.into_iter().chain(multiple) {
                source.advance();
            }
        }
        Ok(installed)
    }
"""
        self.assertTrue(self.audit(**{gate.OBJECT_STORE: production})["session-metadata"]["ok"])
        for before, after in (
            (b"[source] if source.0.dependent.is_none()", b"[source]"),
            (b"BTreeMap<_, _>", b"HashMap<_, _>"),
            (b"single.map(Self::lock_commit)", b"single"),
            (b"let _guards: Vec<_> = multiple.clone().map(Self::lock_commit).collect();",
             b"let _guards = ();"),
            (b"source.0.dependent.as_ref()", b"None"),
            (b"single.into_iter().chain(multiple)", b"multiple"),
            (b"if changed {\n            for source in single", b"if true {\n            for source in single"),
        ):
            with self.subTest(before=before):
                self.assertIn(before, production)
                unsafe = production.replace(before, after)
                self.assertFalse(self.audit(**{gate.OBJECT_STORE: unsafe})["session-metadata"]["ok"])

        centralized = production.replace(
            b"if changed {\n            for source", b"if changed {\n            let quiet = quiet.map(Self::identity);\n            for source",
        ).replace(b"source.advance();", b"source.advance(quiet != Some(source.identity()));") + b"""
    fn advance() {
        self.0.changes.send_if_modified(|version| {
            *version += 1;
            notify
        });
    }
"""
        self.assertTrue(self.audit(**{gate.OBJECT_STORE: centralized})["session-metadata"]["ok"])
        for before, after in (
            (b"*version += 1;", b"*version += 2;"),
            (b"notify\n", b"true\n"),
            (b"source.advance(quiet != Some(source.identity()));", b"source.advance(true);"),
        ):
            with self.subTest(before=before):
                self.assertIn(before, centralized)
                unsafe = centralized.replace(before, after)
                self.assertFalse(self.audit(**{gate.OBJECT_STORE: unsafe})["session-metadata"]["ok"])

    def test_draft_registration_can_call_the_confirmed_writer_directly(self):
        registry = b'"session.drafts.edit" => (SessionDraftsEdit, SessionDraftsArgs, (sessions edit_drafts, session_id.as_str, change), "", false => ());'
        router = "apps/daemon/src/router.rs"
        self.assertTrue(self.audit(**{gate.ACTION_REGISTRY: registry, router: b""})["draft-keyed-commit"]["ok"])
        for unexpected in (b"update_meta", b"edit_drafts_unconfirmed"):
            with self.subTest(unexpected=unexpected):
                changed = registry.replace(b"edit_drafts", unexpected)
                self.assertFalse(self.audit(**{gate.ACTION_REGISTRY: changed})["draft-keyed-commit"]["ok"])

    def test_user_metadata_edits_require_the_confirmed_writer(self):
        manager = b"""
async fn edit_drafts() {
    live.edit_user_meta(|known, next| match SessionDraftEdit::Save {
        _ => object_version(existing)?,
    });
}
async fn update_meta() { live.edit_user_meta(change); }
async fn edit_user_meta() { self.edit_locked_meta(change); }
fn edit_locked_meta() {
    let mut authority = self.store.edit_metadata()?;
    let known = authority.confirmed(key);
    current.editing(&known);
    authority.save_live_meta_confirmed(next)?;
}
async fn ensure_started_with_permission() { live.edit_locked_meta(startup); }
async fn confirm_runtime() { self.edit_user_meta(confirmation); }
async fn metadata_summary() { store.confirmed_metadata(); }
async fn changes() { self.project_meta(&record).await; }
"""
        for writer in (b"authority.save_live_meta_confirmed(next)?;", b"shadow.store(next);"):
            with self.subTest(writer=writer):
                candidate = manager.replace(b"authority.save_live_meta_confirmed(next)?;", writer)
                report = self.audit(**{gate.SESSION_MANAGER: candidate})
                confirmed = writer.startswith(b"authority.")
                self.assertEqual(report["session-metadata"]["ok"], confirmed)
                self.assertEqual(report["draft-keyed-commit"]["ok"], confirmed)
        direct_runtime = manager.replace(b"self.edit_user_meta(confirmation);",
                                         b"self.meta.lock().await; self.commit_meta(confirmation);")
        self.assertFalse(self.audit(**{gate.SESSION_MANAGER: direct_runtime})["session-metadata"]["ok"])
        direct_startup = manager.replace(b"live.edit_locked_meta(startup);", b"live.commit_meta(startup);")
        self.assertFalse(self.audit(**{gate.SESSION_MANAGER: direct_startup})["session-metadata"]["ok"])
        uncoupled_read = manager.replace(b"authority.confirmed(key)", b"self.store.confirmed_metadata(key)")
        self.assertFalse(self.audit(**{gate.SESSION_MANAGER: uncoupled_read})["session-metadata"]["ok"])

    def audit(self, **edits):
        sources = {
            gate.ACTION_REGISTRY: b'''
"session.updateMeta";
"session.history" => (SessionHistoryQuery, (with_observation session_read), "snapshot", true);
"session.drafts.edit" => (SessionDraftsEdit, SessionDraftsArgs, edit_session_drafts, "", false => ());
''',
            "apps/daemon/src/router.rs": b"async fn edit_session_drafts() { state.sessions.edit_drafts(); }",
            "apps/daemon/src/router/views.rs": b"""
async fn session_read() {
    match query {
        SessionHistoryQuery::Window(window) => observed(history_snapshot(window), summary),
        SessionHistoryQuery::Layer(query) => state.sessions.read_history_layer(query).await,
    }
}
""",
            gate.SESSION_MANAGER: b"""
    async fn edit_drafts() {
        match SessionDraftEdit::Save { _ => object_version(existing)?; }
        live.commit_meta(&mut current, next)
    }
    async fn update_meta() {
        live.edit_user_meta(change)?;
    }
    async fn confirm_runtime() { self.edit_user_meta(confirmation); }
    async fn ensure_started_with_permission() { live.edit_locked_meta(startup); }
    async fn edit_user_meta() { self.edit_locked_meta(change); }
    fn edit_locked_meta() {
        let mut authority = self.store.edit_metadata()?;
        let known = authority.confirmed(key);
        current.editing(&known);
        authority.save_live_meta_confirmed(next)?;
    }
    async fn metadata_summary() {
        store.confirmed_metadata();
    }
    async fn changes() {
        self.project_meta(&record).await;
    }
""",
            gate.SESSION_STORE: self.metadata_store,
            gate.OBJECT_STORE: self.object_store,
            gate.LIVE_WIRE: b"""
async fn handle() {
    let delta: LiveDelta = source.next();
    stream.write_message(&delta).await?;
}
""",
            gate.WORKBENCH_STATE: b'client.act("session.drafts.edit");' * 3,
        }
        sources.update(edits)
        return gate.ownership_report(sources.get)

    def test_reintroducing_an_independent_catalog_query_regresses_ownership(self):
        root = Path(__file__).resolve().parents[1]

        def audit(**overrides):
            return gate.ownership_report(lambda path: overrides.get(path, (root / path).read_bytes()))

        before = audit()
        chain = "daemon-catalog-query"
        self.assertTrue(before[chain]["ok"], before[chain])
        mutations = (
            (gate.VIEWS_ROUTER, b"async fn session_pages(", b"async fn session_pages_legacy("),
            (gate.SESSION_MANAGER, b"cursor: changes.cursor,",
             b"cursor: read.encode(&changes.cursor),"),
            (gate.SESSION_STORE, b"read.changes(since, async |since|",
             b"legacy_change_page(since, async |since|"),
            (gate.SESSION_STORE, b"self.read_catalog(None, |_, rows|",
             b"self.legacy_catalog(None, |_, rows|"),
            (gate.SESSION_STORE, b"self.read_catalog(workspace, |cache, rows|",
             b"self.legacy_catalog(workspace, |cache, rows|"),
            (gate.OBJECT_STORE, b"match (source.filter(|_| !view.indexed), query_key)",
             b"if view.indexed { source.confirmed_read(|_| read()).await; }\n"
             b"            match (source.filter(|_| !view.indexed), query_key)"),
            (gate.OBJECT_STORE, b"catalog_revision: Some(self.revision),",
             b"catalog_revision: Some(0),"),
            (gate.SESSION_MANAGER, b".metadata_page(&scope, cursor.as_ref(), limit, live)",
             b".activity_metadata(&scope, cursor.as_ref(), limit, live)"),
            (gate.SESSION_STORE, b"cache.check_scope(workspace)?;",
             b"legacy_page_admission(cache, workspace)?;"),
            (gate.SESSION_MANAGER, b"scope.activity_page(selected, cursor.as_ref(), limit)?",
             b"scope.page(selected, limit, None, position)"),
            (gate.SESSION_MANAGER, b"read.page(request, include_archived, rows, next_cursor)",
             b"let cached = request.if_none_match.is_some();\n"
             b"        read.page(request, include_archived, rows, next_cursor)"),
            (gate.WORKSPACE_REGISTRY, b".observe_summary(ReconcileSnapshot::Cached)",
             b".snapshot(\"directory.workspace-rows\", legacy_summary)"),
            (gate.WORKSPACE_REGISTRY, b"summary\n            .directory",
             b"self.projection.snapshot(\"directory.workspace-rows\", legacy_rows).await?"),
            (gate.WORKSPACE_REGISTRY, b"let mut snapshot = Snapshot::default();",
             b"let mut snapshot = Snapshot::indexed(Some(0));"),
            (gate.WORKSPACE_REGISTRY, b"for workspace in &summary.workspaces",
             b"for workspace in self.load_legacy_workspace_rows()"),
        )
        for path, current, legacy in mutations:
            with self.subTest(path=path, current=current):
                source = (root / path).read_bytes()
                self.assertIn(current, source)
                after = audit(**{path: source.replace(current, legacy, 1)})
                self.assertIn(f"{chain}: closed ownership chain regressed", gate.ownership_regressions(before, after))

    def test_reintroducing_independent_workbench_source_checks_regresses_ownership(self):
        root = Path(__file__).resolve().parents[1]
        before = gate.ownership_report(lambda path: (root / path).read_bytes())
        chain = "workbench-source-lifecycle"
        self.assertTrue(before[chain]["ok"], before[chain])
        mutations = (
            (gate.WORKBENCH_SCOPE_CACHE, b"owner?.() === bound && ", b""),
            (gate.WORKBENCH_SCOPE_CACHE, b'const sameSource = scopeReadFence(cache, "", undefined, query.source);',
             b'const generation = cache.queryEpochs?.get("");\n'
             b'    const sameSource = () => cache.queryEpochs?.get("") === generation;'),
            (gate.WORKBENCH_SCOPE_CACHE, b"scopeLifetimeFence(cache, query.prefix, query.source)",
             b"() => scopeQueryEpoch(cache, query.prefix) === queuedEpoch"),
            (gate.WORKBENCH_SCOPE_CACHE, b"return sameSource() && currentAttempt() ? confirmed : null;",
             b"return confirmed;"),
            (gate.WORKBENCH_CLIENT,
             b"    if (!current()) throw new ConnectionOutcomeUnknownError(this.lastClose);",
             b""),
            (gate.WORKBENCH_STATE, b"await asked(set, inventory.refresh)",
             b'await asked(set, () => client.readScope<AgentInfo[]>("agents"))'),
            (gate.WORKBENCH_STATE, b"const ownsReceipt = historySource(get, client, sessionId,",
             b'const ownsReceipt = scopeReadFence(sourceScopeCache(client), "", instance,'),
            (gate.WORKBENCH_CLIENT, b"if (this.endpoint !== next) link.close();", b"link.close();"),
            (gate.WORKBENCH_CLIENT, b"ownsStream() && sourceCurrent()", b"ownsStream()"),
            (gate.WORKBENCH_CLIENT,
             b"scopeLifetimeFence(subscription.historyCache, prefix, subscription.owned)",
             b"scopeReadFence(subscription.historyCache, prefix, this.identity?.daemonInstanceId)"),
            (gate.WORKBENCH_SCOPE_CACHE, b"if (current()) return stop;\n  stop();", b"return stop;"),
            (gate.WORKBENCH_CLIENT, b"retainScopeObservation(subscription.owned, () => observeViews(this))",
             b"observeViews(this)"),
            (gate.WORKBENCH_DIRECTORY, b"retainScopeObservation(() => row.watch === followed, observed.subscribe)",
             b"observed.subscribe()"),
            (gate.WORKBENCH_DIRECTORY, b"private stop(row: SourceRow): Client | undefined {",
             b"private stop(row: SourceRow): Client | undefined {\n"
             b"    if (row.cache) invalidateScopeReads(row.cache, directoryPageQuery);"),
            (gate.WORKBENCH_CLIENT, b"() => subscription.owned() ? this.epoch ?? false : false",
             b"() => subscription.owned() ? this.connectionEpoch : false"),
            (gate.WORKBENCH_CLIENT, b"if (!current() || entry.view.version !== version)",
             b"if (entry.view.version !== version)"),
            (gate.WORKBENCH_CLIENT, b"const needsRead = () => subscription.owned() &&",
             b"const needsRead = () => this.subscriptions.get(subscription.query.sessionId) === subscription &&"),
            (gate.WORKBENCH_CLIENT, b' && !subscription.streams?.current();', b';'),
            (gate.WORKBENCH_CLIENT, b"|| subscription.pendingRead", b"|| subscription.recovering"),
            (gate.WORKBENCH_CLIENT, b"if (accessDenied(result.error))",
             b"if ((result.error as { status?: number }).status === 401)"),
            (gate.WORKBENCH_STATE, b'const failure = connection === "closed" ? client.failure : null;',
             b'set({ connection });\n      const failure = connection === "closed" ? client.failure : null;'),
            (gate.WORKBENCH_STATE, b"if (failure && accessDenied(failure)) revoke(patch);",
             b"if (failure && accessDenied(failure)) set(patch);"),
            (gate.WORKBENCH_CLIENT, b'this.discardLogicalPeer("client closed", 1000);',
             b'this.takeCarrier(); this.discardLogicalPeer("client closed", 1000);'),
            (gate.WORKBENCH_CLIENT, b"    this.clearHeartbeat();\n    const releaseCarrier = this.takeCarrier();",
             b"    const releaseCarrier = this.takeCarrier();"),
            (gate.WORKBENCH_CLIENT, b"this.reconnect.schedule(delay);",
             b"this.retryTimer = setTimeout(() => this.connect(), delay);"),
            (gate.WORKBENCH_CLIENT, b"this.rtcRetry.schedule();",
             b"this.rtcRetryTimer = setTimeout(() => this.retryRtc(), delay);"),
            (gate.WORKBENCH_CLIENT, b"this.authorizationRenewal.schedule(delay);",
             b"this.authorizationTimer = setTimeout(() => this.renewAuthorization(), delay);"),
            (gate.WORKBENCH_CLIENT, b"this.beginRouteAdmission(new Error(",
             b"this.beginUntrackedRenewal(new Error("),
            (gate.WORKBENCH_CONNECTIONS, b"waitForReady(client,",
             b"legacyMachineReady(client,"),
            (gate.WORKBENCH_DIRECTORY, b"const live = beginScopeRead(",
             b"const live = legacyRepairFence("),
            (gate.WORKBENCH_DIRECTORY, b"client.identity?.daemonInstanceId, current);",
             b"client.identity?.daemonInstanceId, () => this.canPublish(row));"),
            (gate.WORKBENCH_DIRECTORY, b"withDeadline(signal => this.connections.targets(signal)",
             b"withDeadline(() => this.connections.targets()"),
            (gate.WORKBENCH_DIRECTORY, b"      row.updatedAt = new Date().toISOString();",
             b"      if (initial) invalidateScopeReads(cache, directoryPageQuery);\n"
             b"      row.updatedAt = new Date().toISOString();"),
        )
        for path, current, legacy in mutations:
            with self.subTest(path=path, current=current):
                source = (root / path).read_bytes()
                self.assertIn(current, source)
                after = gate.ownership_report(lambda name:
                    source.replace(current, legacy, 1) if name == path else (root / name).read_bytes())
                self.assertIn(f"{chain}: closed ownership chain regressed", gate.ownership_regressions(before, after))

    def test_workbench_deletion_cannot_close_the_daemon_commit(self):
        report = self.audit(**{gate.SESSION_STORE: b"fn save_meta() { other.insert(); }"})
        self.assertTrue(report["workbench-cache"]["ok"])
        self.assertFalse(report["session-metadata"]["ok"])
        self.assertIn("independent directory", "\n".join(report["session-metadata"]["findings"]))

    def test_ownership_migration_can_hold_the_line_count(self):
        measured = {name: BUDGET["metrics"][name]["ceiling"] for name in gate.METRICS}
        before = self.audit(**{gate.SESSION_STORE: b""})
        after = self.audit()
        self.assertFalse(before["session-metadata"]["ok"])
        self.assertTrue(all(after[chain]["ok"] for chain in (
            "session-metadata", "draft-keyed-commit", "round-timeline", "workbench-cache",
        )))
        self.assertEqual(gate.ownership_regressions(before, after), [])
        self.assertTrue(all(row["ok"] for row in gate.evaluate(BUDGET, measured, "check")))
        measured["lines.daemon-state"] += 1
        self.assertTrue(any(not row["ok"] for row in gate.evaluate(BUDGET, measured, "check")))

    def test_metadata_writer_routes_directory_and_live_views_through_shared_commit(self):
        legacy_store = (
            self.metadata_store.replace(b"Ok(candidate)", b"Ok(())")
            .replace(b"|confirmed|", b"|_|")
            .replace(b"install_additional(confirmed);", b"install_additional();")
        )
        for store in (self.metadata_store, legacy_store):
            self.assertTrue(self.audit(**{gate.SESSION_STORE: store})["session-metadata"]["ok"])

    def test_typed_metadata_wiring_preserves_both_confirmed_consumers(self):
        store = b"""
fn save_meta() {
    self.commit_metadata(meta.clone(), None, None, None, |_| {})
}
fn save_live_meta_confirmed() {
    self.store.commit_metadata(meta, None, Some(source), Some(&mut self.catalog), install_live)
}
fn commit_metadata() {
    let summary = &self.summary_source;
    let sources = [summary, additional_source.unwrap_or(summary)];
    let sources = &sources[..1 + usize::from(additional_source.is_some())];
    Projection::commit_confirmed_many(
        sources,
        || {
            save_private_confirmed()?;
            Ok(candidate)
        },
        |confirmed| {
            cache.install_confirmed(
                path,
                confirmed.clone(),
                sources,
            );
            install_additional(confirmed);
        },
    )
}
fn apply_home() {
    install_confirmed();
}
"""
        variants = (
            (store, True),
            (store.replace(b"Some(source)", b"None"), False),
            (store.replace(b"Some(&mut self.catalog)", b"None"), False),
            (store.replace(b"additional_source.unwrap_or(summary)", b"summary"), False),
            (store.replace(b"save_private_confirmed", b"save_without_confirmation"), False),
            (store.replace(b"                sources,", b"                &[],"), False),
            (store.replace(b"install_additional(confirmed);", b"install_additional(draft);"), False),
            (store.replace(b"    self.store.commit_metadata(meta,",
                           b"    self.summary_source.invalidate();\n    self.store.commit_metadata(meta,"), False),
        )
        for candidate, expected in variants:
            with self.subTest(candidate=candidate):
                self.assertEqual(self.audit(**{gate.SESSION_STORE: candidate})["session-metadata"]["ok"], expected)

    def test_metadata_summary_can_delegate_to_the_confirmed_selector(self):
        manager = b"""
async fn update_meta() {
    live.edit_user_meta(change)?;
}
async fn confirm_runtime() { self.edit_user_meta(confirmation); }
async fn ensure_started_with_permission() { live.edit_locked_meta(startup); }
async fn edit_user_meta() { self.edit_locked_meta(change); }
fn edit_locked_meta() {
    let mut authority = self.store.edit_metadata()?;
    let known = authority.confirmed(key);
    current.editing(&known);
    authority.save_live_meta_confirmed(next)?;
}
async fn metadata_summary() {
    let (live, meta) = self.session_metadata(session_id).await?;
    Ok(self.project_summary(&meta, live.as_deref()).await)
}
async fn session_metadata() {
    let owner = bound.or(loaded.as_ref().map(|(_, key)| key));
    if let Some(key) = owner {
        self.require_bound_workspace(key)?;
    }
    self.store.confirmed_metadata(&key)
}
async fn changes() {
    self.project_meta(&record).await;
}
"""
        for candidate, expected in (
            (manager, True),
            (manager.replace(b"confirmed_metadata", b"load_meta"), False),
            (manager.replace(b"self.session_metadata(session_id)", b"live.meta.lock()"), False),
            (manager.replace(b"project_summary(&meta", b"project_summary(&unconfirmed"), False),
            (manager.replace(b"if let Some(key) = owner", b"if let Some(key) = bound"), False),
        ):
            with self.subTest(expected=expected, candidate=candidate):
                self.assertEqual(
                    self.audit(**{gate.SESSION_MANAGER: candidate})["session-metadata"]["ok"],
                    expected,
                )

    def test_metadata_install_requires_the_shared_commit_callback_and_confirmed_value(self):
        install = b"                install_additional(confirmed);\n"
        without_install = self.metadata_store.replace(install, b"")
        save = b"                save_private_confirmed"
        for store in (
            without_install.replace(
                save, b"                install_additional(candidate.clone());\n" + save,
            ),
            without_install.replace(
                b"        )\n    }", b"        );\n        install_additional(other);\n    }",
            ),
            self.metadata_store.replace(b"install_additional(confirmed);", b"install_additional(candidate);"),
            self.metadata_store.replace(install, install * 2),
        ):
            with self.subTest(store=store):
                report = self.audit(**{gate.SESSION_STORE: store})["session-metadata"]
                self.assertFalse(report["ok"])
                self.assertIn("independent directory", "\n".join(report["findings"]))

    def test_metadata_delegation_cannot_hide_an_independent_publisher(self):
        store = self.metadata_store
        reintroduced = b"self.summary_source.invalidate();"
        entry, checked = store.split(b"fn save_meta_checked_with_sources()")
        for alternate in (
            entry.replace(b"    self.save_meta_checked", b"    " + reintroduced + b"\n    self.save_meta_checked")
                + b"fn save_meta_checked_with_sources()" + checked,
            store.replace(b"self.sync_objects.commit_confirmed_many", reintroduced),
            store.replace(b"    self.sync_objects.commit_confirmed_many", b"    " + reintroduced
                          + b"\n    self.sync_objects.commit_confirmed_many"),
        ):
            with self.subTest(alternate=alternate):
                self.assertFalse(self.audit(**{gate.SESSION_STORE: alternate})["session-metadata"]["ok"])

    def test_reintroduced_directory_publisher_fails_review(self):
        store = self.metadata_store.replace(
            b"        )\n    }",
            b"        );\n        self.summary_source.invalidate();\n    }",
        )
        after = self.audit(**{gate.SESSION_STORE: store})
        self.assertFalse(after["session-metadata"]["ok"])
        self.assertEqual(gate.ownership_regressions(self.audit(), after),
                         ["session-metadata: closed ownership chain regressed"])

    def test_publishing_before_persisting_does_not_own_writes(self):
        report = self.audit(**{gate.OBJECT_STORE: b"""
fn commit_confirmed() {
    self.commit_confirmed_many(&[source], persist, install_confirmed);
}
fn commit_confirmed_many() {
    self.install_confirmed(draft);
    self.invalidate();
    persist()?;
}
"""})
        self.assertFalse(report["session-metadata"]["ok"])

    def test_old_history_scope_cannot_survive_shared_reader_migration(self):
        registry = b"""
"session.read" => (HistoryQuery, former_reader, "view", true);
"session.history" => (SessionHistoryQuery, (with_observation session_read), "snapshot", true);
"session.rounds" => (HistoryQuery, previous_reader, "page", true);
"""
        self.assertFalse(self.audit(**{gate.ACTION_REGISTRY: registry})["round-timeline"]["ok"])

    def test_full_session_event_cannot_be_sent_on_the_delta_wire(self):
        report = self.audit(**{gate.LIVE_WIRE: b"""
async fn handle() {
    let delta: LiveDelta = source.next();
    stream.write_message(update.as_ref()).await?;
}
"""})
        self.assertFalse(report["round-timeline"]["ok"])

    def test_unratcheted_headroom_is_reported(self):
        measured = {name: BUDGET["metrics"][name]["ceiling"] for name in gate.METRICS}
        self.assertEqual(gate.unratcheted(BUDGET, measured), [])
        measured["lines.cli-front"] -= 1
        self.assertEqual(gate.unratcheted(BUDGET, measured), ["lines.cli-front"])


if __name__ == "__main__":
    unittest.main()
