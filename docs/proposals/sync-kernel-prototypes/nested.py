"""Exercise snapshot and replay semantics for a GeneHub-shaped projection."""
from collections import defaultdict
import json

from recovery import apply, digest, patch


SPACE = "ws/w/space/p"
FIRST = f"{SPACE}/session/s1"
SECOND = f"{SPACE}/session/s2"
TURN = f"{FIRST}/turn/t1"
VIEW = "views/recent/p/first-page"
BINDING = ("machine-a", "reader-a", "schema-1", SPACE, VIEW)


def project(source):
    rows = {key: value for key, value in source.items() if key.startswith(SPACE + "/")}
    summaries = [key for key in rows if key.endswith("/summary")]
    rows[VIEW] = sorted(summaries, key=lambda key: (-rows[key]["updated"], key))[:1]
    return rows


def replay(cached, token, binding, epoch, floor, batches):
    if token[:2] != (binding, epoch) or not floor <= token[2] <= batches[-1][0]:
        return None
    expected = token[2] + 1
    for revision, changes in batches:
        if revision > token[2]:
            if revision != expected:
                return None
            cached = apply(cached, changes)
            expected += 1
    return cached


def hash_index(rows):
    values = {tuple(key.split("/")): value for key, value in rows.items()}
    children = defaultdict(set)
    hashes = {}
    for path in values:
        for depth, name in enumerate(path):
            children[path[:depth]].add(name)

    def seal(path):
        branches = {name: seal((*path, name)) for name in children.get(path, ())}
        hashes[path] = digest([values.get(path), branches])
        return hashes[path]

    seal(())
    return values, children, hashes


def reconcile(cached, snapshot):
    before, old_children, old_hashes = hash_index(cached)
    after, new_children, new_hashes = hash_index(snapshot)
    changes = {}
    skipped = []

    def compare(path):
        if old_hashes.get(path) == new_hashes.get(path):
            skipped.append("/".join(path))
            return
        if before.get(path) != after.get(path):
            changes["/".join(path)] = after.get(path)
        for name in sorted(old_children[path] | new_children[path]):
            compare((*path, name))

    compare(())
    return changes, skipped


def main():
    outside = "ws/w/space/other/session/s3/summary"
    source = {
        f"{SPACE}/meta": {"title": "Space"},
        f"{FIRST}/summary": {"updated": 2},
        f"{FIRST}/run": {"state": "running"},
        f"{TURN}/meta": {"state": "open"},
        f"{TURN}/item/i1": {"text": "initial"},
        f"{SECOND}/summary": {"updated": 1},
        outside: {"updated": 0},
    }
    initial = project(source)
    source = apply(source, {outside: {"updated": 99}})
    outside_changed = project(source)
    assert reconcile(initial, outside_changed) == ({}, [""])

    source = apply(source, {
        f"{TURN}/item/i1": {"text": "complete"},
        f"{SECOND}/summary": {"updated": 3},
    })
    promoted = project(source)
    assert initial[VIEW] == [f"{FIRST}/summary"]
    assert promoted[VIEW] == [f"{SECOND}/summary"]
    assert promoted[f"{FIRST}/summary"] == initial[f"{FIRST}/summary"]
    assert promoted[f"{TURN}/item/i1"]["text"] == "complete"
    assert outside not in promoted

    # The first session is genuinely deleted while the cold snapshot is read.
    current = project({key: value for key, value in source.items()
                       if not key.startswith(FIRST + "/")})
    batches = [(1, patch(initial, outside_changed)), (2, patch(outside_changed, promoted)),
               (3, patch(promoted, current))]
    assert len(batches[0][1]) == 0
    assert replay(initial, (BINDING, 7, 0), BINDING, 7, 0, batches) == current
    assert replay(initial, (BINDING, 7, 0), BINDING, 7, 1, batches) is None
    assert replay(initial, (BINDING, 6, 2), BINDING, 7, 1, batches) is None
    assert replay(initial, (BINDING[:-1], 7, 2), BINDING, 7, 1, batches) is None
    assert replay(initial, (BINDING, 7, 0), BINDING, 7, 0, batches[::2]) is None

    changes, skipped = reconcile(initial, promoted)
    assert set(changes) == {f"{TURN}/item/i1", f"{SECOND}/summary", VIEW}
    assert f"{FIRST}/summary" in skipped and f"{FIRST}/run" in skipped
    pinned = apply(initial, changes)
    assert pinned == promoted
    assert replay(pinned, (BINDING, 7, 2), BINDING, 7, 1, batches) == current
    cold_deletes, _ = reconcile(pinned, current)
    assert len(cold_deletes) == 4 and all(value is None for value in cold_deletes.values())
    assert apply(pinned, cold_deletes) == current
    print(json.dumps({"out_of_scope_change": "same root", "view_eviction": "entity retained",
                      "changed_leaves_at_snapshot": sorted(changes),
                      "unchanged_branches_skipped": skipped, "deleted_descendants": len(cold_deletes),
                      "recent_replay_and_cold_recovery": "equal to authoritative projection",
                      "wrong_scope_generation_expired_history_or_gap": "reset"}, indent=2))


if __name__ == "__main__":
    main()
