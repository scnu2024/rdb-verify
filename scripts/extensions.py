"""Exercise native bitmaps, two official test modules and per-key metadata.
Only a newly created Unix-socket instance loads the supplied Redis test modules.
"""
from pathlib import Path
import argparse
import tempfile

from redis_matrix import isolated, save, verify


def populate(c):
    c("CONFIG", "SET", "bitmap-default-roaring", "yes")
    c("CONFIG", "SET", "proto-max-bulk-len", 536880000)
    for pos in [0, 3, 7, 65536, (1 << 32) + 43, (1 << 32) + 65536]:
        c("SETBIT", "sparse", pos, 1)
    assert c("BITCOUNT", "sparse") == 6
    c.batch([("SETBIT", "dense", i * 3, 1) for i in range(5500)])
    c.batch([("SETBIT", "run", i, 1) for i in range(5500)])
    c("SETBIT", "trailing", 7, 1)
    c("TESTRDB.SET.KEY", "custom", "alpha" * 500)
    c("TESTRDB.SET.BEFORE", "before")
    c("TESTRDB.SET.AFTER", "after")
    c("DEBUG", "ENABLE-KEYMETA-RUNTIME-REGISTRATION", 1)
    c("KEYMETA.REGISTER", "LAB1", 1, "RDBLOAD:RDBSAVE")
    c("HSET", "record", "LAB1", "ordinary-field")
    c("KEYMETA.SET", "LAB1", "record", "first")


def change(c):
    c("SETBIT", "sparse", (1 << 32) + 45, 1)
    c("SETBIT", "dense", 99, 0)
    c("SETBIT", "run", 12, 0)
    c("SETBIT", "trailing", 100000, 0)
    # Recreate the synthetic object in this private test DB.
    c("DEL", "custom")
    c("TESTRDB.SET.KEY", "custom", "beta")
    c("TESTRDB.SET.BEFORE", "different")
    c("TESTRDB.SET.AFTER", "different")
    c("KEYMETA.SET", "LAB1", "record", "second")


def modules(root):
    directory = root.resolve() / "tests/modules"
    return ["--enable-debug-command", "local", "--loadmodule", str(directory/"testrdb.so"), "6",
            "--loadmodule", str(directory/"test_keymeta.so")]


def check(binary, root, workspace):
    with isolated(root/"src/redis-server", workspace, modules(root)) as c:
        populate(c)
        base = save(c, workspace, "extensions")
        c("CONFIG", "SET", "rdbcompression", "no")
        plain = save(c, workspace, "plain")
        change(c)
        changed = save(c, workspace, "changed")
        assert c("GETBIT", "sparse", (1 << 32) + 45) == 1
        assert c("BITCOUNT", "run") == 5499
        assert c("BITCOUNT", "dense") == 5499
        assert c("KEYMETA.GET", "LAB1", "record") == b"second"
    opts = ("--modules", "serialized")
    verify(binary, "scan", base, code=3)
    inv = verify(binary, "scan", base, *opts)["source"]
    assert inv["module_aux_records"] == 2 and inv["metadata_classes"] == 1, inv
    assert inv["by_type"]["bitmap"] == 4
    verify(binary, "diff", base, plain, *opts)
    diff = verify(binary, "diff", base, changed, *opts, code=1)
    expected = {"bitmap_length_changed": 1, "bitmap_block_changed": 3,
                "module_payload_changed": 1, "module_aux_changed": 2,
                "key_metadata_changed": 1}
    assert diff["summary"]["counts"] == expected, diff
    print("Extensions passed", expected)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path)
    ap.add_argument("redis_root", type=Path)
    ap.add_argument("--keep", type=Path)
    args = ap.parse_args()
    if args.keep:
        args.keep.mkdir(mode=0o700)
        check(args.binary, args.redis_root, args.keep.resolve())
    else:
        with tempfile.TemporaryDirectory(prefix="rv-") as tmp:
            check(args.binary, args.redis_root, Path(tmp))
