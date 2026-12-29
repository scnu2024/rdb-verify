"""Generate synthetic snapshots with stock Redis servers and test rdb-verify.

No remote URL or credentials are accepted. Each Redis process starts empty with
TCP disabled and owns a fresh Unix socket. Only Python's standard library is used.
"""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import tempfile
import time

DEADLINE = 4102444800000


def encode(args):
    msg = bytearray(f"*{len(args)}\r\n".encode())
    for arg in args:
        b = arg if isinstance(arg, bytes) else str(arg).encode()
        msg.extend(f"\u0024{len(b)}\r\n".encode())
        msg.extend(b)
        msg.extend(b"\r\n")
    return msg


class Client:
    def __init__(self, sock):
        self.sock = sock
        self.buf = sock.makefile("rb")

    def read(self):
        line = self.buf.readline()
        if not line.endswith(b"\r\n"):
            raise RuntimeError("incomplete Redis reply")
        tag, v = line[:1], line[1:-2]
        if tag == b"-":
            raise RuntimeError(v.decode(errors="replace"))
        if tag == b"+":
            return v
        if tag == b":":
            return int(v)
        if v == b"-1":
            return None
        if tag == b"$":
            size = int(v)
            reply = self.buf.read(size)
            assert self.buf.read(2) == b"\r\n"
            return reply
        if tag == b"*":
            return [self.read() for _ in range(int(v))]
        raise ValueError("unexpected Redis reply")

    def __call__(self, *args):
        self.sock.sendall(encode(args))
        return self.read()

    def batch(self, commands):
        self.sock.sendall(b"".join(encode(cmd) for cmd in commands))
        for _ in commands:
            self.read()


