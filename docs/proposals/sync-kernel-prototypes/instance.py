"""Local experiment with real WASI instances and a separate Linux lock model."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import statistics
import subprocess
import sys
import tempfile
from time import perf_counter


class Guest:
    def __init__(self, host, wasm):
        self.proc = subprocess.Popen(
            [host, "run", "--component", wasm], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, bufsize=0,
        )
        try:
            self.expect("ready", timeout=30)
        except BaseException:
            self.close()
            raise

    def send(self, verb):
        self.proc.stdin.write((verb + "\n").encode())

    def expect(self, expected, timeout=5):
        line = bytearray()
        deadline = perf_counter() + timeout
        while not line.endswith(b"\n"):
            remaining = deadline - perf_counter()
            if remaining <= 0 or not select.select([self.proc.stdout], [], [], remaining)[0]:
                raise TimeoutError(expected)
            byte = self.proc.stdout.read(1)
            if not byte:
                raise RuntimeError(self.proc.stderr.read().decode(errors="replace"))
            line.extend(byte)
        assert line.decode().strip() == expected, line

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.communicate(timeout=5)


def measure(front, back, count=7):
    latencies = []
    for _ in range(count):
        if back:
            back.send("busy")
            back.expect("started")
        start = perf_counter()
        front.send("ping")
        if back is front:
            front.expect("done")
        front.expect("pong")
        latencies.append(round((perf_counter() - start) * 1000, 3))
        if back and back is not front:
            back.expect("done")
    return {"samples_ms": latencies, "median_ms": statistics.median(latencies),
            "max_ms": max(latencies)}


# The persist step represents a durable result. No external effect occurs outside it.
LOCK_MODEL = """
import fcntl, os, pathlib, sys
root = pathlib.Path(sys.argv[1])
mode = sys.argv[2]
with (root / 'owner.lock').open('a') as handle:
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print('busy')
        raise SystemExit(0)
    print('owned', flush=True)
    if mode != 'retry':
        sys.stdin.readline()
    receipt = root / 'receipt.json'
    if receipt.exists():
        print('already committed')
    else:
        tmp = root / 'receipt.tmp'
        tmp.write_text('{"opId":"original","count":1}')
        tmp.replace(receipt)
        if mode == 'lost-reply':
            os._exit(9)
        print('committed')
"""


def ownership(root):
    def run(mode):
        return subprocess.Popen(
            [sys.executable, "-c", LOCK_MODEL, str(root), mode],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )

    def start(mode):
        child = run(mode)
        assert child.stdout.readline().strip() == "owned"
        return child

    def retry():
        proc = run("retry")
        out, _ = proc.communicate(timeout=5)
        assert proc.returncode == 0
        return out.splitlines()

    owner = start("before-commit")
    try:
        assert retry() == ["busy"]
    finally:
        owner.kill()
        owner.communicate(timeout=5)
    assert not (root / "receipt.json").exists()
    takeover = start("lost-reply")
    out, _ = takeover.communicate("\n", timeout=5)
    assert out == "" and takeover.returncode == 9
    assert retry() == ["owned", "already committed"]
    assert json.loads((root / "receipt.json").read_text()) == {"opId": "original", "count": 1}
    return ["contender blocked", "owner killed before commit", "takeover committed",
            "lost reply reused durable result"]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("host", type=Path)
    args = parser.parse_args()
    host = args.host.resolve()
    guest = Path(__file__).with_name("guest.rs")
    with tempfile.TemporaryDirectory(prefix="sync-instance-") as path:
        root = Path(path)
        wasm = root / "probe.wasm"
        subprocess.run(["rustc", "--target", "wasm32-wasip2", "-O", guest, "-o", wasm], check=True)
        front = Guest(host, wasm)
        try:
            back = Guest(host, wasm)
            try:
                results = {"host_sha256": hashlib.sha256(host.read_bytes()).hexdigest(),
                           "idle": measure(front, None), "same_loop": measure(front, front),
                           "separate_hosts": measure(front, back)}
                back.send("busy")
                back.expect("started")
                back.close()
                results["after_background_kill"] = measure(front, None)
                assert results["separate_hosts"]["median_ms"] < results["same_loop"]["median_ms"] / 2
                results["ownership"] = ownership(root)
                print(json.dumps(results, indent=2))
            finally:
                back.close()
        finally:
            front.close()


if __name__ == "__main__":
    main()
