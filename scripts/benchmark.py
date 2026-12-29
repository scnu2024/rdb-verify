"""Time a complete offline comparison. Uses a private Redis only for generation."""
import argparse
import json
import os
from pathlib import Path
import platform
from statistics import median
import sys
import tempfile
import time

from redis_matrix import DEADLINE, isolated, save

EXPECTED = {
    "key_added": 1, "key_missing": 1, "key_value_changed": 1,
    "key_ttl_earlier": 1, "field_ttl_removed": 1, "field_ttl_later": 1,
    "field_value_changed": 1,
}


def prepare(work, server, count):
    with isolated(server, work) as c:
        for start in range(0, count, 500):
            indices = range(start, min(count, start + 500))
            c.batch([("SET", f"k:{i}", f"payload:{i}") for i in indices])
            fields = [part for i in indices for part in (f"f:{i}", f"item:{i}")]
            c("HSET", "wide", *fields)
        c("PEXPIREAT", "k:1", DEADLINE)
        c("HPEXPIREAT", "wide", DEADLINE, "FIELDS", 2, "f:0", "f:1")
        left = save(c, work, "before")
        c("DEL", "k:0")
        c("SET", "new", "one")
        c("SET", "k:2", "other")
        c("PEXPIREAT", "k:1", DEADLINE - 1000)
        c("HPERSIST", "wide", "FIELDS", 1, "f:0")
        c("HPEXPIREAT", "wide", DEADLINE + 1000, "FIELDS", 1, "f:1")
        c("HSET", "wide", "f:2", "updated")
        right = save(c, work, "after")
    return [left, right]


def run(exe, snapshots, scratch, report, memory):
    cmd = [str(exe), "diff", *map(str, snapshots), "--json", "--memory-mib", str(memory),
           "--temp-dir", str(scratch), "--limit", "0"]
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC
    action = [(os.POSIX_SPAWN_OPEN, 1, str(report), flags, 0o600)]
    begin = time.perf_counter()
    child = os.posix_spawn(cmd[0], cmd, os.environ, file_actions=action)
    _, status, use = os.wait4(child, 0)
    elapsed = time.perf_counter() - begin
    data = json.loads(report.read_text())
    assert os.waitstatus_to_exitcode(status) == 1, data
    assert data["summary"]["counts"] == EXPECTED, data
    assert not list(scratch.iterdir()), "sort files left behind"
    scale = 1024**2 if sys.platform == "darwin" else 1024
    return round(elapsed, 4), round(use.ru_maxrss / scale, 2), data["sort"]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path)
    ap.add_argument("redis_server", type=Path)
    ap.add_argument("--count", type=int, default=250000)
    ap.add_argument("--repeat", type=int, default=3)
    ap.add_argument("--budgets", type=int, nargs="+", default=[8, 32])
    args = ap.parse_args()
    if min(args.budgets) < 1 or args.count < 3 or args.repeat < 1 or sys.platform not in ("linux", "darwin"):
        ap.error("requires Linux/macOS, count >=3 and positive budgets/repeat")
    with tempfile.TemporaryDirectory(prefix="rvbench-") as tmp:
        root = Path(tmp)
        scratch = root / "runs"
        scratch.mkdir()
        files = prepare(root, args.redis_server, args.count)
        samples = {n: [] for n in args.budgets}
        for i in range(args.repeat + 1):
            order = args.budgets if i % 2 == 0 else reversed(args.budgets)
            for n in order:
                result = run(args.binary.resolve(), files, scratch, root / "stats.json", n)
                if i:
                    samples[n].append(result)
        print(json.dumps({
            "system": platform.system(), "arch": platform.machine(),
            "strings_per_snapshot": args.count, "fields_in_one_hash": args.count,
            "file_sizes": [p.stat().st_size for p in files], "verified_counts": EXPECTED,
            "measurements": [
                {"budget_mib": n, "median_seconds": median(d[0] for d in group),
                 "median_peak_rss_mib": median(d[1] for d in group),
                 "sort": group[0][2], "samples_seconds_mib": [d[:2] for d in group]}
                for n, group in samples.items()
            ]
        }, indent=2))


if __name__ == "__main__":
    main()
