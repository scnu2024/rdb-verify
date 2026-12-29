"""Redis 7+ live and append-log checks. Uses generated keys and private sockets only."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time

from redis_matrix import DEADLINE, common, isolated


def check(exe, *args, code=0, env=None):
    p = subprocess.run([str(exe), *map(str, args), "--json"], text=True, capture_output=True,
                       timeout=45, env=env)
    if env:
        assert env["RV_TEST_PASSWORD"] not in p.stdout + p.stderr
    report = json.loads(p.stdout)
    if p.returncode != code or report["exit_code"] != code:
        raise AssertionError((p.returncode, code, report, p.stderr[:300]))
    return report


@contextmanager
def server(root, name, binary, extra=()):
    work = (root / name).resolve()
    work.mkdir()
    with isolated(binary, work, extra) as c:
        yield c, "unix://" + str(work / "db" / "lab.sock")


def scan_count(c):
    stats = c("INFO", "commandstats")
    row = re.search(rb"cmdstat_scan:calls=(\d+)", stats)
    return int(row[1]) if row else 0


def drift(exe, root, c, a, b, retry):
    c.batch([("SET", f"page{i}", i) for i in range(120)])
    start = scan_count(c)
    dest = root / f"drift-{retry}.jsonl"
    p = subprocess.Popen([str(exe), "live", a, b, "--json", "--scan-count", "1",
                          "--pause-ms", "4", "--attempts", str(1 + int(retry)),
                          "--retry-ms", "10", "--events", str(dest)], stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, text=True)
    try:
        for _ in range(500):
            if scan_count(c) > start:
                break
            time.sleep(0.005)
        else:
            raise AssertionError("did not observe a SCAN")
        # Same number of keys. Size-only checks would miss this change.
        c("SET", "page1", "new")
        stdout, stderr = p.communicate(timeout=20)
        result = json.loads(stdout)
        if retry:
            assert p.returncode == 1 and result["live"]["attempts"] == 2, (result, stderr)
            assert len(dest.read_text().splitlines()) == result["summary"]["changes"]
        else:
            assert p.returncode == 3 and not dest.exists(), (result, stderr)
        print("  retry" if retry else "  drift", result["status"])
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()


def live(exe, server_bin, root, version, full):
    with server(root, "source", server_bin) as (c, a), server(root, "destination", server_bin) as (d, b):
        common(c, version, False)
        common(d, version, True)
        for instance in [c, d]:
            instance("FUNCTION", "LOAD", "#!lua name=demo\nredis.register_function('greet', function() return 'hi' end)")
        first = check(exe, "live", a, b)
        assert first["source"]["keys"] == 10 and first["source"]["function_libraries"] == 1
        assert first["live"]["attempts"] == 1
        print("  live", first["source"]["redis_version"], first["status"])
        check(exe, "live", a, a, code=3)
        check(exe, "live", a, b, "--require-replica", code=3)
        d("SELECT", 2)
        d("SET", "counter", "changed")
        d("SELECT", 0)
        check(exe, "live", a, b, "--db", 0)
        diff = check(exe, "live", a, b, "--db", 2, code=1)
        assert diff["summary"]["counts"] == {"key_value_changed": 1}
        if version >= (7, 4):
            c("HPEXPIREAT", "map", DEADLINE, "FIELDS", 1, "a")
            delta = check(exe, "live", a, b, "--db", 0, code=1)
            assert delta["summary"]["counts"] == {"field_ttl_removed": 1}
            d("HPEXPIREAT", "map", DEADLINE, "FIELDS", 1, "a")
        if version >= (8, 10):
            c("HIMPORT", "PREPARE", "shape", "a", "b", "c")
            c("HIMPORT", "SET", "t", "shape", 1, "x", 3)
            d("HSET", "t", "c", 3, "b", "x", "a", 1)
            check(exe, "live", a, b, "--db", 0)
        if version >= (8, 12):
            for conn in (c, d):
                conn("CONFIG", "SET", "bitmap-default-roaring", "yes")
                conn("SETBIT", "roar", 100000, 1)
            d("SETBIT", "roar", 120000, 1)
            c("SPEXPIREAT", "members", DEADLINE, "MEMBERS", 1, "blue")
            diff = check(exe, "live", a, b, "--db", 0, code=1)
            assert diff["summary"]["counts"] == {"bitmap_block_changed": 1,
                                                   "bitmap_length_changed": 1,
                                                   "member_ttl_removed": 1}, diff
        if not full:
            return
        secret = secrets.token_hex(16)
        acl = ["+info", "+scan", "+select", "+dbsize", "+multi", "+exec", "+dump",
               "+pexpiretime", "+function|dump"]
        c("ACL", "SETUSER", "audit", "reset", "on", ">" + secret, "~*", *acl)
        args = ["live", a, b, "--source-user", "audit", "--source-password-env", "RV_TEST_PASSWORD"]
        env = dict(os.environ, RV_TEST_PASSWORD=secret)
        check(exe, *args, env=env, code=1)
        check(exe, *args, env=dict(env, RV_TEST_PASSWORD="incorrect"), code=2)
        c("ACL", "SETUSER", "audit", "-dump")
        check(exe, *args, env=env, code=2)
        print("  read-only ACL, wrong credential and denied command passed")
        drift(exe,root,c,a,b,False)
        drift(exe,root,c,a,b,True)
    check(exe,"live",a,b,code=2)


def aof(exe, server_bin, root, use_rdb):
    name = "hybrid" if use_rdb else "resp"
    with server(root, name, server_bin,
                ["--appendonly", "yes", "--aof-use-rdb-preamble", "yes" if use_rdb else "no",
                 "--aof-timestamp-enabled", "yes"]) as (c, _):
        c("SET", "first", "value")
        c("BGREWRITEAOF")
        for _ in range(500):
            if b"aof_rewrite_in_progress:0" in c("INFO", "persistence"):
                break
            time.sleep(0.01)
        assert b"aof_last_bgrewrite_status:ok" in c("INFO", "persistence")
        c("MULTI")
        c("HSET", "payload", "binary", b"\r\n\x00\xfe")
        c("SET", "second", "other")
        c("EXEC")
        dump = c("DUMP", "second")
        c("SELECT", 1)
        c("RESTORE", "copy", 0, dump)
    manifest = root / name / "db" / "appendonlydir" / "appendonly.aof.manifest"
    result = check(exe, "aof", manifest)
    assert result["source"]["transactions"] == 1 and result["source"]["has_rdb"] == use_rdb, result
    check(exe, "aof", manifest, "--compare", manifest)
    print("  AOF", name, result["source"])


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path)
    ap.add_argument("servers", type=Path, nargs="+")
    ap.add_argument("--keep", type=Path)
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="rv-") as tmp:
        root = args.keep.resolve() if args.keep else Path(tmp)
        if args.keep:
            root.mkdir(mode=0o700)
        for i, binary in enumerate(args.servers):
            ver = subprocess.check_output([str(binary), "--version"], text=True)
            name = re.search(r"v=([\d.]+)", ver)[1]
            work = root / name
            work.mkdir()
            version = tuple(map(int, name.split(".")[:2]))
            assert version >= (7,0)
            live(args.binary, binary, work, version, i == 0)
            aof(args.binary, binary, work, True)
            aof(args.binary, binary, work, False)
        print("Live and AOF checks passed")
