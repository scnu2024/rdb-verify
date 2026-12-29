# What is compared

[Quick start](../README.md) · [Tests](validation.md)

## Identity and ordering

Comparison is directional. The first input represents the source. The second represents the destination. Each key has one header identified by database number and raw key bytes. Its components have a third identity such as a field name, member or list position. An empty field and the key header are separate identities. Duplicate identities in one input are errors, including duplicates that occur in separate sort runs.

Rows from both snapshots are sorted together. This normalizes unordered collections and keeps the headers before their components. A missing key produces one finding, even for a million-field hash. A type change suppresses child comparisons, while a change to the key's expiration is reported separately. Multiple findings for the same field are possible, for example a changed value and a removed deadline.

For ordinary strings, fields, and members the comparison uses byte equality. Report identifiers are derived only after comparison. The first 128 bits of BLAKE3 are used for display by default. Identical names remain linkable and guessable. With `--show-keys` valid UTF-8 names have the `text:` prefix, other bytes use `hex:`. Function bodies are always masked.

## RDB coverage

See [operations](operations.md) for online evidence, AOF history comparisons, TLS, limits and cancellation. The accepted standalone header range is `REDIS0005` through `REDIS0017`. This is an encoding-based reader. It checks lengths, selected container invariants, EOF, CRC64 and duplicate identities. It does not implement every invariant of Redis's own loader. See the [tested releases](validation.md).

| Data | Supported storage forms | Logical comparison |
| :--- | :--- | :--- |
| String | Plain, encoded integers, LZF | Bytes, including embedded NUL and invalid UTF-8 |
| List | Legacy, ziplist, quicklist, quicklist 2 packed and plain nodes | Ordered elements by zero-based index |
| Set | Hashtable, intset, listpack, expiring listpack and metadata | Member bytes and absolute member deadlines |
| Sorted set | Text or binary double, ziplist, listpack | Member and numerical score, including infinities. Signed zeros normalize together. NaN is invalid. |
| Hash | Hashtable, zipmap, ziplist, listpack, field expiration encodings 22 to 25, template references 30 and 32 | Field names, values and absolute field deadlines |
| Stream | Encodings 15, 19, 21, 26, 27 | Live entry IDs, ordered field/value pairs, last ID, deletion watermark, entries-added counter, group cursors, pending entries, consumers and IDMP state |
| Sparse array | Encoding 28 | Index, logical scalar tag and value, insert cursor |
| Functions | Function2 libraries with a `#!` header | Exact set of serialized source programs. Code is never executed. A source edit appears as removal and addition. |
| Native bitmap | Roaring64 portable array, run and bitset containers | Logical byte length and actual bits grouped by 65,536-bit block. High offsets remain sparse. |
| RedisJSON | `ReJSON-RL` encodings 3 and 4 | Object fields sorted by name, array order preserved, JSON text and CBOR normalized |
| Other modules | Framed module records, global AUX before/after phases, key metadata | Compared at typed serialization level. Strict policy exits 3 unless a native decoder covers them. |
| GCRA | Version-specific numeric encoding | Stored theoretical arrival time |
| Metadata | Per-key expiration in seconds or milliseconds, no-eviction flag, database selectors and template definitions | Absolute milliseconds and no-eviction flag. Physical LRU/LFU, server AUX metadata, slot and table sizing hints are excluded from equality. |

Stream node boundaries and deleted entry payloads are ignored. Stream metadata still matters, including delivery times and consumer timestamps. An old stream lacking a deletion watermark is interpreted as having a zero watermark and entries-added equal to its live length. Missing consumer active time defaults to seen time. Old streams without IDMP use Redis defaults of 100 seconds and 100 entries and zero counters. Missing group read offsets can cause metadata differences across releases. State observations made at different times may be real differences unrelated to migration.

The reader expects little-endian timestamps for legacy snapshots produced before Redis 5. Standalone RDB commands require regular files. Use `aof` for a log with a trailing command stream. Inputs are checked for replacement and size or modification changes. Provide immutable copies because metadata checks cannot detect every possible concurrent edit.

### Module comparison policy

