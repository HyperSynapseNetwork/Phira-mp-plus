# 排障与事故处理

> 本页汇总容量参考、排障指南与常见事故处理。部署/升级/备份步骤见[部署与运维](../deployment.md)，持久化原理见[持久化与数据一致性](../development/persistence.md)，配置项见[配置参考](../reference/config.md)。

## 容量规划

#### 参考指标

| 场景 | 会话数 | 内存 | CPU |
|------|--------|------|-----|
| 小型部署 | ≤ 100 | 256 MB | 1 核 |
| 中型部署 | 500 | 1 GB | 2 核 |
| 大型部署 | 2000+ | 4 GB | 4 核 |

#### 关键资源

- **数据库连接池**：默认 10 连接（`db_max_connections`），高并发下需增加
- **插件内存**：每个插件上限 64 MB，10 个插件用满可能 640 MB
- **文件数**：`data/` + `plugins/`，通常 < 1000


## 排障指南

#### 服务器无法启动

```bash
# 检查配置（`pmp exec check-config` 或 attach 后在控制台执行）
# 无服务器时直接检查 server_config.yml

# 检查端口占用
ss -tlnp | grep 12346

# 查看日志
journalctl -u pmpd -n 100 --no-pager
```

#### 玩家无法连接

1. `systemctl status pmpd` 确认服务器运行
2. 在 `pmp` 客户端执行 `rooms` 查看房间列表（`pmp exec rooms`）
3. 检查防火墙端口
4. 检查认证服务可用性

#### 持久化问题

- 数据库连接失败：检查 `database_url` 和 PostgreSQL 状态；权威写入失败时日志会出现 `authoritative persistence write failed`，`/health/ready` 降级，恢复后的下一次权威写入成功会清除降级
- 遗留 WAL/DLQ：启动日志出现 `legacy WAL/dead-letter persistence artifacts` 时按[部署与运维](../deployment.md)的「从旧版本升级（遗留 WAL/DLQ）」一节处理（先用旧版本清空，或确认可丢弃后传 `--ignore-legacy-wal`；文件不会被删除）
- 非权威审计/统计事件丢失：检查 `runtime` 诊断中的 `dropped` 与 `db_dispatch_failures`；这些事件为 best-effort，不影响就绪状态
- 内嵌 PG 启动失败：查看 `<data_dir>/pmpd-postgres.log`；确认以非 root 运行、`initdb`/`pg_ctl`/`createdb` 在 PATH 或 `embedded_postgres.binaries_dir` 中、端口未被占用、`data_dir` 权限可写；`database_url`/`PM_DATABASE_URL` 已清空

#### 插件问题

```bash
plugin list          # 查看插件状态
plugin info <name>   # 查看详情和错误
plugin disable <name> # 临时禁用
plugin reload         # 重载全部插件
```


## 事故处理

#### 1. 数据库连接丢失

**症状**：PersistenceWorker 日志持续报 `authoritative persistence write failed` / `best-effort persistence write failed`，`/health/ready` 返回 503

**处理**：
1. 检查 PostgreSQL 状态：`systemctl status postgresql`
2. 权威事件在重试耗尽后向调用方返回错误并使就绪探针降级；非权威事件被丢弃并计入 `dropped`
3. 数据库恢复后，下一次权威写入成功会自动清除降级状态；如未恢复可 `systemctl restart pmpd` 并检查磁盘/连接池

#### 2. 遗留 WAL/DLQ 阻塞启动

**症状**：启动失败，日志出现 `legacy WAL/dead-letter persistence artifacts from a pre-PostgreSQL-authority release were found`

**处理**：
1. 按日志列出的遗留文件（`data/persistence-worker.wal.jsonl`、`data/persistence-dead-letter.jsonl` 等）确认是否有未清空事件
2. 先用旧版本运行至 `pmp wal inspect` 显示 `pending=0` 并优雅停机，再启动新版本；或确认数据可丢弃后传 `--ignore-legacy-wal`（不会重放或删除文件）
3. 不要在未确认前手动删除遗留文件

#### 3. 磁盘空间不足

**症状**：PostgreSQL 写入或扩展数据文件写入失败，日志出现 `database write failed` / `No space left on device`

**处理**：
1. `df -h` 确认磁盘使用
2. 清理过期数据：调整 `table_retention` 中对应表的 `days`/`max_rows`
3. 手动清理：`journalctl --vacuum-time=7d`
4. 扩展磁盘或挂载更大的数据目录

#### 4. 插件引发性能问题

**症状**：CPU 高、事件队列积压

**处理**：
1. `plugin list` 确认哪些插件活动
2. 逐个 `plugin disable` 定位问题插件
3. 检查插件日志和 `wasm_runtime` 配置
4. 降低 `fuel_per_call` 或 `max_event_concurrency`

