#!/usr/bin/env python3
"""Simplicity gate for the sync kernel: measured budgets that only ratchet down.

check     fail when any metric at the target revision exceeds its ceiling (CI)
complete  fail unless every metric reached its completion target (closeout)
measure   print the metrics of one revision
ratchet   lower ceilings in the budget file to what the revision achieved

How to reduce a metric is described in docs/sync-framework-guide.md.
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

# The scope of this gate is fixed here, not in the editable budget file:
# removing a metric, raising a ceiling above the adopted commit or softening
# a completion target below these floors fails the gate itself.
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
# Generated output may grow while handwritten mirrors are replaced by it, but
# only up to a fixed cap; it counts against nothing else.
GROWTH_ALLOWED = {"lines.generated": 8000}
# The whole-product reduction and the phase-specific module budgets gate final
# acceptance. Earlier family targets remain optimization measurements.
FINAL_REDUCTION_VS_MAIN = {"lines.product": 15000, "lines.all": 15000}
OPTIMIZATION_METRICS = {"lines.cli-front", "lines.protocol",
                        "lines.daemon-sync", "lines.daemon-state", "lines.workbench-state"}
# Targets only move down, except in the one commit that adopts a revision
# registered here with the Human decision that approved it. Adding a revision
# is a code change of this gate and goes through review like any other.
TARGET_REVISIONS = {
    "20261124-inventory": {
        "approvedBy": "u_08017e3c2d254f7db08bfb614134c0a0",
        "evidence": "docs/proposals/sync-simplicity-inventory.md",
        "parent": "01b6b55a26cfd6a5a3d86074d5cb00d19bc57131",
        "targets": {
            "lines.product": 188475, "lines.all": 193384,
            "lines.cli-front": 7550, "lines.protocol": 7110,
            "lines.daemon-sync": 4663, "lines.daemon-state": 28841,
            "lines.workbench-state": 16912,
        },
    },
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


def baseline_values():
    return {**ADOPTED_VALUES, **DEPTH_VALUES, **ARCH_VALUES, **FOCUS_VALUES}


def validate_budget(budget, adopted_measured=None):
    adopted_measured = baseline_values() if adopted_measured is None else adopted_measured
    errors = []
    if budget.get("schema") != "genehub.sync-simplicity-budget.v1":
        errors.append("budget schema mismatch")
    if budget.get("baseline", {}).get("adopted") != ADOPTED or budget.get("baseline", {}).get("main") != MAIN:
        errors.append("budget baselines must stay pinned to the adopted and main commits")
    if set(budget.get("families", {})) != set(FAMILY_METRICS):
        errors.append(f"budget families must be exactly {FAMILY_METRICS}")
    revision = budget.get("targetRevision")
    if revision is not None and revision not in TARGET_REVISIONS:
        errors.append(f"targetRevision {revision!r} is not registered in TARGET_REVISIONS")
    if budget.get("exceptions"):
        errors.append("exceptions are not allowed; fix the code or lower the scope in the proposal")
    metrics = budget.get("metrics", {})
    if set(metrics) != set(METRICS):
        errors.append(f"budget metrics must be exactly {METRICS}")
        return errors
    for name in METRICS:
        row = metrics[name]
        if not all(isinstance(row.get(key), int) for key in ("main", "adopted", "ceiling", "target")):
            errors.append(f"{name}: main/adopted/ceiling/target must be integers")
            continue
        if name in GROWTH_ALLOWED:
            if row["ceiling"] != row["target"] or row["target"] > GROWTH_ALLOWED[name]:
                errors.append(f"{name}: ceiling must equal target and stay <= {GROWTH_ALLOWED[name]}")
        elif row["ceiling"] > row["adopted"]:
            errors.append(f"{name}: ceiling {row['ceiling']} may not exceed adopted {row['adopted']}")
        elif row["target"] > row["ceiling"]:
            errors.append(f"{name}: target {row['target']} may not exceed ceiling {row['ceiling']}")
        if name in ZERO_TARGETS and row["target"] != 0:
            errors.append(f"{name}: completion target must be 0")
        if name in FINAL_REDUCTION_VS_MAIN and row["target"] > row["main"] - FINAL_REDUCTION_VS_MAIN[name]:
            errors.append(f"{name}: target must be at least {FINAL_REDUCTION_VS_MAIN[name]} below main")
        if adopted_measured and adopted_measured[name] != row["adopted"]:
            errors.append(f"{name}: recorded adopted {row['adopted']} != measured {adopted_measured[name]}")
    return errors


def validate_ratchet(budget, previous, parent=None):
    if not previous:
        return []
    errors = []
    revision = budget.get("targetRevision")
    former_revision = previous.get("targetRevision")
    allowed_targets = {}
    if revision != former_revision:
        plan = TARGET_REVISIONS.get(revision)
        if not plan or former_revision is not None or parent != plan["parent"]:
            errors.append("targetRevision may only be adopted on its registered parent")
        else:
            allowed_targets = plan["targets"]
    if budget["families"] != previous["families"]:
        errors.append("ratcheted family coverage cannot change")
    for name in METRICS:
        if name not in previous["metrics"]:
            continue  # a newly introduced metric only adds a constraint
        old = previous["metrics"][name]
        row = budget["metrics"][name]
        if row["main"] != old["main"]:
            errors.append(f"{name}: recorded main baseline cannot change")
        for limit in ("ceiling", "target"):
            maximum = allowed_targets.get(name, old[limit]) if limit == "target" else old[limit]
            if row[limit] > maximum:
                errors.append(f"{name}: {limit} {row[limit]} exceeds the ratcheted {maximum}")
    return errors


def evaluate(budget, measured, mode):
    rows = []
    for name in METRICS:
        row = budget["metrics"][name]
        optimization = name in OPTIMIZATION_METRICS
        limit = row["ceiling"] if mode == "check" or optimization else row["target"]
        rows.append({
            "metric": name, "value": measured[name], "limit": limit,
            "main": row["main"], "ceiling": row["ceiling"], "target": row["target"],
            "optimization": optimization, "targetGap": max(0, measured[name] - row["target"]),
            "ok": measured[name] <= limit,
            "ratchetable": mode == "check" and name not in GROWTH_ALLOWED and measured[name] < row["ceiling"],
            "description": row.get("description", ""),
        })
    return rows


def unratcheted(budget, measured):
    """Every commit lowers its ceilings to what it achieved; headroom is how code grows back."""
    return [name for name in METRICS if name not in GROWTH_ALLOWED
            and measured[name] < budget["metrics"][name]["ceiling"]]


SESSION_MANAGER = "apps/daemon/src/session/manager.rs"
SESSION_STORE = "apps/daemon/src/session/store.rs"
OBJECT_STORE = "apps/daemon/src/dataplane/object_versions.rs"
ACTION_REGISTRY = "packages/proto/src/registry.rs"
LIVE_WIRE = "apps/daemon/src/dataplane/live.rs"
WORKBENCH_STATE = "packages/workbench/src/session/store.ts"


def rust_body(source, name):
    """Read an audited production function up to its equally indented closing brace."""
    return re.search(
        rf"(?ms)^(?P<indent> *)(?:pub(?:\([^)]*\))? )?(?:async )?fn {name}\b.*?\{{(?P<body>.*?)^(?P=indent)\}}",
        source,
    )


def ownership_report(read_source):
    """Audit wiring at the published entry points. Runtime receipts verify behavior."""
    sources = {}

    def production(path):
        if path not in sources:
            raw = read_source(path) or b""
            code = b"\n".join(ledger.production_lines(path, raw) or []).decode("utf-8", "replace")
            sources[path] = re.sub(r"(?m)^ *//[^\n]*", "", code)
        return sources[path]

    def body(path, name):
        code = rust_body(production(path), name)
        return code["body"] if code else ""

    registry = production(ACTION_REGISTRY)
    action = body(SESSION_MANAGER, "update_meta")
    details = body(SESSION_MANAGER, "metadata_summary")
    changes = body(SESSION_MANAGER, "changes")
    writer = body(SESSION_STORE, "save_meta")
    if re.fullmatch(r"\s*self\.save_meta_checked\(meta,\s*\|\|\s*Ok\(\(\)\)\)\s*", writer):
        writer = body(SESSION_STORE, "save_meta_checked")
    reconcile = body(SESSION_STORE, "apply_home")
    commit = body(OBJECT_STORE, "commit_confirmed")
    workbench = production(WORKBENCH_STATE)
    live = body(LIVE_WIRE, "handle")
    checks = {
        "session-metadata": [
            ('"session.updateMeta"' in registry and "commit_meta(" in action and ".projection.commit(" not in action,
             "registered metadata action still has a separate projection publisher or lacks the shared commit"),
            (bool(re.search(r"persist\(.*?\)\?.*?install_confirmed\(.*?self\.invalidate\(\)", commit, re.S)),
             "shared object commit must persist before installing and publishing"),
            ("commit_confirmed(" in writer and not re.search(r"\.objects\.put\(|summary_source\.invalidate\(", writer),
             "metadata file writer must exit the independent directory commit and publish path"),
            ("install_confirmed(" in reconcile,
             "external file observation must install through the confirmed object entry"),
            ("confirmed_metadata(" in details and "project_meta(" in changes and "live.meta" not in changes,
             "session detail and directory changes must read confirmed metadata"),
        ],
        "draft-keyed-commit": [
            (final_phase_exits(read_source)["draft-keyed-commit"], "drafts still bypass the versioned commit"),
        ],
        "round-timeline": [
            ("LiveDelta" in live and not re.search(r"write_message\(update\.as_ref\(", live),
             "live wire still publishes the full adapter event instead of current-turn deltas and handoff"),
            ('"session.history"' in registry and '"session.rounds"' in registry,
             "durable timeline and round history must remain registered scopes"),
        ],
        "workbench-cache": [
            (bool(workbench) and not any(name in workbench for name in ("adoptCatalog", "sessionObservations", "readAndApplyTrunks")),
             "workbench state still owns the directory or durable history replica"),
        ],
    }
    return {
        chain: {"ok": all(passed for passed, _ in rules),
                "findings": [message for passed, message in rules if not passed]}
        for chain, rules in checks.items()
    }


def ownership_regressions(previous, current):
    return [f"{name}: closed ownership chain regressed" for name, row in previous.items()
            if row["ok"] and not current[name]["ok"]]


FINAL_PHASE_PATH = "docs/proposals/sync-final-phase-budget.json"
FINAL_PHASE_BASE = "1e60c6e52431393965d7283a709b43de9b793e29"
FINAL_PHASE_DIGEST = "114983eb3d4aac76ba4c95ab9bde7b7c29973c2d5017b38f0c55d566b1efe4bd"

def final_phase_counts(revision, modules):
    counts = dict.fromkeys((row["id"] for row in modules), 0)
    for path, blob in ledger.blobs(revision):
        lines = ledger.production_lines(path, blob)
        if lines is None:
            continue
        owners = [row["id"] for row in modules if any(fnmatch.fnmatchcase(path, glob) for glob in row["paths"])]
        if len(owners) > 1:
            raise ValueError(f"multiple final phase owners for {path}: {owners}")
        if owners:
            counts[owners[0]] += len(lines)
    return counts


def final_phase_exits(read):
    def source(path):
        raw = b"\n".join(ledger.production_lines(path, read(path) or b"") or [])
        return re.sub(r"(?m)^ *//[^\n]*", "", raw.decode("utf-8", "replace"))

    workbench = source(WORKBENCH_STATE)
    manager = source(SESSION_MANAGER)
    edit = rust_body(manager, "edit_drafts")
    writer = edit["body"] if edit else ""
    router = source("apps/daemon/src/router.rs")
    registry = source("packages/proto/src/registry.rs")
    views = source("apps/daemon/src/router/views.rs")
    sync = source("apps/daemon/src/dataplane/sync.rs")
    client = source(CLIENT_FILE)
    directory = source("packages/workbench/src/workspace/directory.ts")
    return {
        "draft-keyed-commit": (
            '"session.drafts.edit"' in registry and "edit_drafts(" in router
            and "SessionDraftEdit" in writer and "object_version(existing)" in writer
            and "live.commit_meta(&mut current, next)" in writer
            and workbench.count('"session.drafts.edit"') >= 3
            and "session.drafts.replace" not in registry + workbench
            and not re.search(r'readScope(?:<[^>]*>)?\s*\(\s*"session\.drafts"', workbench)
        ),
        "history-expansion": (
            '"round.latest"' in registry and "observed_latest_round(" in manager
            and "expanded_round" not in manager and "expand_last_round" not in views
            and "expandLastRound" not in client
        ),
        "history-page-install": (
            '"round.trunk.list"' in registry and '"session.history"' in registry
            and "roundReads" not in workbench and "mergeRoundLayer" not in workbench
        ),
        "session-summary-install": (
            '"session.summary"' in registry and "sessionReceipts" not in workbench
        ),
        "directory-publication": (
            "summary_selection" not in manager + sync
            and "currentPages" not in directory and "session.page" in registry
        ),
    }


def final_phase_report(revision):
    raw = read_blob_bytes(revision, FINAL_PHASE_PATH)
    if raw is None or hashlib.sha256(raw).hexdigest() != FINAL_PHASE_DIGEST:
        return {"ok": False, "policyError": "final phase budget is missing or differs from its adopted contents"}
    policy = json.loads(raw)
    current = final_phase_counts(revision, policy["modules"])
    rows = []
    for row in policy["modules"]:
        value = current[row["id"]]
        rows.append({
            "id": row["id"], "name": row["name"], "baseline": row["baseline"],
            "value": value, "reduction": row["baseline"] - value,
            "target": row["target"], "gap": max(0, value - row["target"]),
            "items": row["items"], "paths": row["paths"], "ok": value <= row["target"],
        })
    exits = final_phase_exits(lambda path: read_blob_bytes(revision, path))
    return {
        "baseline": FINAL_PHASE_BASE, "modules": rows, "exits": exits,
        "measuredReduction": sum(row["reduction"] for row in rows),
        "plannedReduction": sum(row["baseline"] - row["target"] for row in rows),
        "ok": all(row["ok"] for row in rows) and all(exits.values()),
    }


def resolve(revision):
    """A commit, or INDEX for the staged tree so a candidate can be checked before commit."""
    if revision == "INDEX":
        return ledger.git("write-tree").decode().strip()
    return ledger.git("rev-parse", "--verify", revision + "^{commit}").decode().strip()


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=["check", "complete", "measure", "ratchet"])
    parser.add_argument("--rev", default="HEAD", help="commit to measure, or INDEX for the staged tree")
    parser.add_argument("--message-file", help="commit message for --rev INDEX (Test-Replaced)")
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
    staged = args.rev == "INDEX"
    parents = [resolve("HEAD")] if staged else ledger.git("show", "-s", "--format=%P", revision).decode().split()
    if not errors:
        for parent in parents:
            previous = read_blob(parent, BUDGET_PATH)
            errors.extend(validate_ratchet(budget, json.loads(previous) if previous else None, parent))
    notes = []
    has_adopted = subprocess.run(["git", "cat-file", "-e", ADOPTED + "^{commit}"], cwd=ROOT).returncode == 0
    if args.verify_adopted and not has_adopted:
        notes.append("adopted commit not in this clone; ADOPTED_VALUES not re-measured")
    elif args.verify_adopted:
        actual = measure(ADOPTED, budget["families"])
        errors += [f"{name}: ADOPTED_VALUES {ADOPTED_VALUES[name]} != measured {actual[name]}"
                   for name in ADOPTED_VALUES if actual[name] != ADOPTED_VALUES[name]]
        depth = measure(DEPTH_BASELINE, budget["families"])
        errors += [f"{name}: DEPTH_VALUES {DEPTH_VALUES[name]} != measured {depth[name]}"
                   for name in DEPTH_VALUES if depth[name] != DEPTH_VALUES[name]]
        arch = measure(ARCH_BASELINE, budget["families"])
        errors += [f"{name}: ARCH_VALUES {ARCH_VALUES[name]} != measured {arch[name]}"
                   for name in ARCH_VALUES if arch[name] != ARCH_VALUES[name]]
        focus = measure(FOCUS_BASELINE, budget["families"])
        errors += [f"{name}: FOCUS_VALUES {FOCUS_VALUES[name]} != measured {focus[name]}"
                   for name in FOCUS_VALUES if focus[name] != FOCUS_VALUES[name]]
    if args.mode == "ratchet":
        if errors:
            print(json.dumps({"ok": False, "budgetErrors": errors}, indent=2, ensure_ascii=False))
            return 2
        for name in METRICS:
            row = budget["metrics"][name]
            if name not in GROWTH_ALLOWED:
                row["ceiling"] = min(row["ceiling"], measured[name])
                row["target"] = min(row["target"], row["ceiling"])
        BUDGET.write_text(json.dumps(budget, indent=2, ensure_ascii=False) + "\n")
        print(json.dumps({name: budget["metrics"][name]["ceiling"] for name in METRICS}, indent=2))
        return 0
    final_phase = final_phase_report(revision)
    if error := final_phase.get("policyError"):
        errors.append(error)
    elif args.verify_adopted:
        baseline = final_phase_counts(FINAL_PHASE_BASE, final_phase["modules"])
        for row in final_phase["modules"]:
            if baseline[row["id"]] != row["baseline"]:
                errors.append(f"{row['id']}: final phase baseline differs from {FINAL_PHASE_BASE}")
    rows = evaluate(budget, measured, args.mode)
    failed = [row for row in rows if not row["ok"]]
    message = (Path(args.message_file).read_text() if args.message_file else "") if staged \
        else ledger.git("show", "-s", "--format=%B", revision).decode()
    test_guard = test_retention(revision, parents, message)
    ownership = ownership_report(lambda path: read_blob_bytes(revision, path))
    if args.mode == "check":
        stale = unratcheted(budget, measured)
        if stale:
            errors.append("ceilings not ratcheted to the measured values: " + ", ".join(stale)
                          + "; run `sync-simplicity-gate.py ratchet` and stage the budget")
        for parent in parents:
            previous = ownership_report(lambda path: read_blob_bytes(parent, path))
            errors.extend(ownership_regressions(previous, ownership))
    closing = args.mode == "complete"
    schema = schema_guard(revision, run=closing and final_phase["ok"] and not failed and not errors)
    safeguards = {"cliSchema": schema, "testRetention": test_guard}
    protected = all(row["ok"] is not False for row in safeguards.values())
    if args.mode == "complete":
        protected = all(row["ok"] is True for row in safeguards.values())
    ownership_ok = all(row["ok"] for row in ownership.values())
    report = {
        "mode": args.mode, "revision": revision,
        "ok": not errors and not failed and protected and (not closing or ownership_ok and final_phase["ok"]),
        "ownership": ownership,
        "finalPhase": final_phase,
        "safeguards": safeguards,
        "budgetErrors": errors, "failed": [row["metric"] for row in failed],
        "ratchetable": [row["metric"] for row in rows if row["ratchetable"]],
        "guide": GUIDE, "notes": notes, "metrics": rows,
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    if failed:
        for row in failed:
            print(f"{row['metric']}: {row['value']} > {row['limit']} ({row['description']}); see {GUIDE}",
                  file=sys.stderr)
    if args.mode == "complete":
        for chain, row in ownership.items():
            for finding in row["findings"]:
                print(f"{chain}: {finding}", file=sys.stderr)
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
