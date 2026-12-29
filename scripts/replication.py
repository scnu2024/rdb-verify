"""Loopback-only primary/replica test with a disposable CA and mandatory mTLS.

Requires a Redis 7+ server built with TLS, OpenSSL 3 and Python 3.
The instances expose only the mutual TLS listener and a private control socket.
"""
import argparse
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

from integration import server, check
from redis_matrix import DEADLINE


def certificates(work, openssl):
    def run(*args):
        subprocess.run([str(openssl), *args], cwd=work, check=True, capture_output=True, timeout=30)
    run("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=temporary-test-root", "-addext", "basicConstraints=critical,CA:TRUE",
        "-keyout", "ca.key", "-out", "ca.crt")
    for i, purpose in enumerate(["server", "client"], 1):
        run("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=" + purpose,
            "-keyout", purpose + ".key", "-out", purpose + ".csr")
        (work / "usage").write_text("subjectAltName=IP:127.0.0.1\n"
                                    "basicConstraints=critical,CA:FALSE\n"
                                    "extendedKeyUsage=serverAuth,clientAuth\n")
        run("x509", "-req", "-in", purpose + ".csr", "-CA", "ca.crt", "-CAkey", "ca.key",
            "-set_serial", str(i), "-days", "1", "-extfile", "usage", "-out", purpose + ".crt")


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def exercise(binary, redis_server, work):
    def options(n):
        return ["--bind", "127.0.0.1", "--tls-port", str(n),
                "--tls-auth-clients", "yes", "--tls-replication", "yes",
                "--tls-cert-file", str(work/"server.crt"),
                "--tls-key-file", str(work/"server.key"),
                "--tls-ca-cert-file", str(work/"ca.crt"),
                "--repl-diskless-sync-delay", "0"]

    master = port()
    with server(work, "primary", redis_server, options(master)) as (c, _):
        c("SET", "name", "first")
        c("HSET", "record", "a", "1", "b", "2")
        c("PEXPIREAT", "name", DEADLINE)
        replica = port()
        replica_opts = options(replica) + ["--replicaof", "127.0.0.1", str(master)]
        with server(work, "replica", redis_server, replica_opts) as (d, _):
            for _ in range(500):
                if b"master_link_status:up" in d("INFO", "replication"):
                    break
                time.sleep(0.02)
            assert d("GET", "name") == b"first"
            urls = [f"rediss://127.0.0.1:{p}" for p in (master, replica)]
            ca = ["--ca-cert", work/"ca.crt"]
            client = ["--client-cert", work/"client.crt", "--client-key", work/"client.key"]
            check(binary, "live", *urls, *ca, code=2)
            check(binary, "live", *urls, *client, code=2)
            check(binary, "live", f"rediss://localhost:{master}", urls[1], *ca, *client, code=2)
            check(binary, "live", *reversed(urls), *ca, *client, "--require-replica", code=3)
            for value in [b"initial", b"changed"]:
                c("SET", "name", value, "KEEPTTL")
                assert c("WAIT", 1, 3000) >= 1
                result = check(binary, "live", *urls, *ca, *client, "--require-replica", "--attempts", 4)
                evidence = result["live"]
                assert evidence["source_offset"] == evidence["destination_offset"]
                assert result["source"]["expiring_keys"] == 1 and result["destination"]["keys"] == 2
                print("Matched at an aligned replication offset", evidence["source_offset"])
            print("Verified mTLS, untrusted CA, client certificate requirement, hostname mismatch and role reversal")


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path)
    ap.add_argument("redis_server", type=Path)
    ap.add_argument("--openssl", default="openssl")
    opt = ap.parse_args()
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="rv-tls-") as tmp:
        directory = Path(tmp)
        certificates(directory, opt.openssl)
        exercise(opt.binary.resolve(), opt.redis_server.resolve(), directory)
