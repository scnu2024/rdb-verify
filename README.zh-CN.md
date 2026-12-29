# rdb-verify

[English](README.md) · [比较规则](docs/format.md) · [测试与性能记录](docs/validation.md) · [CI 构建](https://github.com/scnu2024/rdb-verify/actions/workflows/ci.yml)

**迁移前后键值相同，原本会过期的字段还会按时删除吗？**

`rdb-verify` 是一个 Rust 命令行工具，离线读取 Redis 的 RDB 快照，核对数据库编号、键、类型、值以及键、哈希字段、集合成员的绝对过期时间。不需要启动 Redis，也不接触生产数据库。

## 一分钟复现

使用稳定版 Rust，在终端执行以下命令。示例快照由不同版本的 Redis 保存，内容全部为合成数据。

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

### 如何判断迁移是否通过

| 退出码 | 含义 |
| ---: | :--- |
| 0 | 所选规则下，预检未发现风险或比较一致 |
| 1 | 发现目标端能力缺口或数据差异 |
| 2 | 参数错误、文件损坏、校验失败、超出限制或读写失败 |
| 3 | 存在无法核验的内容，可能同时有已发现的差异 |

默认严格比较实际存储的内容。源端有而目标端缺失的记录统一计入差异。若已知目标快照的时间，可用 `--as-of-ms` 指定 Unix 毫秒时间戳。此前已到期的缺失项会作为提示单独列出。时间戳只能说明已达到截止时刻，无法证明删除原因。取消过期设置始终会被报告。

### 数据与隐私

* 默认用稳定的 BLAKE3 截断标识代替键名和字段名，同一名称可以跨次关联。仅在可信环境使用 `--show-keys`，它还会显示集合成员。报告不会输出字符串内容、哈希字段值和函数代码。
* `--limit 0` 只看汇总。`--events` 把所有差异和提示逐行写入新 JSONL 文件，不覆盖已有文件。即使生成了事件清单，也要检查退出码。
* 排序默认按 32 MiB 分批，可用 `--memory-mib` 调整。单个大对象、归并缓冲区和分配器会额外占用内存。`--max-blob-mib` 默认限制单个编码或解码后的字符串为 512 MiB。
* **临时排序文件包含原始数据。** 建议用 `--temp-dir` 指定可信、空间充足的本地目录。正常完成或返回错误后会清理临时文件。
* 默认验证 Redis CRC64。全零校验值表示原快照未启用校验，默认返回 3。只有显式指定 `--allow-unchecked` 才接受全零校验值。校验不匹配始终报错。

### 能力边界

识别 RDB v5 至 v17 文件头，具体支持的编码见[格式说明](docs/format.md)。模块私有数据、模块元数据、原生 Roaring 位图和未知格式不会被判为核验通过。工具只比较两个保存时点的状态，无法证明持续写入时的在线一致性。当前不读 AOF。

在 Apple Silicon 本机实测中，每份快照含 25 万个字符串键和一个有 25 万个字段的哈希。8 MiB 排序预算下，三次测量的耗时中位数为 0.627 秒，峰值内存中位数为 14.27 MiB。7 处预设变化全部检出。[原始数据与复现步骤](docs/validation.md)

项目独立重写了 [redis-rdb-tools](https://github.com/sripathikrishnan/redis-rdb-tools) 的快照比较流程。选题来自[真实迁移限制](https://github.com/redis/redis/issues/14064#issuecomment-2961134527)和 [Rust rdb 库记录的字段过期时间缺口](https://github.com/bimtauer/rdb-rs/tree/fcee351a2aca0fd75ffbb358c9e97dde295366e4)。采用 [MIT 许可证](LICENSE)。