@contextmanager
def isolated(server, work, extra=()):
    db = work / "db"
    db.mkdir()
    proc = subprocess.Popen([
        str(server.resolve()), "--port", "0", "--unixsocket", "lab.sock",
        "--unixsocketperm", "600", "--dir", str(db), "--dbfilename", "lab.rdb",
        "--appendonly", "no", "--save", "", "--daemonize", "no",
        "--logfile", "redis.log", "--rdbchecksum", "yes", *extra
    ], cwd=db, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(60)
            for _ in range(500):
                if proc.poll() is not None:
                    raise RuntimeError((db / "redis.log").read_text()[-1000:])
                try:
                    sock.connect(str(db / "lab.sock"))
                    break
                except (FileNotFoundError, ConnectionRefusedError):
                    time.sleep(0.02)
            else:
                raise RuntimeError("Redis didn't start")
            cli = Client(sock)
            try:
                assert cli("PING") == b"PONG"
                yield cli
            finally:
                cli.buf.close()
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(8)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def save(cli, work, name):
    assert cli("SAVE") == b"OK"
    path = work / (name + ".rdb")
    shutil.copyfile(work / "db" / "lab.rdb", path)
    return path


def verify(exe, *args, code=0):
    p = subprocess.run([str(exe), *map(str, args), "--json"], text=True,
                       capture_output=True, timeout=120)
    if p.returncode != code:
        raise AssertionError((args, p.returncode, p.stdout[:1800], p.stderr))
    report = json.loads(p.stdout)
    assert report["exit_code"] == code
    assert report["source"]["checksum"] == "verified"
    return report


def common(c, v, expanded):
    threshold = 1 if expanded else 512
    packed = "listpack" if v >= (7, 0) else "ziplist"
    for t in ["hash", "zset"]:
        c("CONFIG", "SET", f"{t}-max-{packed}-entries", threshold)
    c("CONFIG", "SET", "set-max-intset-entries", threshold)
    if v >= (7, 2):
        c("CONFIG", "SET", "set-max-listpack-entries", threshold)
    c("CONFIG", "SET", "stream-node-max-entries", threshold)
    c("CONFIG", "SET", "rdbcompression", "no" if expanded else "yes")
    c("SET", b"\x00\xff", b"payload" * 16000)
    c("SET", "", "")
    c("SET", "counter", -42000)
    c("PEXPIREAT", "counter", DEADLINE)
    c("RPUSH", "ordered", 0, -3, -6000, 80000, -(1 << 30), 1 << 38,
      "line\nbreak", "a" * 135, "b" * 5100, b"\x00", "c" * 9600)
    c("SADD", "ints", 1, -2, 44, 1 << 44)
    c("SADD", "members", "red", "blue", b"\xff", "")
    c("HSET", "map", "a", -2, "z", 12345, b"\xff", b"\x00", "", "")
    c("ZADD", "scores", "-inf", "cold", "2.5", "hot", "+inf", "peak", "0", "")
    c("XADD", "events", "1-4", "x", 3)
    c("XADD", "events", "2-0", "x", 4)
    c("XADD", "events", "3-0", "y", "v", "z", 7)
    c("SELECT", 2)
    c("SET", "counter", "db2")
    c("SELECT", 0)


def specific(c, work, exe, version, expanded):
    # Exercise tombstones, pending entries and consumer groups.
    c("XDEL", "events", "2-0")
    c("XGROUP", "CREATE", "events", "team", "0")
    c("XREADGROUP", "GROUP", "team", "worker", "COUNT", 1, "STREAMS", "events", ">")
    pending = save(c, work, "pending")
    verify(exe, "diff", pending, pending)
    c("XACK", "events", "team", "1-4")
    ack = save(c, work, "acked")
    counts = verify(exe, "diff", pending, ack, code=1)["summary"]["counts"]
    assert counts.get("stream_state_missing", 0) >= 2, counts
    if version < (7, 4):
        return
    args = ("FIELDS", 2, "a", "z")
    assert c("HPEXPIREAT", "map", DEADLINE, *args) == [1, 1]
    assert c("HPEXPIRETIME", "map", *args) == [DEADLINE] * 2
    if version >= (8, 12):
        sargs = ("MEMBERS", 2, "red", "blue")
        assert c("SPEXPIREAT", "members", DEADLINE, *sargs) == [1, 1]
        assert c("SPEXPIRETIME", "members", *sargs) == [DEADLINE] * 2
        c("ARSET", "array", 5, 1, -2, 0.25, "hi", "x" * 80)
        c("HIMPORT", "PREPARE", "shape", "left", "right", "middle")
        c("HIMPORT", "SET", "templated", "shape", "A", "B", "C")
    before = save(c, work, "ttl")
    fields = verify(exe, "scan", before, "--target-redis", "7.2", code=1)
    assert fields["source"]["expiring_fields"] == 2
    assert fields["source"]["expiring_members"] == (2 if version >= (8, 12) else 0)
    verify(exe, "scan", before, "--target-redis", "8.12")
    c("HPERSIST", "map", "FIELDS", 1, "a")
    c("HPEXPIREAT", "map", DEADLINE + 1500, "FIELDS", 1, "z")
    assert c("HPEXPIRETIME", "map", *args) == [-1, DEADLINE + 1500]
    if version >= (8, 12):
        c("SPERSIST", "members", "MEMBERS", 1, "red")
        c("SPEXPIREAT", "members", DEADLINE - 700, "MEMBERS", 1, "blue")
        assert c("SPEXPIRETIME", "members", *sargs) == [-1, DEADLINE - 700]
    after = save(c, work, "adjusted")
    diff = verify(exe, "diff", before, after, "--show-keys", code=1)
    expected = {"field_ttl_removed": 1, "field_ttl_later": 1}
    if version >= (8, 12):
        expected.update(member_ttl_removed=1, member_ttl_earlier=1)
    assert diff["summary"]["counts"] == expected, diff
    shift = next(i for i in diff["summary"]["examples"] if i["code"] == "field_ttl_later")
    assert shift["after_ms"] - shift["before_ms"] == 1500
    if version >= (8, 12):
        # Compare both template representations against a regular hash.
        c("DEL", "templated")
        c("HSET", "templated", "middle", "C", "right", "B", "left", "A")
        verify(exe, "diff", after, save(c, work, "ordinary"))
    print("  TTL", "expanded" if expanded else "compact", expected)


def matrix(exe, servers, root):
    reference = None
    for server in servers:
        ver = subprocess.check_output([str(server), "--version"], text=True)
        name = re.search(r"v=([\d.]+)", ver)[1]
        version = tuple(map(int, name.split(".")[:2]))
        for expanded in [False, True]:
            work = root / (name + ("-expanded" if expanded else "-compact"))
            work.mkdir()
            with isolated(server, work) as c:
                common(c, version, expanded)
                snapshot = save(c, work, "data")
                inv = verify(exe, "scan", snapshot)["source"]
                assert inv["keys"] == 10 and inv["expiring_keys"] == 1, inv
                print(name, "RDB", inv["rdb_version"], *[c("OBJECT", "ENCODING", k).decode()
                      for k in ("map", "ints", "members", "scores")], flush=True)
                if reference is None:
                    reference = snapshot
                verify(exe, "diff", reference, snapshot)
                if version >= (7, 4):
                    assert c("HPEXPIREAT", "map", DEADLINE, "FIELDS", 2, "a", "z") == [1, 1]
                    with_ttl = save(c, work, "field-ttl")
                    loss = verify(exe, "diff", with_ttl, reference, code=1)
                    assert loss["summary"]["counts"] == {"field_ttl_removed": 2}
                    assert c("HPERSIST", "map", "FIELDS", 2, "a", "z") == [1, 1]
                    verify(exe, "diff", snapshot, save(c, work, "reset"))
                specific(c, work, exe, version, expanded)
    print("All Redis matrix checks passed.")


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path)
    ap.add_argument("servers", type=Path, nargs="+")
    ap.add_argument("--keep", type=Path, help="save generated fixtures in this new directory")
    args = ap.parse_args()
    if args.keep:
        args.keep.mkdir(mode=0o700)
        matrix(args.binary.resolve(), args.servers, args.keep.resolve())
    else:
        with tempfile.TemporaryDirectory(prefix="rv-") as tmp:
            matrix(args.binary.resolve(), args.servers, Path(tmp))
