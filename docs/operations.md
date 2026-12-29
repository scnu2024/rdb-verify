# Running rdb-verify 0.2

[Quick start](../README.md) · [Format rules](format.md) · [Evidence and test commands](validation.md)

## Choose a check

| Goal | Command | What a clean result establishes |
| :--- | :--- | :--- |
| Check field and member expiration support before a logical migration | `scan before.rdb --target-redis 7.2` | No detected deadline uses a feature missing from that target. This is not a direct RDB loader compatibility test. |
| Compare immutable backups | `diff before.rdb after.rdb` | Equal covered data under the requested policy |
| Verify a quiet cutover window | `live SOURCE DESTINATION` | Equal selected keyspaces and function libraries during overlapping observation windows with unchanged guards |
| Check a primary and replica | `live PRIMARY REPLICA --require-replica` | Also checks roles, replication ID and offset at both boundaries |
| Inspect an append-only backup | `aof appendonly.aof.manifest` | Valid framing, transaction boundaries, available checksums and a readable base in the supported scope |
| Compare log backups | `aof left.manifest --compare right.manifest` | Equivalent RDB bases and matching ordered command history, excluding timestamp annotations |

Always gate on the **exit code**. Process exit 0 means the requested check passed, 1 means a difference or a target feature risk, 2 means invalid data, invocation, transport or I/O failure, 3 means incomplete evidence, and 130 means a cooperative interrupt. Automatic retries are limited to unstable observations. A known difference in a partially supported snapshot still exits 3.

## Suggested rollout

1. Take immutable copies of both backups. Use the same logical cutover point and document any intentional transformations, database remapping and expiration policies. Run a strict offline diff first. If the source is actively changing, coordinate an application write barrier or use aligned immutable backups.
2. Test on a representative staging subset including the largest keys, modules, several databases and short deadlines. Record Redis latency, CPU, I/O, peak RSS and free scratch space. Start with a single in-flight read transaction and a pause between pages.
3. Treat an unexpected difference, an incomplete report or a resource failure as a stop condition. Preserve input copies and results. Investigate with an authorized operator before proceeding. The verifier never repairs a file or fails over an instance.
4. Recheck after cutover, separately testing writes, read paths, replication health and application invariants. A successful verification cannot establish future equality or continuous correctness under concurrent writes.

## Live mode

```sh
rdb-verify live unix:///run/redis/source.sock unix:///run/redis/destination.sock \
  --pipeline 1 --scan-count 64 --pause-ms 10 --attempts 3 --json
```

For a remote primary and its replica, supply the two passwords using a secret manager that sets environment variables. Arguments name variables. They never contain the passwords themselves.

```sh
rdb-verify live rediss://primary.example.org:6379 rediss://replica.example.org:6379 \
  --source-user verifier --source-password-env SOURCE_REDIS_PASSWORD \
  --destination-user verifier --destination-password-env DEST_REDIS_PASSWORD \
  --ca-cert /run/secrets/redis-ca.pem --require-replica \
  --max-seconds 300 --timeout-ms 5000 --attempts 3 --json
```

* Use `rediss://host:port` for remote hosts. TLS checks the certificate chain and server name. The default roots are bundled WebPKI roots. `--ca-cert` supplies a replacement PEM trust bundle. Use `--client-cert` and `--client-key` together for mutual TLS. Both TLS endpoints use the same trust and client identity settings. No insecure bypass is provided.
* `redis://127.0.0.1:6379` and `redis://[::1]:6379` are supported for local testing. Every resolved address must be loopback for plaintext TCP. Unix sockets require absolute paths on Unix. URL credentials, database paths and query strings are rejected. Avoid passwords anywhere in shell arguments or CI output.
* Use an existing least-privileged, read-only account. The following Redis ACL permissions were exercised with a disposable user. Have the operator grant access out of band, scoped to the intended environment. `~*` allows reading the entire keyspace and must be treated as sensitive. Redis ACLs do not enforce a database boundary for `--db`.

```text
~* +info +scan +select +dbsize +multi +exec +dump +pexpiretime +function|dump
```

The client sends `AUTH` only when credentials are configured. There are no application writes, scripts, replication subscriptions, write pauses or configuration commands. Server bookkeeping, access timestamps, counters and lazy expiration can still change on reads. `DUMP` serializes the entire value on the server. A single large key or a slow module can consume significant CPU and block requests. Prefer a replica when feasible. A client timeout cannot cancel work already running on Redis.