`--modules strict` is the default. RedisJSON documents up to 4 MiB of encoded document data use a native decoder. It preserves integer and floating-point distinctions, signed floating-point zeros and array order. Object field order is normalized. The v4 decoder recognizes the little-endian typed arrays used by the [ijson encoder](https://github.com/RedisJSON/ijson/blob/edef94dd7f18ec898a75cec95f55b2631d8ec73c/src/cbor.rs) including bfloat16. See [RFC 8746](https://www.rfc-editor.org/rfc/rfc8746.html). This is JSON content equality. It intentionally ignores physical vector storage. Malformed documents, duplicate keys, excessive nesting and unsupported tags cannot pass.

Private modules are never executed. The decoder keeps the module type ID, encoding version and ordered typed primitives. Strings are decompressed and integer-encoded strings are normalized. Binary floating-point records retain their bits. Module AUX is identified by type and before/after phase. Metadata classes on keys use a separate identity space from ordinary hash fields, even when their names are equal.

Use `--modules serialized` only where typed persisted equality is the desired contract. It accepts framed records without an application-specific decoder, including RedisJSON encodings outside the native version or size bounds. Native decoding still applies where available. An unsupported framing opcode always stops the read. Module-internal semantics, external dependencies, runtime state and side effects are outside the contract.

Native bitmap comparisons validate bucket order, headers, offsets, cardinalities, run boundaries and highest set bit. The implementation does not materialize a byte vector the size of the highest set bit. See [RoaringFormatSpec](https://github.com/RoaringBitmap/RoaringFormatSpec) and the [Redis implementation](https://github.com/redis/redis/blob/8.12.2/src/bitroar.c). Redis strings and native bitmaps have distinct types.

### Incomplete and invalid results

* Strict mode flags unhandled module semantics, module AUX and key metadata. Unrecognized function bodies always produce `incomplete`. Known framing is consumed so the rest of the file can be examined. A report can contain useful findings and still exit 3.
* Unknown opcodes and unsupported versions stop decoding. The tool does not guess where an unknown payload ends. The JSON error envelope gives `status`, `exit_code`, `format_version` and `error`.
* CRC64 covers the original bytes through EOF, including compressed bytes. A missing trailer, mismatch or trailing bytes are errors. A zero trailer means checksum verification was disabled at save time. `--allow-unchecked` accepts that condition alone.
* Truncated inputs, duplicate records, resource limits and I/O failures return 2. No events file is persisted when decoding or comparison fails. Once a complete event stream has been written, a later stdout failure cannot retract it. Command-line usage errors are printed to stderr by the argument parser.

## Deadlines

Uncompressed metadata hashes and sets store a base timestamp and relative offsets. A zero offset denotes a persistent field or member. A nonzero offset decodes to `base + offset - 1`. Expiring listpacks store absolute timestamps directly. Their leading scheduling hint is not used to compute per-item deadlines.

`diff` compares stored values by default. `--tolerance-ms N` only applies to two present deadlines. It never hides an expiration being set or removed. `delta_ms` is the destination deadline minus the source deadline.

| Source-only record | Default | With an explicit `--as-of-ms T` |
| :--- | :--- | :--- |
| Persistent | Missing, change | Missing, change |
| Expiring | Missing with uncertain expiration, change | Informational if deadline ≤ T, otherwise missing |
| Hash or set where all members expire | Uncertain if a deadline can be inferred | Informational if the last member has expired by T or the key deadline has passed |

A missing container's effective deadline is the earlier of its own deadline and the last member deadline if every member expires. A derived elapsed deadline is identified by `key_all_members_elapsed`. The cutoff does not remove destination-only rows or change comparisons between present rows. No system clock is consulted. The tool cannot determine the cause of a deletion.

`scan --target-redis MAJOR.MINOR` evaluates expiration semantics for a logical migration. It flags hash field deadlines before 7.4 and set member deadlines before 8.12. It makes no assertion about the target RDB loader, migration client behavior, module versions, or support for other data types on the target.

## Machine output

`--json` emits one format-version-1 report. A successful decode includes `source`, optionally `destination`, the selected comparison policy, `summary`, `sort` and `incomplete_reasons`. Per-snapshot inventories include key counts by type and database, the RDB format, checksum status and available server metadata. `summary.changes` counts actionable events, not distinct keys. `notices` includes elapsed items or informational inventory records. `tolerated_deadlines` counts nonzero shifts accepted by policy.

`--events FILE` stages the full event stream privately in the destination directory and persists it without overwriting another file. No header is emitted. Each JSON line has a code, severity, database, key identifier, kind, optional part, optional type transition, and before/after times. Database is null for global function libraries and module AUX. Scan events use the source time. Missing or inapplicable times are null. Treat the summary and exit status as authoritative.

Typical codes include `key_missing`, `key_added`, `type_changed`, `field_value_changed`, `field_ttl_removed`, `member_ttl_earlier`, `score_changed`, `element_value_changed` and `stream_state_missing`. A sorted-set member can itself contain business data. Opt into displaying names only in a trusted environment.

## Resource model

The sorter fills one chunk, reuses its backing allocation and spills sorted runs into a temporary directory when needed. Twelve runs at a level trigger an intermediate merge. The final merge reads at most twelve input files at a time. Comparisons use the current key and matching components without accumulating all fields of a large hashtable. Temporary data contains raw payload bytes. The directory is restricted to mode 0700 on Unix. Run digests are checked against the values held in memory. Use `--max-scratch-mib` to bound cumulative run writes per attempt. Ordinary completion and error returns clean it up. Forced termination can leave files behind.

`--memory-mib` sets the chunk target. Heap capacity, allocator behavior, a single decoded blob, stream dictionaries, templates, preview examples and one head per active run can add to peak RSS. Very long key names are repeated across component records. Reserve enough space for sort runs, intermediate passes and any event file. `sort.bytes_written` reports cumulative run writes, not peak disk usage. `--max-blob-mib` also caps the cumulative template-name allocation estimate.

## Format references

- [Redis 7.4 hash field serialization](https://github.com/redis/redis/blob/7.4.12/src/rdb.c#L944-L1012)
- [Redis 8.12 type tags](https://github.com/redis/redis/blob/8.12.2/src/rdb.h) and [object serialization](https://github.com/redis/redis/blob/8.12.2/src/rdb.c)
- [Listpack encoding](https://github.com/redis/redis/blob/7.4.12/src/listpack.c), [legacy ziplist encoding](https://github.com/redis/redis/blob/7.4.12/src/ziplist.c) and [stream entry layout](https://github.com/redis/redis/blob/8.12.2/src/t_stream.c)
- [Redis CRC64 check vector](https://github.com/redis/redis/blob/7.4.12/src/crc64.c)
