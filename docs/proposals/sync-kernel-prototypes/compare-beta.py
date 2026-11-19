"""Compare scoped recovery against anonymized Beta shapes. No network access."""
from collections import defaultdict
from dataclasses import dataclass
from gzip import compress
from hashlib import sha256
from heapq import heapify, heappop, heappush
import json
from pathlib import Path
import random
from statistics import median
from tempfile import TemporaryDirectory
from time import perf_counter_ns, process_time_ns

from recovery import apply, digest, encode, patch, rediscover


HERE = Path(__file__).parent
NETWORKS = {"near": (8, 40, 100), "wan": (80, 5, 20), "weak_mobile": (200, 1, 5)}
SCOPES = ("focus", "project", "visible", "cached", "full")
CASES = ("quiet", "focus_edit", "project_burst", "distributed", "reorder", "delete",
         "cold_start", "partial_cache", "daemon_restart")
STRATEGIES = ("snapshot", "range_hash", "known_rows", "tree_workspace", "tree_8",
              "tree_32", "tree_128", "eager_32", "cursor", "cursor_expired")


def synthetic_id(prefix, n):
    return prefix + sha256(str(n).encode()).hexdigest()[:32]


def pad(row, target, seed, field):
    rng = random.Random(seed)
    words = ("目录 会话 进程 当前 任务 设计 测试 复查 结果 发布 等待 完成 检查 更新 "
             "session workspace process pending summary artifact retry open status").split()
    text = []
    left = target - len(encode(row))
    while left > 12:
        word = rng.choice(words) if rng.randrange(10) else f"{rng.getrandbits(32):08x}"
        text.append(word)
        left -= len(word.encode()) + 1
    row[field] = " ".join(text)
    return row


def build_fixture(profile):
    projects = [synthetic_id("w_", n) for n in range(profile["registered"])]
    observed = profile.get("layout")
    workspaces = {}
    for n, project in enumerate(projects):
        row = {"id": project, "name": f"Synthetic project {n}", "root": f"/fixture/project-{n}",
               "folders": [], "isGitRepo": True}
        if observed:
            parent, size, is_space = observed["workspaces"][n]
        else:
            size = profile["workspaceRowP95"] if n % 8 == 7 else profile["workspaceRowP50"]
            is_space = n < profile["agentSpaces"]
            parent = 0 if is_space and n else None
        if is_space:
            row["agentSpace"] = {"parentWorkspaceId": projects[parent] if parent is not None else None}
        workspaces[project] = pad(row, size, n, "summary")
    history = (observed["history"] + [[project, size, True] for project, size in observed["active_outside_history"]]
               if observed else stress_history(profile, len(projects)))
    sessions = {}
    for position, (project, size, active) in enumerate(history):
        sid = synthetic_id("s_", position)
        sessions[sid] = pad({"id": sid, "workspaceId": projects[project], "title": f"Session {position}",
                             "status": "running" if active else "idle", "agentId": "agent",
                             "updatedAtMs": len(history) - position, "archived": False},
                            size, position, "messagePreview")
    return workspaces, sessions


def stress_history(profile, projects):
    known = profile["topCounts"]
    counts = known + [0] * (projects - len(known))
    for position in range(profile["sessions"] - sum(counts)):
        counts[len(known) + position % (projects - len(known))] += 1
    order = [project for project, count in enumerate(counts) for _ in range(count)]
    random.Random(19).shuffle(order)
    return [(project, profile["sessionRowP95"] if n % 8 == 7 else profile["sessionRowP50"], n < profile["active"])
            for n, project in enumerate(order)]


def rank(sessions):
    return sorted(sessions, key=lambda sid: (-sessions[sid]["updatedAtMs"], sid))


