"""Read anonymous workload shape through an already verified target Beta CLI."""
import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
import re
import subprocess


def byte_count(value):
    return len(json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode())


def query(cli, machine, *command):
    argv = [cli, *command, *(["--machine", machine] if machine else [])]
    try:
        completed = subprocess.run(argv, capture_output=True, text=True, timeout=18)
    except subprocess.TimeoutExpired:
        raise RuntimeError("read_timeout") from None
    try:
        result = json.loads(completed.stdout or completed.stderr)
    except ValueError:
        raise RuntimeError("invalid_response") from None
    if completed.returncode or result.get("error"):
        reason = (result.get("error") or {}).get("code", "command_failed")
        raise RuntimeError(reason if re.fullmatch(r"[a-zA-Z0-9_-]+", reason) else "command_failed")
    return result["data"] if result.get("schema") == "genet.cli/v1" else result


def tail_metrics(cli):
    try:
        status = query(cli, None, "daemon", "status")
        if not status.get("running") or status.get("channel") != "beta":
            return {"state": "target_not_confirmed"}
        log = Path(status["dataDir"]) / "logs" / "daemon.log"
        with log.open("rb") as stream:
            size = stream.seek(0, 2)
            stream.seek(max(0, size - 524_288))
            text = stream.read(524_288).decode(errors="replace")
    except (OSError, RuntimeError, KeyError):
        return {"state": "log_unavailable"}

    labels = ("session_catalog_slow", "session_catalog_work", "session_catalog_swept",
              "session_catalog_reconciled")
    times = defaultdict(list)
    counts = Counter()
    peak = Counter()
    timestamps = []
    for line in text.splitlines():
        line = re.sub(r"\x1b\[[\d;]*m", "", line)
        if stamp := re.match(r"\d{4}-\d\d-\d\dT\d\d:\d\d", line):
            timestamps.append(stamp[0] + "Z")
        label = next((label for label in labels if re.search(r'event="?' + label + r'\b', line)), None)
        if label:
            counts[label] += 1
            ms = re.search(r"\belapsed_ms=(\d+)", line)
            if ms:
                times[label].append(int(ms[1]))
            if label == "session_catalog_slow":
                for key in ("homes", "stats", "metadata_read", "lock_wait_ms", "inline_ms"):
                    if match := re.search(r"\b" + key + r"=(\d+)", line):
                        peak[key] = max(peak[key], int(match[1]))
    return {"state": "sampled_log_tail", "bytes_examined": min(size, 524_288),
            "counts": {label: counts[label] for label in labels},
            "elapsed_ms_peak": {label: max(values) for label, values in times.items()},
            "slow_peak_by_field": dict(peak), "timestamps_utc_minute": [min(timestamps), max(timestamps)] if timestamps else []}


def collect(cli, target, pages):
    version = query(cli, target, "context")["daemon"]["version"]
    projects = query(cli, target, "workspace", "list")["workspaces"]
    seen = {}
    cursor = None
    previous = set()
    stop = "page_limit"
    for _ in range(pages):
        args = ["session", "list", "--limit", "100", "--include-archived"]
        if cursor:
            args += ["--cursor", cursor]
        try:
            page = query(cli, target, *args)
        except RuntimeError as failure:
            stop = str(failure)
            break
        for row in page["sessions"]:
            seen.setdefault(row["id"], row)
        cursor = page.get("nextCursor")
        if page.get("complete") and not cursor:
            stop = "complete"
            break
        if not cursor or cursor in previous:
            stop = "paging_gap"
            break
        previous.add(cursor)

    active = query(cli, target, "session", "list", "--limit", "100", "--active", "--include-archived")
    active_rows = active["sessions"]
    counts = Counter(row.get("workspaceId") for row in seen.values())
    active_counts = Counter(row.get("workspaceId") for row in active_rows)
    projects.sort(key=lambda row: (-counts[row["id"]], -active_counts[row["id"]], row["id"]))
    alias = {row["id"]: index for index, row in enumerate(projects)}
    if any(row.get("workspaceId") not in alias for row in [*seen.values(), *active_rows]):
        raise RuntimeError("workspace_coverage_changed")
    active_ids = {row["id"] for row in active_rows}
    # Keep only anonymous project indices, row sizes and membership/order. IDs,
    # paths, titles, preview text and log lines never leave the target process.
    return {"version": version, "history_status": stop, "active_complete": active.get("complete"),
            "workspaces": [[alias.get((row.get("agentSpace") or {}).get("parentWorkspaceId")),
                            byte_count(row), bool(row.get("agentSpace"))] for row in projects],
            "history": [[alias[row["workspaceId"]], byte_count(row), row["id"] in active_ids]
                        for row in seen.values()],
            "active_outside_history": [[alias[row["workspaceId"]], byte_count(row)]
                                       for row in active_rows if row["id"] not in seen],
            "log": tail_metrics(cli) if not target else {"state": "log_path_not_local_to_probe"}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("verified_cli")
    parser.add_argument("--machine")
    parser.add_argument("--pages", type=int, choices=range(1, 17), default=16)
    parser.add_argument("--log-only", action="store_true")
    args = parser.parse_args()
    try:
        if args.log_only and args.machine:
            raise RuntimeError("log_path_not_local_to_probe")
        result = tail_metrics(args.verified_cli) if args.log_only else collect(args.verified_cli, args.machine, args.pages)
    except (OSError, RuntimeError, KeyError) as failure:
        result = {"error": str(failure) if isinstance(failure, RuntimeError) else type(failure).__name__}
    print(json.dumps(result, separators=(",", ":")))
    if "error" in result:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
