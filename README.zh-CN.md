# rdb-verify

[English](README.md) · [上线检查清单](docs/operations.md) · [比较规则](docs/format.md) · [测试与性能记录](docs/validation.md) · [CI 构建](https://github.com/scnu2024/rdb-verify/actions/workflows/ci.yml)

**迁移前后键值相同，原本会过期的字段还会按时删除吗？**

`rdb-verify` 是一个 Rust 命令行工具，离线读取 Redis 的 RDB 快照，核对数据库编号、键、类型、值以及键、哈希字段、集合成员的绝对过期时间。也支持在线只读核验和 AOF 日志检查。只有 `live` 命令会连接 Redis。

## 一分钟复现

使用稳定版 Rust 和 C 编译工具链，在终端执行以下命令。示例快照由不同版本的 Redis 保存，内容全部为合成数据。

```sh
git clone https://github.com/scnu2024/rdb-verify.git
cd rdb-verify
cargo install --locked --path .
rdb-verify diff tests/fixtures/field-ttl.rdb tests/fixtures/v7.2.17.rdb --show-keys
```

两份快照各有 10 个键，分布在 2 个数据库里。键和值完全一致。第一份快照中的 `map.a` 和 `map.z` 原本会过期，第二份里这两项过期设置都消失了。最后一条命令会按预期返回退出码 1。

```text
  field_ttl_removed  db=0 hash key="text:map" part="text:a" before_ms=4102444800000
  field_ttl_removed  db=0 hash key="text:map" part="text:z" before_ms=4102444800000
```

再比较内容相同、底层编码和压缩方式不同的两份快照。此时应返回 0。

```sh
rdb-verify diff tests/fixtures/field-ttl.rdb tests/fixtures/field-ttl-expanded.rdb
```

## 日常用法

| 目标 | 命令 |
| :--- | :--- |
| 查看键类型、库编号和带过期设置的字段或成员 | `rdb-verify scan source.rdb` |
| 预检向 Redis 7.2 迁移时会遇到的过期功能缺口 | `rdb-verify scan source.rdb --target-redis 7.2` |
| 严格对比两份快照 | `rdb-verify diff source.rdb destination.rdb` |
| 输出机器可读摘要和完整事件清单 | `rdb-verify diff a.rdb b.rdb --json --limit 5 --events changes.jsonl` |
| 按目标快照代表的时刻识别已到期的缺失项 | `rdb-verify diff a.rdb b.rdb --as-of-ms 1790000000000` |
| 两边都设置了过期时间时允许 50 毫秒偏差 | `rdb-verify diff a.rdb b.rdb --tolerance-ms 50` |

`--target-redis` 只预检逻辑迁移会涉及的字段和成员过期能力。判断目标服务器能否直接加载某个版本的 RDB 文件需要另外核实。[Redis 7.4 支持哈希字段过期](https://redis.io/docs/latest/commands/hpexpiretime/) · [Redis 8.12 支持集合成员过期](https://github.com/redis/redis/blob/8.12.2/src/commands/spexpireat.json)

## 在线核验

先在测试环境或只读副本验证耗时、延迟和内存。远程访问使用 `rediss://`，支持指定可信 CA 和双向 TLS。密码参数只接受环境变量名。以下示例要求两端为同一复制链上的主库和副本。

```sh
rdb-verify live rediss://primary.example.org:6379 rediss://replica.example.org:6379 \
  --source-user verifier --source-password-env SOURCE_REDIS_PASSWORD \
  --destination-user verifier --destination-password-env DEST_REDIS_PASSWORD \
  --require-replica --pipeline 1 --scan-count 64 --pause-ms 10 --json
```

默认扫描所有活跃数据库，也可以用 `--db 0` 指定单库。读取键值和过期时间时，每个键使用单独的只读事务。工具在两端扫描前后核对进程身份、复制进度、写入和过期计数。检查发现变化时整轮作废，默认最多尝试两轮。持续写入期间可能一直无法确认。

上线前请按[操作指南](docs/operations.md)设置只读 ACL。`DUMP` 需要在服务器上序列化完整的值，大键可能影响请求延迟。在线结果不覆盖集群其他分片、模块全局 AUX、ACL 或服务器配置。需要更强证据时，请在业务切换点协调停写或使用时间对齐的快照。

## AOF 日志

```sh
rdb-verify aof tests/fixtures/log/appendonly.aof.manifest --json
rdb-verify aof before/appendonly.aof.manifest --compare after/appendonly.aof.manifest
```

可以检查单文件、带 RDB 前缀的 AOF 和多段清单。工具检查命令边界、事务是否完整、恢复载荷校验值，以及可用的 RDB 基座。`--compare` 比较命令历史和基座。工具不重放命令、不修复源文件。若两份日志经历了不同的改写，最终状态仍可能相同。此时应比较独立恢复后的快照。

### 如何判断迁移是否通过

| 退出码 | 含义 |
| ---: | :--- |
| 0 | 所选规则下，预检未发现风险或比较一致 |
| 1 | 发现目标端能力缺口或数据差异 |
| 2 | 参数错误、文件损坏、校验失败、超出限制或读写失败 |
| 3 | 存在无法核验的内容或在线观察窗口不稳定，可能同时有已发现的差异 |
| 130 | 收到中断信号后主动退出 |

默认严格比较实际存储的内容。源端有而目标端缺失的记录统一计入差异。若已知目标快照的时间，可用 `--as-of-ms` 指定 Unix 毫秒时间戳。此前已到期的缺失项会作为提示单独列出。时间戳只能说明已达到截止时刻，无法证明删除原因。取消过期设置始终会被报告。

### 数据与隐私

* 默认用稳定的 BLAKE3 截断标识代替键名和字段名，同一名称可以跨次关联。仅在可信环境使用 `--show-keys`，它还会显示集合成员。报告不会输出字符串内容、哈希字段值和函数代码。
* `--limit 0` 只看汇总。`scan`、`diff` 和 `live` 的 `--events` 把所有差异和提示逐行写入新 JSONL 文件，不覆盖已有文件。即使生成了事件清单，也要检查退出码。
* 排序默认按 32 MiB 分批，可用 `--memory-mib` 调整。单个大对象、归并缓冲区和分配器会额外占用内存。`--max-blob-mib` 默认限制单个编码或解码后的字符串为 512 MiB。
* **临时排序文件包含原始数据。** 建议用 `--temp-dir` 指定可信、空间充足的本地目录。可用 `--max-scratch-mib` 限制每轮累计排序写入量，设为 0 禁止落盘。正常结束、常规错误和主动中断都会清理临时文件。进程被强制杀死或机器断电后需另行检查。
* 默认验证 Redis CRC64。全零校验值表示原快照未启用校验，默认返回 3。只有显式指定 `--allow-unchecked` 才接受全零校验值。校验不匹配始终报错。

### 能力边界

识别 RDB v5 至 v17 文件头，具体支持的编码见[格式说明](docs/format.md)。支持原生 Roaring64 位图，按实际置位内容和逻辑长度比较。RedisJSON 编码 3 和 4 在 4 MiB 限制内按文档内容比较。其他模块的值、全局辅助数据和键元数据默认返回 3，同时提供已发现的差异。加 `--modules serialized` 可明确接受持久化记录级比较，不能由此推断第三方模块运行时行为完全一致。未知格式仍停止核验。

在 Apple Silicon 本机实测中，每份快照含 25 万个字符串键和一个有 25 万个字段的哈希。8 MiB 排序预算下，三次测量的耗时中位数为 0.739 秒，峰值内存中位数为 19.12 MiB。7 处预设变化全部检出。[原始数据与复现步骤](docs/validation.md)

项目独立重写了 [redis-rdb-tools](https://github.com/sripathikrishnan/redis-rdb-tools) 的快照比较流程。选题来自[真实迁移限制](https://github.com/redis/redis/issues/14064#issuecomment-2961134527)和 [Rust rdb 库记录的字段过期时间缺口](https://github.com/bimtauer/rdb-rs/tree/fcee351a2aca0fd75ffbb358c9e97dde295366e4)。采用 [MIT 许可证](LICENSE)。
