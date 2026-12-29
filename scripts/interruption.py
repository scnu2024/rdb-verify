"""POSIX fault checks against private synthetic files. No Redis is needed."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time


def probe(exe, root, mode):
    raw = root / "large.rdb"
    scratch = root / mode
    scratch.mkdir()
    events = root / f"{mode}.jsonl"
    p = subprocess.Popen([str(exe), "scan", str(raw), "--json", "--memory-mib", "1",
                          "--temp-dir", str(scratch), "--allow-unchecked", "--events", str(events)],
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        for _ in range(5000):
            if any(scratch.iterdir()):
                break
            if p.poll() is not None:
                raise AssertionError("scan ended before spill")
            time.sleep(0.001)
        else:
            raise AssertionError("missing spill")
        if mode == "change":
            future = int(time.time()) + 10
            os.utime(raw, (future, future))
        else:
            p.send_signal({"interrupt": signal.SIGINT, "terminate": signal.SIGTERM}[mode])
        stdout, stderr = p.communicate(timeout=60)
        outcome = json.loads(stdout)
        expect = 3 if mode == "change" else 130
        assert p.returncode == expect and outcome["exit_code"] == expect, (outcome, stderr)
        assert not list(scratch.iterdir()) and not events.exists()
        print(mode, outcome["status"], "no leftover runs or events")
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path)
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="rv-interrupt-") as tmp:
        root = Path(tmp)
        with (root / "large.rdb").open("wb") as f:
            f.write(b"REDIS0012")
            for n in range(300000):
                f.write(b"\x00\x04" + n.to_bytes(4, "little") + b"\x20" + b"a"*32)
            f.write(b"\xff" + b"\x00"*8)
        for mode in ("interrupt", "terminate", "change"):
            probe(args.binary.resolve(), root, mode)
