# Verification and reproduction

[Quick start](../README.md) · [Comparison rules](format.md) · [Measured samples](benchmark.json)

## Offline tests

Run from the repository root with stable Rust. Once Cargo has fetched the dependencies, the Rust tests operate on local data only.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --release --locked
```

The tests exercise the actual CLI and public library. They include every truncated prefix of a real fixture, CRC failures, disabled checksum policy, duplicate identities across runs, scratch cleanup, hidden payloads, cutoff rules, multi-pass sorting and comparisons across five RDB versions. The [fixtures](../tests/fixtures) contain generated data only. No production backup is needed.

## Real Redis matrix

The [matrix script](../scripts/redis_matrix.py) uses Python's standard library to start each supplied Redis executable in a fresh local directory with TCP disabled. It communicates only over that directory's Unix socket and stops the process on exit. It does not load an existing database. Use trusted Redis executables. Keep the temporary path short enough for Unix sockets.

The local validation on 2026-12-29 used the following official tarballs, verified against [Redis release hashes](https://github.com/redis/redis-hashes/blob/master/README).

| Redis release | Observed RDB version | Source SHA-256 |
| :--- | ---: | :--- |
| [6.2.24](https://download.redis.io/releases/redis-6.2.24.tar.gz) | 9 | `c3f112749c7cb108597713469cc9beed305e91f036fba313ce8dcbad829f5821` |
| [7.2.17](https://download.redis.io/releases/redis-7.2.17.tar.gz) | 11 | `07c679c013fd82513299733bddf91999bbbc830351ec9ea985a533b09a595d76` |
| [7.4.12](https://download.redis.io/releases/redis-7.4.12.tar.gz) | 12 | `56588ee1648539556f2b6cf4e873e3734afbbe40fa952fec2fcd6b6d7dae2924` |
| [8.6.10](https://download.redis.io/releases/redis-8.6.10.tar.gz) | 13 | `49cdc72943ffff6229f3ece48e5644f1569349501a91cefa90dca369ef6c7f28` |
| [8.12.2](https://download.redis.io/releases/redis-8.12.2.tar.gz) | 17 | `4e8d8d5d9922eff2357a1c091bf1dc88438c3cded5dd1a826b38d0a8dd667c00` |

Each release ran with both compact and expanded data structures. To run locally, build Redis in separate directories and pass the resulting server paths. One server suffices for a smoke test. This example assumes the extracted sources live one level above the repository.

```sh
for v in 6.2.24 7.2.17 7.4.12 8.6.10 8.12.2; do
  make -C "../redis-$v" -j4 MALLOC=libc OPTIMIZATION=-O1 redis-server
done
python3 scripts/redis_matrix.py target/release/rdb-verify \
  ../redis-6.2.24/src/redis-server ../redis-7.2.17/src/redis-server \
  ../redis-7.4.12/src/redis-server ../redis-8.6.10/src/redis-server \
  ../redis-8.12.2/src/redis-server
```

[Matrix output](redis-matrix.txt) records the selected physical encodings. The same ten keys across two DBs compared equal across the matrix. Data included empty and binary keys, LZF, integer and large inline strings, lists, sets, hashes, sorted sets and Streams split at different node boundaries.

For Redis 7.4 and later, the harness checks hash deadline assignments and removals against `HPEXPIRETIME`. Redis 8.12 also checks `SPEXPIRETIME` and template-backed hashes. Pending delivery state is checked before and after acknowledging one stream entry. The comparison to an older snapshot models missing expiration metadata. No actual production upgrade or downgrade was executed.

### Fixture map

* `v*.rdb` are the common compact snapshots. `field-ttl.rdb` and `field-ttl-expanded.rdb` contain those data with two extra field deadlines in Redis 7.4.12. Compare them against `v7.2.17.rdb` to see just those two differences.
* `pending.rdb` and `acked.rdb` come from Redis 8.12.2 before and after stream acknowledgement. `modern-ttl.rdb`, `modern-adjusted.rdb` and `modern-ordinary.rdb` exercise field and set expiration, a sparse array and a template hash converted to an ordinary hash.
* `base.rdb`, `offset.rdb`, `persistent.rdb` and `restored.rdb` are small, independent Redis 7.4.12 controls. A two-field and a three-field hash straddle the listpack threshold of two. Their `f1` fields start at 4102444800000 ms, shift by 1500 ms, become persistent, and return to their initial deadlines. `f2` stays fixed and `f3` is persistent where present.

With `--keep NEW_DIRECTORY` the matrix preserves its generated snapshots for inspection. Raw files can vary in timestamp, memory metadata and iteration order.

## Benchmark

Each RDB contains 250,000 string keys and one large hash with 250,000 fields. Both RDBs together yield 1,000,002 sortable records. A deliberately added key, missing key, changed value, earlier key deadline, removed field deadline, later field deadline and changed field value must all be found on every run.

```sh
python3 scripts/benchmark.py target/release/rdb-verify ../redis-7.4.12/src/redis-server
```

Measured on one Apple Silicon Mac, stable Rust 1.101.0, Redis 7.4.12, release profile. The [harness](../scripts/benchmark.py) excludes snapshot generation and one warmup per budget, alternates the order, checks each JSON report and measures the entire child process with `wait4`. The two files totaled 22,611,363 bytes. The [raw samples](benchmark.json) are machine-specific, not a performance guarantee.

| Chunk target | Median elapsed | Median peak RSS | Initial runs | Cumulative scratch writes |
| ---: | ---: | ---: | ---: | ---: |
| 8 MiB | 0.6267 s | 14.27 MiB | 15 | 116,411,944 bytes |
| 32 MiB | 0.4825 s | 42.19 MiB | 4 | 64,611,209 bytes |

Reducing the chunk size trades scratch writes for memory. Large individual values, longer names, filesystem speed, cache state and change density can affect results. Scratch files are checked for cleanup after each run.

## Upstream context

The comparison workflow was inspired by [redis-rdb-tools](https://github.com/sripathikrishnan/redis-rdb-tools/blob/548b11ec3c81a603f5b321228d07a61a0b940159/rdbtools/callbacks.py#L273-L341) and field expiration behavior was cross-checked using [rdb-rs public test dumps](https://github.com/bimtauer/rdb-rs/tree/fcee351a2aca0fd75ffbb358c9e97dde295366e4/tests/dumps). Their `redis_7_4_all_types.rdb` and `redis_8_6_all_types.rdb` encode different deadlines for `hfe_small.f1`, 2,219 ms apart. The latter also contains a module payload and correctly produces an incomplete verdict. Those files are independent samples, not a migration pair. They are not redistributed here.
