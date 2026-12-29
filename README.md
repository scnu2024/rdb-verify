# rdb-verify

[简体中文](README.zh-CN.md) · [Comparison rules](docs/format.md) · [Validation and benchmark](docs/validation.md) · [CI builds](https://github.com/scnu2024/rdb-verify/actions/workflows/ci.yml)

**Would the same fields still expire after a Redis migration?** Compare two RDB snapshots offline, including absolute expiration times on keys, hash fields and set members. A single Rust executable reads local files without contacting Redis.

Consider a hash where `map.a` and `map.z` expire independently. After moving the values to a server without field expiration support, both fields may become permanent. Comparing exported values alone misses the change. A [reported downgrade limitation](https://github.com/redis/redis/issues/14064#issuecomment-2961134527) motivated this check.

## Try it on two real snapshots

Install from a checkout using stable Rust. The examples use synthetic data saved by Redis, so you can run them without a database.

```sh
git clone https://github.com/scnu2024/rdb-verify.git
cd rdb-verify
cargo install --locked --path .
rdb-verify diff tests/fixtures/field-ttl.rdb tests/fixtures/v7.2.17.rdb --show-keys
```

The last command deliberately exits `1`. Both files have ten keys in two databases. The only differences are these two deadlines.

```text
  field_ttl_removed  db=0 hash key="text:map" part="text:a" before_ms=4102444800000
  field_ttl_removed  db=0 hash key="text:map" part="text:z" before_ms=4102444800000
```

Now compare the same source with an uncompressed version using different container encodings. This returns `0`.

```sh
rdb-verify diff tests/fixtures/field-ttl.rdb tests/fixtures/field-ttl-expanded.rdb
```

## Before and after a migration

| Question | Command |
| :--- | :--- |
| Which hashes and sets have expiring subkeys? | `rdb-verify scan source.rdb` |
| Would a logical move to Redis 7.2 lose expiration features? | `rdb-verify scan source.rdb --target-redis 7.2` |
| Did keys, values, types, members or deadlines change? | `rdb-verify diff source.rdb destination.rdb` |
| Can CI store every finding and show a small summary? | `rdb-verify diff a.rdb b.rdb --json --limit 5 --events findings.jsonl` |
| Which missing items had already reached their deadlines at cutover? | `rdb-verify diff a.rdb b.rdb --as-of-ms 1790000000000` |
| Can two existing deadlines drift by up to 50 ms? | `rdb-verify diff a.rdb b.rdb --tolerance-ms 50` |

`--target-redis` checks expiration features only. It does not predict whether a server can load a particular RDB format directly. Hash field expiration arrived in [Redis 7.4](https://redis.io/docs/latest/commands/hpexpiretime/), set member expiration in [Redis 8.12](https://github.com/redis/redis/blob/8.12.2/src/commands/spexpireat.json).

By default, every missing item counts as a change. An explicit `--as-of-ms` cutoff can reclassify a missing source record as elapsed. This says that its deadline passed. It cannot establish why the record disappeared. Choose a time that represents the destination snapshot. Both present records are still compared, and a missing deadline always counts as a change.

## Interpreting results

| Exit | Status | Meaning |
| ---: | :--- | :--- |
| `0` | `ok` or `match` | Completed within the selected comparison policy |
| `1` | `risk` or `different` | Unsupported target expiration feature or detected differences |
| `2` | `error` | Invalid arguments, malformed data, bad checksum, resource limit or I/O failure |
| `3` | `incomplete` | Some data could not be verified, including a disabled checksum without explicit opt-in |

**Always check the exit code.** Incomplete verification takes precedence over a known difference. CRC64 is checked through the EOF opcode. A zero trailer requires `--allow-unchecked` to accept it. A checksum mismatch always fails.

- Names default to stable, truncated BLAKE3 identifiers. They are linkable across runs. `--show-keys` reveals keys and component names, including set members. String payloads, hash values and function source are kept out of reports.
- `--limit` controls the preview only. Use `--limit 0` for counts. `--events` writes all findings to a new file as JSON Lines, including informational findings. Existing files are protected.
- Comparison uses exact bytes for ordinary values and normalizes Redis storage encodings. Lists use positions, sets use membership, sorted sets use member scores, and Streams include live entries and persisted consumer state.
- `--memory-mib` sets the sort chunk budget. The default is 32 MiB. `--temp-dir` selects scratch space. **Temporary runs contain raw data.** Use a trusted local volume with space for merge passes. A very large individual record, packed object or merge buffer can exceed the chunk budget. `--max-blob-mib` defaults to 512.

## Scope and measurements

The decoder accepts standalone Redis RDB headers v5 through v17. The [support table](docs/format.md) lists specific encodings and limits. Module values, module metadata, native Roaring bitmaps and unknown formats cannot receive a clean verdict. AOF files and live servers are out of scope. This compares saved states and cannot prove consistency while writes continue.

In a [local benchmark](docs/validation.md), each snapshot held 250,000 strings plus one 250,000-field hash. With an 8 MiB chunk target, median peak RSS was **14.27 MiB** and median elapsed time was **0.627 s**. All seven planted differences were found. The benchmark records scratch writes, input sizes and every sample.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --release --locked
```

[Validation instructions](docs/validation.md) include live Redis generators and a reproducible benchmark. The crate also exposes `verify`, `Operation` and `Options` for local Rust callers.

## Origins

An independent Rust reimplementation of the snapshot comparison workflow from [redis-rdb-tools](https://github.com/sripathikrishnan/redis-rdb-tools), with expiration preflight, binary-safe external sorting and explicit incomplete results. The [rdb Rust library](https://github.com/bimtauer/rdb-rs/tree/fcee351a2aca0fd75ffbb358c9e97dde295366e4) documents a field-expiration reporting gap. [Redis serialization sources](https://github.com/redis/redis/blob/8.12.2/src/rdb.c) and real snapshots were used as format references. No Redis server or third-party decoder source is bundled. Independent project, unaffiliated with Redis.

[MIT license](LICENSE)