### What is sampled

The client opens two connections to distinct standalone Redis 7+ processes. It reads `INFO` before capturing either side. It obtains function libraries with `FUNCTION DUMP`, walks all active databases or the requested `--db`, and pairs `DUMP` with `PEXPIRETIME` in one read-only `MULTI`/`EXEC` per key. It verifies each DUMP footer, checks observed counts against the initial keyspace and `DBSIZE`, then reads destination and source `INFO` in reverse order.

A change in process identity, role, replication history, offset, save counters, dirty count, expiration/eviction counters or key counts invalidates the observation. A backward clock, a missing scanned key or a captured deadline reached by the end of the window also prevents a pass. An unstable attempt discards all rows before retrying. A duplicate identity cannot yield a clean verdict. The JSON `live` section records window times, offsets and attempt count. These are server-local wall-clock readings. Monitor clock synchronization separately.

`--require-replica` additionally requires a primary followed by a connected, synchronized replica in the same replication history at equal offsets. Replication heartbeats, background saves and unrelated writes can make a run inconclusive. A busy or very large system may never supply a stable window. This method cannot detect every mutation, including hidden module-internal changes that do not affect Redis's observable counters. Use coordinated snapshots for stronger evidence.

Live scope includes selected keys, values, absolute deadlines and global function libraries. `--db` narrows keys only. Per-key module metadata is covered if returned in `DUMP`. Global module AUX, no-eviction attributes omitted by DUMP, server configuration and ACLs require separate checks. Cluster nodes, proxies lacking the required INFO fields, and disconnected replicas are outside this mode.

| Flag | Default | Effect |
| :--- | ---: | :--- |
| `--scan-count` | 128 | SCAN hint, Redis may return a different number of keys |
| `--pipeline` | 4 | Read transactions per request batch, range 1 to 64 |
| `--pause-ms` | 0 | Delay between SCAN pages |
| `--timeout-ms` | 5000 | DNS and socket operation timeout |
| `--max-seconds` | 300 | Capture budget across attempts, excludes the local merge. Checked at I/O and page boundaries, so in-flight work may overrun. |
| `--attempts` | 2 | Maximum full captures, 1 to 100 |
| `--retry-ms` | 250 | Delay after detected drift |
| `--max-blob-mib` | 512 | Also bounds individual Redis replies, including protocol bookkeeping |

## AOF mode

Supply a single RESP AOF, an RDB preamble followed by RESP, or a multipart Redis `.manifest`. Use a frozen copy of the complete directory. The reader follows the active base and incremental segments in sequence and ignores history entries. It requires plain filenames with ASCII letters, digits, dots, underscores or hyphens. Paths, symlinks, repeated names, nonconsecutive active incremental sequences, missing segments and malformed manifest entries are rejected. A manifest is limited to 8 MiB and 4 KiB per line.

Checks include RESP array and bulk-string framing, binary arguments, `#TS:` annotations, SELECT database identifiers, complete MULTI/EXEC transactions, RDB base integrity and CRCs for RESTORE and FUNCTION RESTORE payloads. Errors in a command identify its byte offset and the previous complete boundary in that segment. Boundaries are diagnostic hints. No file is truncated or repaired.

`--compare` uses the RDB comparator for base data and a length-delimited BLAKE3 digest of the ordered command records. The command name is case-normalized, arguments are exact and timestamp annotations are excluded. Base presence matters. `same_history` is a history comparison. Different logs can yield identical state. A structurally valid log may still contain commands that a particular Redis version, ACL or module cannot execute. This tool never executes commands from a file. For final state, compare two independently restored and isolated instances or their saved RDBs. Only restore trusted backups with appropriate containment.

## Data handling and interruption

Place scratch files on a private volume. `--max-scratch-mib` bounds cumulative bytes written to runs per attempt, including intermediate merges. Zero forbids spills. The budget excludes final event files. BLAKE3 digests kept in memory detect altered sort runs before a report can be committed. Raw temporary contents are not encrypted by the tool. Names are stable, guessable identifiers unless explicitly revealed. Keep reports private.

Cooperative Ctrl+C and supported termination signals release temporary files and exit 130. A blocked operation may finish first. A forced kill, power failure or OS crash can leave a private temporary directory. Inspect it before cleanup. Always check the exit status even if a report exists.
