"""Measure a synthetic directory, including the cost of rediscovering files."""
from hashlib import sha256
import json
from pathlib import Path
import tempfile
from time import perf_counter


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode()


def digest(value):
    return sha256(encode(value)).hexdigest()


def patch(old, new):
    return {key: new.get(key) for key in sorted(old.keys() | new.keys())
            if old.get(key) != new.get(key)}


def apply(cached, changes):
    result = cached.copy()
    for key, value in changes.items():
        if value is None:
            result.pop(key, None)
        else:
            result[key] = value
    return result


class Index:
    def __init__(self, rows):
        self.groups = [{} for _ in range(128)]
        for key, value in rows.items():
            self.groups[self.bucket(key)][key] = digest(value)
        self.hashes = [digest(group) for group in self.groups]
        self.root = digest(self.hashes)

    @staticmethod
    def bucket(key):
        return int(key[1:]) % 128

    def update(self, changes):
        dirty = set()
        for key, value in changes.items():
            pos = self.bucket(key)
            dirty.add(pos)
            if value is None:
                self.groups[pos].pop(key)
            else:
                self.groups[pos][key] = digest(value)
        for pos in dirty:
            self.hashes[pos] = digest(self.groups[pos])
        self.root = digest(self.hashes)


def reconcile(old, new, cached, current, changed_keys):
    # Logical message traffic in compact JSON. No transport/framing overhead.
    known = {key: digest(row) for key, row in cached.items()}
    flat_changes = patch(cached, current)
    assert apply(cached, flat_changes) == current
    flat = {"bytes": len(encode(known)) + len(encode(flat_changes)),
            "rows_compared": len(cached.keys() | current.keys())}

    # A bounded source log with a valid cursor. Current catalog_changes scans
    # its last-change map, so show indexed log best case and map size separately.
    delta = {key: current.get(key) for key in sorted(changed_keys)}
    assert apply(cached, delta) == current
    cursor = {"bytes": len(encode({"cursor": ["epoch", 0]})) + len(encode(delta)),
              "eligible_known_changes": len(changed_keys)}

    wire = [old.root]
    rows = 0
    changes = {}
    if old.root == new.root:
        wire.append({"same": True})
    else:
        wire.append(new.hashes)
        dirty = [i for i, value in enumerate(new.hashes) if value != old.hashes[i]]
        wire.append({i: old.groups[i] for i in dirty})
        rows = sum(len(old.groups[i].keys() | new.groups[i].keys()) for i in dirty)
        for i in dirty:
            changes.update({key: current.get(key) for key in patch(old.groups[i], new.groups[i])})
        wire.append(changes)
    assert apply(cached, changes) == current
    return {"flat": flat, "valid_cursor": cursor,
            "bucket_hash": {"bytes": sum(len(encode(msg)) for msg in wire),
                            "rows_compared": rows, "changed_rows_sent": len(changes)}}


def rediscover(folder, old_stamps, cached):
    stamps = {}
    current = {}
    content_reads = 0
    for path in folder.iterdir():
        st = path.stat()
        stamp = st.st_size, st.st_mtime_ns, st.st_ctime_ns, st.st_ino
        stamps[path.name] = stamp
        if old_stamps.get(path.name) == stamp:
            current[path.name] = cached[path.name]
        else:
            content_reads += 1
            current[path.name] = json.loads(path.read_bytes())
    return current, stamps, content_reads


def sample(size):
    initial = {f"s{i:05d}": {"title": f"Session {i}", "active": False} for i in range(size)}
    old_index = Index(initial)
    variants = {
        "unchanged": {},
        "one_update": {"s00123": {"title": "Renamed", "active": True}},
        "update_and_delete": {"s00123": {"title": "Renamed", "active": True}, "s00124": None},
        "distributed_128": {f"s{i:05d}": None for i in range(128)},
    }
    report = {}
    for label, changes in variants.items():
        # Build the baseline index outside update timing, to expose the incremental cost.
        new_index = Index(initial)
        current = apply(initial, changes)
        start = perf_counter()
        new_index.update(changes)
        update_ms = round((perf_counter() - start) * 1000, 3)
        assert new_index.root == Index(current).root
        report[label] = reconcile(old_index, new_index, initial, current, changes)
        report[label]["incremental_hash_ms"] = update_ms

    return initial, report, variants["update_and_delete"]


def main():
    initial, large, changes = sample(20_000)
    _, small, _ = sample(500)
    report = {"large_scope_20000": large, "preview_scope_500": small}
    with tempfile.TemporaryDirectory(prefix="sync-files-") as path:
        folder = Path(path)
        for key, row in initial.items():
            (folder / key).write_bytes(encode(row))
        read, stamps, _ = rediscover(folder, {}, {})
        assert read == initial
        for key, value in changes.items():
            if value is None:
                (folder / key).unlink()
            else:
                (folder / key).write_bytes(encode(value))
        start = perf_counter()
        current, new_stamps, content_reads = rediscover(folder, stamps, read)
        report["expired_file_observation"] = {
            "entries_statted": len(new_stamps), "contents_read": content_reads,
            "elapsed_ms": round((perf_counter() - start) * 1000, 3)}
        assert current == apply(initial, changes)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