def project(workspaces, sessions, focus, focus_workspace, scope):
    if scope == "focus":
        result = {focus: sessions[focus]} if focus in sessions else {}
        if result:
            project_id = sessions[focus]["workspaceId"]
            result[project_id] = workspaces[project_id]
        return result
    if scope == "project":
        project_id = focus_workspace
        root_id = (workspaces[project_id].get("agentSpace") or {}).get("parentWorkspaceId") or project_id
        visible_projects = {root_id, project_id}
        for key, row in workspaces.items():
            if (row.get("agentSpace") or {}).get("parentWorkspaceId") == root_id:
                visible_projects.add(key)
        workspaces = {key: row for key, row in workspaces.items() if key in visible_projects}
        sessions = {key: row for key, row in sessions.items() if row["workspaceId"] in visible_projects}
    limit = {"project": 100, "visible": 100, "cached": 500, "full": len(sessions)}[scope]
    window = rank(sessions)[:limit]
    active = [sid for sid, row in sessions.items() if row["status"] == "running"]
    return {**workspaces, **{sid: sessions[sid] for sid in dict.fromkeys(window + active)},
            "view": {"ids": window, "active": sorted(active)}}


def scenario(sessions, case, focus):
    current = sessions.copy()
    order = rank(sessions)
    if case == "focus_edit":
        current[focus] = {**current[focus], "title": "Renamed focus"}
    elif case in ("project_burst", "distributed"):
        workspace = sessions[focus]["workspaceId"]
        keys = ([sid for sid in order if sessions[sid]["workspaceId"] == workspace][:20]
                if case == "project_burst" else order[::7])
        for sid in keys:
            current[sid] = {**current[sid], "title": "Changed after reconnect", "status": "idle"}
    elif case == "reorder":
        sid = order[-1]
        current[sid] = {**current[sid], "updatedAtMs": 80_000}
    elif case == "delete":
        del current[focus]
    return current


def partition(key, row, layout):
    if layout == "workspace":
        return row.get("workspaceId", key)
    if key == "view":
        return "view"
    # Stable keys. A changing sort position cannot move an entity between branches.
    return str(int(key[2:10], 16) % layout)


def shape(rows, layout):
    groups = defaultdict(dict)
    for key, row in rows.items():
        groups[partition(key, row, layout)][key] = row
    tags = {key: digest(values) for key, values in groups.items()}
    return groups, tags


@dataclass(frozen=True)
class Exchange:
    request: object
    response: object


def current_known(rows):
    result = []
    for key, row in rows.items():
        item = {"id": key, "etag": digest(row)}
        if "workspaceId" in row:
            item.update(workspaceId=row["workspaceId"], active=row["status"] == "running")
        result.append(item)
    return result


def plans(old, now, cursor_ok):
    """One selected scope with decisive key values. Verify each recovery path."""
    delta = patch(old, now)
    assert apply(old, delta) == now
    known = {"root": digest(old)} if old else {}
    snapshot = {"snapshot": now}
    same = {"same": True}
    conditional = same if not delta else snapshot
    cursor = {"cursor": ["epoch", 41]}
    yield "snapshot", [Exchange({}, snapshot)]
    yield "range_hash", [Exchange(known, conditional)]
    yield "known_rows", [Exchange({"known": current_known(old)}, {"diff": delta})]
    yield "cursor", [Exchange(cursor if old else {}, {"diff": delta} if cursor_ok and old else snapshot)]
    yield "cursor_expired", [Exchange(cursor if old else {}, snapshot)]
    for layout in ("workspace", 8, 32, 128):
        name = "tree_" + str(layout)
        old_groups, tags = shape(old, layout)
        new_groups, new_tags = shape(now, layout)
        dirty = {key for key in tags.keys() | new_tags.keys() if tags.get(key) != new_tags.get(key)}
        branches = {key: new_groups.get(key, {}) for key in dirty}
        restored = {key: row for bucket, group in old_groups.items() if bucket not in dirty
                    for key, row in group.items()}
        for group in branches.values():
            restored.update(group)
        assert restored == now
        # A single bounded expansion followed by fresh subtrees or a snapshot.
        # Compare actual encoded response size before sending. Server encoding cost is separate.
        response = {"branches": branches}
        if len(encode(response)) >= len(encode(snapshot)):
            response = snapshot
        head = [Exchange(known, {"expand": True}), Exchange({"branches": tags}, response)]
        yield name, head if old and dirty else [Exchange(known, conditional)]
        if layout == 32:
            eager = dict(known, branches=tags) if old else {}
            yield "eager_32", [Exchange(eager, response if old and dirty else conditional)]


