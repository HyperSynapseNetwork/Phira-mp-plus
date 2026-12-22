# 持久化与数据一致性

> 本页解释 PMP 的 PostgreSQL 持久化模型：统一持久化范围、写入顺序与确认语义、Touch/Judge 批量通道与 HighFrequency 内部语义。运维步骤（备份/恢复/升级/内嵌 PostgreSQL/排障）见[部署与运维](../deployment.md)；数据表清单见[数据存储总览](data-model.md)；配置键见[配置参考](../reference/config.md)。

## 统一 PostgreSQL 持久化

PMP 使用 PostgreSQL 作为唯一持久化权威。默认使用内嵌 PostgreSQL 子进程：未配置外部 `database_url`（或 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）时，由 `pmpd` 管理仅监听 `127.0.0.1` 的本地集群（系统 PostgreSQL 服务端二进制；首次自动 initdb/createdb；需非 root，详见[部署与运维](../deployment.md)的「内嵌 PostgreSQL 子进程」）。外部 PostgreSQL 为可选/大服方案：设置外部 `database_url` 即优先使用，数据库需预先创建（PMP 只执行迁移，不会建库）；`embedded_postgres.enabled: false` 且无外部 URL 时启动失败。所有结构化数据统一写入 PostgreSQL。

连接池大小由 `db_max_connections` 控制（默认 10），获取连接最长等待 `db_acquire_timeout_ms`（默认 5000ms）。每条新建池连接都会执行会话级 `SET statement_timeout` / `SET lock_timeout` / `SET idle_in_transaction_session_timeout`，对应默认值 15000ms / 5000ms / 30000ms；三项均可设为 0 表示禁用。这些预算防止单条慢语句、长期等锁或遗留空闲事务耗尽连接池，数据库侧超时后相应操作返回错误而不会无限挂起。

当前会保存的主要信息：

- 用户：Phira ID、用户名、语言、首次/最近出现时间、上线/下线时间。
- 房间：房间完整快照、UUID、房主、系统房主、用户/monitor 列表、锁定/循环/隐藏/持久空房、谱面、状态、房间级 Phira API endpoint。
- 事件：用户连接/断开、加入房间、房间修改、房间快照、轮次开始/结束、结算等。
- 游玩：游玩时间、用户房间历史、轮次元数据、每玩家 Touches/Judges、结算结果。
- 设置：管理员 Phira ID 等运行时可变配置。

所有会变化的数据都会记录修改时间，并尽量使用全局 `sequence` 保留事件/快照/结算的写入顺序，方便外部面板或插件增量读取。

Touches/Judges 在 PG 中按 `round_uuid + player_id` 聚合到 `mp_round_player_data`：`touches`/`judges` 为聚合数据，`touch_batches`/`judge_batches` 为嵌套原始批（含 `seq`、`count`、`first_game_time`、`last_game_time`、`payload`），`round.data` 可一次读回完整数据。可观测性遥测另存 `mp_runtime_telemetry_batches` / `mp_runtime_telemetry_items`。

保留时间由 `table_retention` 按表配置（`days` 或 `max_rows`）。默认（DEC-08）仅对事件流与运行遥测生效：`mp_events`、`mp_runtime_telemetry_batches`、`mp_runtime_telemetry_items` 保留 30 天；核心用户/游玩/轮次数据永久保留。显式配置按表覆盖默认值（`days: 0` 关闭该表默认清理）。Touches/Judges 明细与其他表一样按表名配置窗口。

```yaml
# 默认：内嵌 PostgreSQL 子进程（enabled 默认 true；无外部 URL 时使用）
embedded_postgres:
  enabled: true
  data_dir: data/postgres
  port: 54329
  user: pmp
  database: pmp
# 外部 PostgreSQL（可选/大服方案）：设置 database_url 后外部 URL 优先于内嵌默认：
# database_url: "postgres://user:password@localhost:5432/phira_mp_plus"

# 默认已启用事件/遥测 30 天保留；此处仅演示按表覆盖：
table_retention:
  mp_events: { days: 7, time_col: created_at }
  mp_runtime_telemetry_items: { days: 0 }

```


## 持久化写入顺序与确认语义

权威事件（`UserAuthenticated`、`UserOffline`、`UserDisconnect`、`RoundCompleted`、`RoomSnapshot`）的持久化顺序：

```text
有界 FIFO 队列 → PersistenceWorker → PostgreSQL 事务提交 → 提交成功后 ACK 调用方
```

- 认证 `UserAuthenticated` 在会话达到 Active 之后异步提交，不阻塞握手；失败重试耗尽仅记录日志并降级，下一次认证补齐。
- 轮次 `RoundCompleted`、离线/断连与持久房间快照由调用方 await 提交结果；失败时调用方得到错误（轮次保留在内存 `Failed` 状态，快照由下次状态变更重试），不假成功。
- 非权威事件 best-effort：单次尝试，队列满或写入失败直接丢弃并计入 `dropped`，不阻塞游戏热路径；`Flush`/`Shutdown` 为同队列控制消息，按 FIFO 等待先前事件处理完成。

#### 确认语义

| 事件类别 | 返回/确认语义 |
|---|---|
| 权威事件 | `Ok` 仅在 PostgreSQL 事务提交成功后返回；失败返回 `Err` 并使就绪探针降级 |
| 非权威事件 | 入队成功即返回；队列满或写入失败时丢弃并计数 |
| Touch/Judge 批次 | 由 `HighFrequencyWriter` 批量异步写入；停机/`flush` 返回真实数据库结果并核对 dropped/pending |

PMP 配置支持 YAML 文件、环境变量、CLI 参数三层覆盖（优先 CLI > 环境变量 > YAML）。


## HighFrequency Flush/Shutdown

`HighFrequencyWriter` 用于 Touch/Judge 用户数据（直接 PostgreSQL 批量 COPY/事务写入）。

#### Sequence 跟踪

- `admission_sequence` — 下一个待分配序号（从 1 开始）
- `last_accepted_sequence` — 最后成功进入 main/overflow 队列的序号（fetch_max 并发安全）
- `committed_sequence` — 已提交的最高序号
- `continuous_committed_watermark` — 从 1 开始连续已提交的最高序号（基于 interval set 合并）

#### Flush target

Flush 使用 `last_accepted_sequence` 作为 target，避免等待不存在的序号。
Dropped 的序号进入 `dropped_range`，Flush 检测到 drop gap 时返回 `DataLoss`。

#### Shutdown

Shutdown 以 `usize::MAX` 为 limit 循环 drain overflow，确保全部 accepted item 被处理。

#### Retry

重试循环使用 `retry_max_age_ms` 作为硬截止时间（默认 30s），超时后放弃，不是固定 `max_retries` 次。
