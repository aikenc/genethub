#!/usr/bin/env python3
"""Check sync contracts and report normalized source size.

check      enforce structural and published contracts
measure    report metrics for an immutable tree or the index
complete   also enforce final milestone limits and run the published CLI schema test
"""
import argparse
import fnmatch
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BUDGET_PATH = "docs/proposals/sync-simplicity-budget.json"
BUDGET = ROOT / BUDGET_PATH
GUIDE = "docs/sync-framework-guide.md"

_spec = importlib.util.spec_from_file_location("sync_kernel_ledger", Path(__file__).with_name("sync-kernel-ledger.py"))
ledger = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ledger)

ADOPTED = "00e1c613847caf52b69e7fb059682d2f8688a6bd"
# Measured at ADOPTED with `measure`. Kept in code so the budget file cannot
# raise its own starting point; `--verify-adopted` re-measures the commit.
ADOPTED_VALUES = {
    "lines.product": 195708, "lines.all": 200617, "lines.generated": 2429,
    "lines.cli-front": 10890, "lines.protocol": 7222, "lines.daemon-sync": 4988,
    "lines.daemon-state": 29138, "lines.workbench-state": 17832,
    "protocol.requestNames": 116, "protocol.replyVariants": 63, "protocol.callNames": 84,
    "cli.replyMatches": 133, "cli.requestConstructions": 92, "registry.handwrittenTables": 2,
    "registry.scopeDispatchArms": 9, "workbench.scopeWrappers": 9, "workbench.stateTimers": 1,
}
MAIN = ledger.MAIN
# Size limits apply to completed milestones (re-anchored to Open main 045b7823:
# 196,232 - 18,506 = 177,726 product / 182,635 all, preserving .genethub on-disk
# session compatibility, centralized view/cursor carrier, and full CLI schema).
MILESTONE_LIMITS = {
    "lines.product": 177726, "lines.all": 182635, "lines.generated": 8000,
    "lines.cli-front": 6650, "lines.protocol": 6061, "lines.daemon-sync": 4520,
    "lines.daemon-state": 25204, "lines.workbench-state": 12500,
}
ZERO_TARGETS = {
    "registry.handwrittenTables", "registry.scopeDispatchArms", "cli.requestConstructions",
    "cli.replyMatches", "workbench.scopeWrappers", "workbench.stateTimers",
    # Proposal depth (landing §9.4): every action is registered, so no hand-written
    # Request/Reply enum remains, the Workbench never builds a Request literal, and
    # paging cursors have one implementation inside the sync framework.
    "protocol.requestNames", "protocol.replyVariants", "workbench.requestLiterals",
    "daemon.cursorCodecs",
    # State model (v9 §3.1, landing §9.7): no special directory/timeline path,
    # no per-scope sync handler, and the Workbench client has one data API.
    "arch.forbiddenSymbols", "arch.forbiddenFiles", "arch.clientDataMethods",
    # Daemon state modules may not fan out state through their own broadcast
    # channels; changes reach consumers through the object store only.
    "daemon.stateBroadcasts",
}
STATE_BROADCAST = re.compile(r"\bbroadcast::(?:channel|Sender|Receiver)\b")
# Metrics added after ADOPTED start from this commit; `--verify-adopted`
# re-measures it the same way.
DEPTH_BASELINE = "690a87b03ec3d120397b9261e9ddbffbb70a2579"
DEPTH_VALUES = {"protocol.entryPoints": 106, "workbench.requestLiterals": 81, "daemon.cursorCodecs": 5}
ARCH_BASELINE = "f144246416d457392cc3482a55b7a52a3dd1459f"
ARCH_VALUES = {"arch.forbiddenSymbols": 96, "arch.forbiddenFiles": 5, "arch.clientDataMethods": 15}
FOCUS_BASELINE = "e49c816fd0caee76740cea95ed88a1cfcb4c65d7"
FOCUS_VALUES = {"daemon.stateBroadcasts": 11}
# Architecture manifest. Names of the special paths v9 §3.1 removes; any
# whole-word occurrence in product code counts. Renaming them to dodge the list
# is a review rejection, see docs/sync-framework-guide.md §8.
FORBIDDEN_SYMBOLS = (
    # session directory beside the generic sync path
    "handle_directory", "handle_workspace_view", "catalog_sync", "CatalogPublication",
    "DirectoryObjects", "catalog_wake", "refresh_catalog", "CatalogScan",
    "followCatalog", "refreshCatalog", "directoryBatchFromSync", "DirectoryBatch",
    # timeline as snapshot + sequenced event replay instead of round nodes + live deltas
    "SequencedEvent", "since_seq", "sinceSeq", "subscribe_window",
)
FORBIDDEN_WORDS = re.compile(r"\b(?:" + "|".join(FORBIDDEN_SYMBOLS) + r")\b")
# The published CLI keeps `--since-seq` (schema baseline d3ac1303) as a resume
# hint; its alias row is the one declaration allowed to carry the field name.
FORBIDDEN_ALLOWED = {
    "apps/daemon/src/cli_front/generic.rs": re.compile(r'\b(?:sinceSeq: \w+ = "--since-seq"|resumeHint: Count = "--since-seq" as sinceSeq)'),
}
FORBIDDEN_FILES = (
    "apps/daemon/src/session/catalog.rs",
    "packages/workbench/src/protocol/summary-directory.ts",
    "packages/workbench/src/protocol/summary-directory-cache.ts",
    "packages/workbench/src/protocol/session-pages.ts",
    "packages/workbench/src/protocol/sync-views.ts",
)
CLIENT_FILE = "packages/workbench/src/protocol/client.ts"
# Connection lifecycle plus the only four data entry points.
CLIENT_ALLOWED = {
    "constructor", "connect", "close", "onStateChange", "onRtcStateChange",
    "setDataChannelEnabled", "setRtcEnabled", "prepareDataChannel",
    "readScope", "watchScope", "act", "stream",
}
CLIENT_METHOD = re.compile(r"(?m)^  (?:async\s+)?([a-zA-Z]\w*)\s*(?:<[^>]*>)?\(")