def payload_part(value):
    raw = encode(value)
    return len(raw), min(len(raw), len(compress(raw, mtime=0)))


def wire(exchange):
    return tuple((payload_part(part.request), payload_part(part.response)) for part in exchange)


def transfer(waves, network, compressed):
    rtt, up, down = NETWORKS[network]
    return sum(rtt + 0.008 * (req[compressed] / up + res[compressed] / down) for req, res in waves)


def compare(profiles):
    results = []
    for profile in profiles:
        workspaces, sessions = build_fixture(profile)
        focus = rank(sessions)[0]
        focus_workspace = sessions[focus]["workspaceId"]
        for case in CASES:
            current = scenario(sessions, case, focus)
            for scope in SCOPES:
                before = project(workspaces, sessions, focus, focus_workspace, scope)
                now = project(workspaces, current, focus, focus_workspace, scope)
                if case == "cold_start":
                    before = {}
                if case == "partial_cache":
                    before = {key: val for i, (key, val) in enumerate(before.items()) if i % 3 != 0 and key != "view"}
                cursor_ok = case not in ("daemon_restart", "partial_cache", "cold_start")
                for strategy, frames in plans(before, now, cursor_ok):
                    results.append({"source": profile["id"], "case": case, "scope": scope,
                                    "strategy": strategy, "objects": len(now), "waves": wire(frames)})
        if profile["id"] == "B":
            # Entering a sorted view does not destroy an omitted entity.
            sid = rank(sessions)[-1]
            new = scenario(sessions, "reorder", focus)
            visible = project(workspaces, new, focus, focus_workspace, "visible")
            assert sessions.keys() == new.keys() and sid in visible["view"]["ids"]
    return results


def first_and_fleet(results):
    lookup = {(row["source"], row["case"], row["scope"], row["strategy"]): row["waves"] for row in results}
    observations = []
    for case in ("quiet", "focus_edit", "distributed", "daemon_restart"):
        for network in NETWORKS:
            for compressed in (0, 1):
                for strategy in STRATEGIES:
                    # Separate focus on D from background catalog. Two concurrent catalog
                    # readers, modeled independent bandwidth. Offline sources have no transfers.
                    front = transfer(lookup["D", case, "focus", strategy], network, compressed)
                    lanes = [0.0, 0.0]
                    heapify(lanes)
                    for source in ("D", "B", "C", "A", "E"):
                        slot = heappop(lanes)
                        heappush(lanes, slot + transfer(lookup[source, case, "visible", strategy], network, compressed))
                    observations.append({"case": case, "network": network, "gzip": bool(compressed),
                                         "strategy": strategy, "focus_ms": round(front, 2),
                                         "online_directory_ms": round(max(lanes), 2)})
    return observations


def current_route(profiles):
    output = {}
    for profile in profiles:
        entries = profile["layout"]["workspaces"]
        parents = {parent for parent, _, _ in entries
                   if parent is not None and entries[parent][0] is None}
        previews = min(32, len(parents))
        output[profile["id"]] = {"project_preview_eligible": len(parents),
                                 "catalog_then_first_history_rtt": 2,
                                 "through_project_previews_rtt": 2 + previews}
    return output


def object_payloads(profile):
    _, sessions = build_fixture(profile)
    row = sessions[rank(sessions)[0]]
    output = {}
    for label, edits in (("title", {"title": "Updated title"}),
                         ("activity", {"status": "idle", "updatedAtMs": 100_000}),
                         ("replaced_preview", {"messagePreview": row["messagePreview"][::-1]})):
        latest = {**row, **edits}
        delta = {field: value for field, value in latest.items() if value != row[field]}
        assert {**row, **delta} == latest
        # Model one object patch with known base and destination hashes. If
        # the base is unavailable or mismatches, send the whole object instead.
        output[label] = {"whole_json_gzip": payload_part({"value": latest, "to": digest(latest)}),
                         "field_diff_json_gzip": payload_part({"from": digest(row), "to": digest(latest), "set": delta})}
    return output


