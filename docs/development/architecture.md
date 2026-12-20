# 架构

## 系统边界

```
PMP (游戏运行时) → PostgreSQL
                                       ↑
                                   WASM 插件
```


- **PMP** (Phira-mp+): TCP 游戏协议、房间状态机、WASM 插件执行、事件持久化

## 代码地图

Crate 依赖（各 `Cargo.toml`）：

- `phira-mp-common` → `phira-mp-macros`；提供 wire 类型、`BinaryData`、`PROTOCOL_VERSION`、`Stream`。
- `phira-mp-plus-server-api` 与 `phira-plugin-sdk` 不依赖主服务。
- `pmpd` → common、macros、server-api；插件 guest 依赖 SDK 与 `wit/phira-plugin.wit`。

服务端内部目标分层（`phira-mp-plus-server/src/server/mod.rs` 顶部注释）：

| 层 | 模块与状态 owner |
|---|---|
| L0 | `server/config.rs`、`rate_limiter.rs`、`db.rs`（`DbManager`）、`persistence/legacy.rs` |
| L1 | `session*.rs`（`Session`/`User`）、`room.rs` + `room_actor/`（`RoomActorState` 由 mailbox 持有）、`persistence/`（`PersistenceWorker`、高频 writer）、`plugin.rs`、`openuds/` |
| L2 | `server/`（`PlusServerState`/`ServerHandles`、`init`、`accept`、`rooms`、`events`、`query`、`snapshot`、`recovery`） |
| L3 | `plugin_http/`、`cli/`、`main.rs`（`pmpd` 入口） |

客户端（独立二进制 `pmp`，不进入 daemon 进程）：`src/bin/pmp.rs` 负责 TUI/CLI 子命令与行式交互，`ui_client/` 提供 OpenUDS 客户端（后台读帧、id 匹配、事件/日志流订阅）与 TUI 视图（快照 + daemon 日志环回放、命令面板、`Ctrl-B d` detach；默认只读）。`pmpd` 不内嵌 TUI/控制台，OpenUDS 是唯一本地控制面：`openuds/socket.rs` 是传输层公开 API，Unix 实现在 `socket_unix.rs`（路径解析/0700/0600/同 UID `SO_PEERCRED`），Windows 实现在 `socket_windows.rs`（命名管道/SID 管道名/ACL + 客户端进程 token 校验）；`src/windows_service.rs` 负责 Windows 服务模式（SCM）。

关键状态流：

- 客户端命令 → `session*` → `RoomCommandGateway`/per-room mailbox → `RoomActor` 修改 `RoomActorState` → 刷新快照 → 广播。
- 持久化事件 → `PersistenceWorker`（有界 FIFO 队列）→ PostgreSQL 单事务写入：权威事件提交成功后才向调用方 ACK；非权威事件 best-effort 写入并计数丢弃。
- 插件调用 → `wasm_host.rs`/`wit_host/` → WIT host API；`plugin_http.rs` 处理 HTTP/SSE/WS 路由。

## 核心组件

### Actor 模型

PMP 使用 Actor 模型串行化房间状态变更：

```
Client → Session Actor → Room Actor Mailbox → Room State
                        → Room Command Gateway → per-room mailbox
```

当前状态：

| 组件 | Actor 化程度 |
|------|-------------|
| Session | Mailbox 化，命令路径单写者 |
| Room 控制面 | Mailbox 化 |
| Room 数据面 | 经 Room Actor mailbox 串行化，状态字段由状态锁保护 |
| Supervisor | 关键任务注册与健康跟踪 |

### 数据持久化

```
Event → PersistenceWorker（有界 FIFO 队列）
          ├─ 权威事件（用户/轮次/房间快照）→ PostgreSQL 单事务提交 → 提交成功后 ACK 调用方
          ├─ 非权威事件（审计/统计/benchmark）→ PostgreSQL 尽力写入；队列满/失败丢弃并计数
          └─ Touch/Judge 用户数据 → HighFrequencyWriter → PostgreSQL 批量 COPY/事务写入
```

PostgreSQL 是唯一持久化权威，崩溃一致性由数据库事务保证。数据库可以外部部署（`database_url`），也可以由 `pmpd` 通过系统 `initdb`/`pg_ctl`/`createdb` 管理 loopback-only 的内嵌子进程（`embedded_postgres`，见 `src/embedded_postgres.rs`；两者互斥）。权威事件只有在 PostgreSQL 事务提交成功后才向调用方确认；提交失败会返回错误并使就绪探针降级，直到后续权威写入成功。非权威事件 best-effort 写入，队列满或写入失败时丢弃并通过指标/日志观测。旧版本遗留的本地 WAL/dead-letter 文件不会被重放：启动恢复会 fail-closed 拒绝（除非显式传 `--ignore-legacy-wal`）。Touch/Judge 数据继续批量写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`。

### 插件系统

```
PMP → wasmtime (component model)
    → capability-based 权限
    → fuel/memory 资源限制
    → quarantine 故障隔离
```

插件通过 WIT ABI v3 定义 host API，每插件独立 capability 声明。

## 关键不变量

1. Room 状态变更必须经过 mailbox
2. 权威写入仅在 PostgreSQL 事务提交成功后 ACK；失败必须返回错误并使健康降级，不得假成功
3. 插件调用有 fuel/timeout 上限；阻塞的宿主调用仍会占住该插件的执行槽
4. 会话发送有界队列，慢消费者不会阻塞其他客户端