def client_data_methods(text):
    start = text.find("export class Client {")
    if start < 0:
        return 0
    end = text.find("\n}\n", start)
    names = set(CLIENT_METHOD.findall(text[start:end if end > 0 else None]))
    return len(names - CLIENT_ALLOWED)
# The one place allowed to define cursor encoding and paging state.
CURSOR_FRAMEWORK = {
    "apps/daemon/src/dataplane/sync.rs", "apps/daemon/src/dataplane/sync_publication.rs",
}
CURSOR_DEF = re.compile(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+\w*cursor\w*\s*[<(]|\bstruct\s+\w*Cursor\b")
REQUEST_LITERAL = re.compile(r'\btype:\s*"([a-z][\w.]*)"')
METRICS = [
    "lines.product", "lines.all", "lines.generated", "lines.cli-front", "lines.protocol",
    "lines.daemon-sync", "lines.daemon-state", "lines.workbench-state",
    "protocol.callNames", "protocol.entryPoints",
    *sorted(ZERO_TARGETS),
]
FAMILY_METRICS = ["cli-front", "protocol", "daemon-sync", "daemon-state", "workbench-state"]

CLI_SCHEMA_BASELINE = "docs/proposals/cli-schema-baseline.json"
CLI_SCHEMA_SOURCE = "d3ac1303be4f1e5102ded8302047173769197d2d"
CLI_SCHEMA_DIGEST = "3ef041b380c1c7c0fb36032ec40778657c6d186dfbd8b5509afb059eb123ddbb"
CLI_SCHEMA_TEST = "cli_front::query::tests::published_cli_schemas_preserve_baseline"
RUST_TEST = re.compile(rb"(?m)^\s*#\[(?:[A-Za-z_][\w]*::)*test(?:\([^\n]*\))?\]")
TS_TEST = re.compile(rb"(?m)^\s*(?:it|test)(?:(?:\.each)?\s*\(|\.each\s*`)")
REPLACEMENT = re.compile(r"^Test-Replaced: (.+?) -> (.+)$", re.M)

REQUEST_ATTR = re.compile(r'#\[serde\(\s*rename\s*=\s*"([^"]+)"([^\]]*)\)\]')
VARIANT = re.compile(r"^    [A-Z][A-Za-z0-9]*\b", re.M)
SCOPE_ARM = re.compile(r'^\s+"[a-z][\w.-]*"(?:\s*\|\s*"[\w.-]+")*(?:\s+if\b.*)?\s*=>', re.M)
VIEWS_GUARD = re.compile(r"if\s+crate::session_views::view_scope\(&self\.name\)\.is_some\(\)\s*\{\s*return Err\(")
# Acceptance tooling measures the product; it is not product logic and would
# otherwise make this gate fail on itself.
GATE_TOOLING = {
    "scripts/sync-simplicity-gate.py", "scripts/sync-kernel-ledger.py",
    "scripts/ci-sync-contract.mjs", "scripts/sync-kernel-completion.mjs",
}
SYNC_ENTRIES = {
    "apps/daemon/src/dataplane/sync.rs", "apps/daemon/src/dataplane/sync_publication.rs",
    "apps/daemon/src/dataplane/workspace_views.rs",
}
HANDWRITTEN_TABLES = {
    "packages/proto/src/view-routes.json": None,
    "apps/daemon/src/cli_front/query.rs": re.compile(r"\bconst COMMAND_NAMES\b"),
}


def REQUEST_ATTR_NAMES(body):
    return [name for name, _ in REQUEST_ATTR.findall(body)]


def enum_body(source, name):
    start = source.find(f"pub enum {name} {{")
    if start < 0:
        return ""
    end = source.find("\n}", start)
    return source[start:end]


def protocol_names(rpc, views, call):
    body = enum_body(rpc, "Request")
    requests = {name: attrs for name, attrs in REQUEST_ATTR.findall(body)}
    routed = set()
    native = set()
    if views:
        table = json.loads(views)
        routed = set(table.get("reads", {})) | set(table.get("history", []))
        native = set(table.get("call", {}).get("nativeActions", []))
    guarded = bool(VIEWS_GUARD.search(call or ""))
    calls = [name for name, attrs in requests.items()
             if "skip_deserializing" not in attrs and not (guarded and name in routed)]
    return len(requests), len(set(calls) | native), len(VARIANT.findall(enum_body(rpc, "Reply")))


def count_structure(path, text, family, metrics):
    """Add the structural mirrors one production file contributes."""
    if family:
        metrics[f"lines.{family}"] += text.count("\n") + 1
    if family == "cli-front":
        metrics["cli.requestConstructions"] += text.count("Request::")
        metrics["cli.replyMatches"] += text.count("Reply::")
    if path.startswith("packages/workbench/src/"):
        metrics["workbench.scopeWrappers"] += len(re.findall(r'followSync\(\s*"', text))
        if family == "workbench-state":
            metrics["workbench.stateTimers"] += text.count("setInterval(")
    if path in SYNC_ENTRIES:
        metrics["registry.scopeDispatchArms"] += len(SCOPE_ARM.findall(text))
    if path.startswith("apps/daemon/src/") and path not in CURSOR_FRAMEWORK:
        metrics["daemon.cursorCodecs"] += len(CURSOR_DEF.findall(text))
    allowed = FORBIDDEN_ALLOWED.get(path)
    metrics["arch.forbiddenSymbols"] += len(FORBIDDEN_WORDS.findall(allowed.sub("", text) if allowed else text))
    if family == "daemon-state":
        metrics["daemon.stateBroadcasts"] += len(STATE_BROADCAST.findall(text))
    if path in FORBIDDEN_FILES:
        metrics["arch.forbiddenFiles"] += 1
    if path == CLIENT_FILE:
        metrics["arch.clientDataMethods"] += client_data_methods(text)


def request_literals(files, request_names):
    """Workbench sites still building the old `{type: <Request>, payload}` shape."""
    return sum(1 for path, text in files.items()
               if path.startswith("packages/workbench/src/")
               for name in REQUEST_LITERAL.findall(text) if name in request_names)


def measure(revision, families):
    metrics = dict.fromkeys(METRICS, 0)
    files = {}
    for path, content in ledger.blobs(revision):
        if b"\0" in content:
            continue
        root = path.split("/", 1)[0]
        group = ledger.source_group(path, content)
        if group == "generated" and root in ledger.PRODUCT_ROOTS:
            metrics["lines.generated"] += len(content.splitlines())
        if path in HANDWRITTEN_TABLES:
            marker = HANDWRITTEN_TABLES[path]
            if group != "generated" and (marker is None or marker.search(content.decode("utf-8", "replace"))):
                metrics["registry.handwrittenTables"] += 1
        lines = ledger.production_lines(path, content)
        if lines is None or path in GATE_TOOLING:
            continue
        metrics["lines.all"] += len(lines)
        if root not in ledger.PRODUCT_ROOTS:
            continue
        metrics["lines.product"] += len(lines)
        text = b"\n".join(lines).decode("utf-8", "replace")
        files[path] = text
        family = next((name for name in FAMILY_METRICS
                       if any(fnmatch.fnmatch(path, glob) for glob in families[name])), None)
        count_structure(path, text, family, metrics)
    rpc = files.get("packages/proto/src/rpc.rs", "")
    registry = (read_blob(revision, "packages/proto/bindings/sync-registry.json")
                or read_blob(revision, "packages/proto/src/view-routes.json"))
    requests, calls, replies = protocol_names(rpc, registry, files.get("packages/proto/src/call.rs", ""))
    metrics["protocol.requestNames"] = requests
    metrics["protocol.callNames"] = calls
    metrics["protocol.replyVariants"] = replies
    scopes = json.loads(registry).get("scopes", []) if registry else []
    metrics["protocol.entryPoints"] = len(scopes) + calls
    metrics["workbench.requestLiterals"] = request_literals(
        files, set(REQUEST_ATTR_NAMES(enum_body(rpc, "Request"))))
    return metrics


def read_blob_bytes(revision, path):
    result = subprocess.run(["git", "show", f"{revision}:{path}"], capture_output=True, cwd=ROOT)
    return result.stdout if result.returncode == 0 else None


def read_blob(revision, path):
    blob = read_blob_bytes(revision, path)
    return blob.decode() if blob is not None else None


def verify_schema_baseline(raw):
    if raw is None:
        return "CLI schema baseline is missing"
    try:
        baseline = json.loads(raw)
        envelope = {"schema": "genet.cli/v1", "type": "schema",
                    "data": {"commands": baseline["commands"]}}
        stdout = json.dumps(envelope, ensure_ascii=False, sort_keys=True,
                            separators=(",", ":")) + "\n"
        digest = hashlib.sha256(stdout.encode()).hexdigest()
        if (baseline.get("source") != CLI_SCHEMA_SOURCE or
                baseline.get("stdoutSha256") != CLI_SCHEMA_DIGEST or digest != CLI_SCHEMA_DIGEST):
            return "CLI schema baseline differs from the recorded d3ac1303 stdout"
    except (TypeError, KeyError, ValueError):
        return "invalid CLI schema baseline"
    return None


def test_counts(files):
    counts = {"Rust": 0, "TypeScript": 0}
    for name, body in files:
        if name.startswith("testing/deprecated/"):
            continue
        path = Path(name)
        if {"fixture", "fixtures", "testdata"}.intersection(path.parts[:-1]):
            continue
        if path.suffix == ".rs":
            counts["Rust"] += len(RUST_TEST.findall(body))
        elif path.suffix in {".ts", ".tsx", ".mts", ".cts"}:
            counts["TypeScript"] += len(TS_TEST.findall(body))
    return counts


def test_reductions(before, after, message):
    replacements = [(old.strip(), new.strip()) for old, new in REPLACEMENT.findall(message)]
    if any(old and new and old != new for old, new in replacements):
        return []
    return [f"{language} test count {previous} -> {after[language]}; add Test-Replaced: <old test> -> <new test>"
            for language, previous in before.items() if after[language] < previous]


def test_retention(revision, parents, message):
    counts = test_counts(ledger.blobs(revision))
    errors = [error for parent in parents
              for error in test_reductions(test_counts(ledger.blobs(parent)), counts, message)]
    return {"ok": not errors, "counts": counts, "findings": errors}


def schema_guard(revision, run):
    error = verify_schema_baseline(read_blob(revision, CLI_SCHEMA_BASELINE))
    if error:
        return {"ok": False, "findings": [error]}
    if not run:
        return {"ok": None, "findings": [], "reason": "runtime schema comparison runs in Rust CI and at complete"}
    head = resolve("HEAD")
    changes = ledger.git("status", "--porcelain", "--", "*.rs", "Cargo.toml", "Cargo.lock", CLI_SCHEMA_BASELINE)
    if revision != head or changes:
        return {"ok": False, "findings": ["CLI schema comparison requires the exact checked-out candidate"]}
    try:
        result = subprocess.run(
            ["cargo", "test", "-p", "genet-daemon", "--lib", CLI_SCHEMA_TEST, "--", "--exact"],
            capture_output=True, text=True, timeout=180, cwd=ROOT,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"ok": False, "findings": [f"could not run CLI schema regression: {error}"]}
    ok = result.returncode == 0 and "1 passed; 0 failed" in result.stdout
    return {"ok": ok, "findings": [] if ok else [(result.stdout + result.stderr)[-2400:]]}


def validate_budget(budget):
    errors = []
    if budget.get("schema") != "genehub.sync-simplicity-budget.v2":
        errors.append("budget schema mismatch")
    if budget.get("baseline") != {"adopted": ADOPTED, "main": MAIN}:
        errors.append("budget baselines must match the adopted and current main commits")
    if set(budget.get("families", {})) != set(FAMILY_METRICS):
        errors.append(f"budget families must be exactly {FAMILY_METRICS}")
    limits = budget.get("milestoneLimits", {})
    if set(limits) != set(MILESTONE_LIMITS):
        errors.append("missing or unexpected milestone metrics")
    for name, maximum in MILESTONE_LIMITS.items():
        value = limits.get(name)
        if type(value) is not int or not 0 <= value <= maximum:
            errors.append(f"{name}: milestone limit must be between 0 and {maximum}")
    return errors


def evaluate(budget, measured, milestone):
    limits = dict.fromkeys(ZERO_TARGETS, 0)
    limits["lines.generated"] = budget["milestoneLimits"]["lines.generated"]
    if milestone:
        limits.update(budget["milestoneLimits"])
    return [
        {"metric": name, "value": value, "limit": limits.get(name),
         "ok": name not in limits or value <= limits[name]}
        for name, value in measured.items()
    ]


ACTION_REGISTRY = "packages/proto/src/registry.rs"
SESSION_MANAGER = "apps/daemon/src/session/manager.rs"
WORKBENCH_STATE = "packages/workbench/src/session/store.ts"


def production_source(read, path):
    lines = ledger.production_lines(path, read(path) or b"") or []
    return re.sub(r"(?m)^\s*//[^\n]*", "", b"\n".join(lines).decode("utf-8", "replace"))


def has_word(source, *names):
    return any(re.search(rf"\b{re.escape(name)}\b", source) for name in names)


def registered_entries(source):
    return set(re.findall(r'(?m)^\s*"([\w.]+)"\s*=>', source))


def ownership_report(read):
    """Flag retired parallel paths. Runtime contracts verify commit and retry behavior."""
    entries = registered_entries(production_source(read, ACTION_REGISTRY))
    workbench = production_source(read, WORKBENCH_STATE)
    live = production_source(read, "apps/daemon/src/dataplane/live.rs")
    checks = {
        "round-timeline": [
            (not entries.intersection({"session.read", "session.inspect", "session.narrative",
                                       "session.rounds", "session.context"}),
             "CLI history aliases must not register parallel wire readers"),
            (not re.search(r"\bwrite_message\(update\.as_ref\(", live),
             "the live wire must not send raw adapter updates"),
        ],
        "draft-keyed-commit": [
            ("session.drafts.replace" not in entries and '"session.drafts.replace"' not in workbench,
             "draft edits must not restore whole-scope replacement"),
        ],
        "workbench-cache": [
            (not has_word(workbench, "adoptCatalog", "sessionObservations", "readAndApplyTrunks"),
             "workbench state must not restore a directory or durable history replica"),
        ],
    }
    return {
        chain: {"ok": all(passed for passed, _ in rules),
                "findings": [message for passed, message in rules if not passed]}
        for chain, rules in checks.items()
    }


def final_phase_exits(read):
    def source(path):
        return production_source(read, path)

    entries = registered_entries(source(ACTION_REGISTRY))
    workbench = source(WORKBENCH_STATE)
    manager = source(SESSION_MANAGER)
    views = source("apps/daemon/src/router/views.rs")
    sync = source("apps/daemon/src/dataplane/sync.rs")
    client = source(CLIENT_FILE)
    provider = source("packages/proto/src/provider_control.rs")
    directory = source("packages/workbench/src/workspace/directory.ts")
    return {
        "draft-keyed-commit": (
            "session.drafts.edit" in entries and "session.drafts.replace" not in entries
            and '"session.drafts.replace"' not in workbench
        ),
        "history-expansion": (
            "round.trunk.list" in entries and "round.latest" not in entries
            and not has_word(manager + views, "history_snapshot", "expanded_round", "expand_last_round")
        ),
        "history-page-install": not has_word(client + workbench, "openLive", "readTimeline",
                                             "fillGap", "confirmNarrative", "mergeRoundLayer"),
        "session-summary-install": "session.summary" in entries and not has_word(workbench, "sessionReceipts"),
        "directory-publication": not has_word(manager + sync + directory, "summary_selection", "currentPages"),
        "generic-sync": not has_word(sync, "SessionPageScope", "SessionPageAnchor", "SessionHistoryQuery",
                                    "CatalogSessionRow", "WorkspaceInfo", "ViewMode"),
        "honest-reads": (
            "preview.feedback" not in entries
            and not re.search(r"(?m)^\s*Get\s*\{", provider)
        ),
    }


def resolve(revision):
    """A commit, or INDEX for the staged tree so a candidate can be checked before commit."""
    if revision == "INDEX":
        return ledger.git("write-tree").decode().strip()
    return ledger.git("rev-parse", "--verify", revision + "^{commit}").decode().strip()


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=["check", "complete", "measure"])
    parser.add_argument("--rev", default="HEAD", help="commit to measure, or INDEX for the staged tree")
    parser.add_argument("--message-file", help="commit message for --rev INDEX (Test-Replaced)")
    parser.add_argument("--milestone", action="store_true", help="also enforce the local milestone size and architecture limits")
    parser.add_argument("--verify-adopted", action="store_true",
                        help="also re-measure the adopted commit and compare with ADOPTED_VALUES")
    args = parser.parse_args(argv)
    os.chdir(ROOT)
    revision = resolve(args.rev)
    raw_budget = BUDGET.read_text() if args.mode == "measure" else read_blob(revision, BUDGET_PATH)
    if raw_budget is None:
        parser.error(f"budget missing from {args.rev}: {BUDGET_PATH}")
    budget = json.loads(raw_budget)
    measured = measure(revision, budget["families"])
    if args.mode == "measure":
        print(json.dumps({"revision": revision, "metrics": measured}, indent=2))
        return 0
    errors = validate_budget(budget)
    if errors:
        print(json.dumps({"ok": False, "revision": revision, "budgetErrors": errors}, indent=2))
        return 2

    staged = args.rev == "INDEX"
    if staged:
        parents = [resolve("HEAD")]
        merge_head = Path(ledger.git("rev-parse", "--git-path", "MERGE_HEAD").decode().strip())
        if merge_head.is_file():
            parents.extend(merge_head.read_text().split())
    else:
        parents = ledger.git("show", "-s", "--format=%P", revision).decode().split()
    for parent in parents:
        if raw := read_blob(parent, BUDGET_PATH):
            if budget["families"] != json.loads(raw)["families"]:
                errors.append(f"measured family coverage changed from {parent}")

    if args.verify_adopted:
        for anchor, expected in (
            (ADOPTED, ADOPTED_VALUES),
            (DEPTH_BASELINE, DEPTH_VALUES),
            (ARCH_BASELINE, ARCH_VALUES),
            (FOCUS_BASELINE, FOCUS_VALUES),
        ):
            actual = measure(anchor, budget["families"])
            errors.extend(
                f"{anchor}: {name} recorded {value}, measured {actual[name]}"
                for name, value in expected.items() if actual[name] != value
            )

    closing = args.mode == "complete"
    milestone = closing or args.milestone
    rows = evaluate(budget, measured, milestone)
    failed = [row for row in rows if not row["ok"]]
    message = (Path(args.message_file).read_text() if args.message_file else "") if staged \
        else ledger.git("show", "-s", "--format=%B", revision).decode()
    read = lambda path: read_blob_bytes(revision, path)
    ownership = ownership_report(read)
    exits = final_phase_exits(read)
    final_phase = {"ok": all(exits.values()), "exits": exits}
    test_guard = test_retention(revision, parents, message)
    schema = schema_guard(revision, run=closing and final_phase["ok"] and not failed and not errors)
    safeguards = {"cliSchema": schema, "testRetention": test_guard}
    protected = all(row["ok"] is not False for row in safeguards.values())
    if closing:
        protected = all(row["ok"] is True for row in safeguards.values())
    report = {
        "mode": args.mode, "revision": revision, "main": MAIN,
        "ok": not errors and not failed and protected and all(row["ok"] for row in ownership.values())
              and (not milestone or final_phase["ok"]),
        "ownership": ownership, "finalPhase": final_phase, "safeguards": safeguards,
        "budgetErrors": errors, "failed": [row["metric"] for row in failed], "guide": GUIDE, "metrics": rows,
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    for row in failed:
        print(f"{row['metric']}: {row['value']} > {row['limit']}; see {GUIDE}", file=sys.stderr)
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