def disk_sample(profile):
    _, sessions = build_fixture(profile)
    sid = next(iter(sessions))
    with TemporaryDirectory(prefix="sync-beta-files-") as directory:
        folder = Path(directory)
        for key, row in sessions.items():
            (folder / key).write_bytes(encode(row))
        cached, stamps, _ = rediscover(folder, {}, {})
        elapsed = {"full": [], "known_key": []}
        for n in range(7):
            path = folder / sid
            row = {**sessions[sid], "title": f"Changed {n}"}
            path.write_bytes(encode(row))
            start = perf_counter_ns()
            cached_row = json.loads(path.read_bytes())
            elapsed["known_key"].append((perf_counter_ns() - start) / 1e6)
            start = perf_counter_ns()
            read, updated_stamps, reads = rediscover(folder, stamps, cached)
            elapsed["full"].append((perf_counter_ns() - start) / 1e6)
            assert reads == 1 and read[sid] == cached_row == row
            cached, stamps = read, updated_stamps
        return {"files": len(stamps), "changed": 1, "content_reads": 1,
                "median_ms": {key: round(median(times), 4) for key, times in elapsed.items()}}


def hash_sample(profile):
    _, rows = build_fixture(profile)
    output = {}
    for layout in ("workspace", 8, 32, 128):
        start = process_time_ns()
        groups, tags = shape(rows, layout)
        old_root = digest(tags)
        build_ms = (process_time_ns() - start) / 1e6
        sid = rank(rows)[0]
        group = partition(sid, rows[sid], layout)
        times = []
        for n in range(11):
            row = {**rows[sid], "title": f"Changed at position {n}"}
            start = process_time_ns()
            groups[group][sid] = row
            tags[group] = digest(groups[group])
            root = digest(tags)
            times.append((process_time_ns() - start) / 1e6)
            assert root != old_root
        assert root == digest(shape({**rows, sid: row}, layout)[1])
        output[str(layout)] = {"cold_build_ms": round(build_ms, 3), "dirty_branch_rows": len(groups[group]),
                               "median_update_ms": round(median(times), 3), "branch_hashes": len(tags)}
    return output


def summarize(rows):
    groups = defaultdict(list)
    for item in rows:
        groups[item["source"], item["scope"], item["case"]].append(item)
    winners = {"raw": defaultdict(int), "gzip": defaultdict(int)}
    for group in groups.values():
        # A valid cursor is a counterfactual for newly designed families. Compare
        # alternatives available without retained history, plus report it separately.
        eligible = [row for row in group if row["strategy"] not in ("cursor", "cursor_expired")]
        for network in NETWORKS:
            for compressed, label in enumerate(winners):
                best = min(transfer(row["waves"], network, compressed) for row in eligible)
                for row in eligible:
                    if abs(transfer(row["waves"], network, compressed) - best) < 1e-6:
                        winners[label][row["strategy"]] += 1
    return {"scope_cases": len(groups), "recoveries_checked": len(rows),
            "network_projections": len(rows) * len(NETWORKS) * 2,
            "ties_count_for_each_best_strategy": True, "best_without_history": winners}


def main():
    inputs = json.loads((HERE / "beta-profiles.json").read_text())
    profiles = inputs["profiles"]
    historical = {**profiles[3], **inputs["historicalPressure"]}
    source_layouts = json.loads((HERE / "beta-layouts.json").read_text())
    for profile in profiles:
        layout = source_layouts[profile["id"]]
        profile["registered"] = len(layout["workspaces"])
        profile["sessions"] = len(layout["history"]) + len(layout["active_outside_history"])
        profile["layout"] = layout
    rows = compare(profiles + [historical])
    print(json.dumps({"counts": summarize(rows), "networks_ms_up_down_mbps": NETWORKS,
                      "profile_data": [{"id": p["id"], "workspaces": p["registered"], "sessions": p["sessions"]}
                                       for p in profiles + [historical]],
                      "disk_probe": [disk_sample(profiles[1]), disk_sample(historical)],
                      "history_pressure_hash_update": hash_sample(historical),
                      "current_catalog_request_dependencies": current_route(profiles),
                      "single_object_payloads": object_payloads(profiles[3]),
                      "fleet": first_and_fleet(rows), "scoped": rows}, separators=(",", ":")))


if __name__ == "__main__":
    main()
