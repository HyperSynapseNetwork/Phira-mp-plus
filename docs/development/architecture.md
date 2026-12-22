# 架构

## 系统边界

```
TCP 客户端 ──► pmpd（游戏协议 / 房间 Actor / HTTP·SSE·WS / 插件宿主 / OpenUDS）
                  │                                   │
                  ▼                                   ▼
          PostgreSQL（唯一持久化权威）      pmp 客户端 / 外部工具（经 OpenUDS）
```

- **pmpd**（Phira-mp+ 服务端守护进程）：TCP 游戏协议、房间状态机、WASM 插件执行、PostgreSQL 持久化、HTTP/SSE/WS 与 OpenUDS 本地控制面。
- **pmp**（独立客户端）：TUI/行式 CLI，只经 OpenUDS 连接 `pmpd`，不进入 daemon 进程。
- **PostgreSQL**：唯一持久化权威（默认由 `pmpd` 管理的 `embedded_postgres` 子进程；也可使用外部实例，显式外部 `database_url` 优先）；崩溃一致性由数据库事务保证。

## 仓库结构与构建产物

| 路径 | 作用 / 产物 |
|---|---|
| `phira-mp-plus-server/` | 主服务 crate；产物 `pmpd`（服务端守护进程）、`pmp`（客户端 TUI/CLI）、`pmp-admin`（备份/恢复）；默认 features 为 `postgres` + `wit-bindgen`（`plugin-system` 由 `wit-bindgen` 启用） |
| `phira-mp-plus-server-api/` | 服务端与插件共享的 API 类型（如 `PluginEvent`） |
| `phira-plugin-sdk/` | 插件侧 `wit_bindgen!` 宏与导出辅助 |
| `phira-mp/phira-mp-common/`、`phira-mp/phira-mp-macros/` | wire 协议、`BinaryData` 编解码、`PROTOCOL_VERSION`、`Stream`；`#[derive(BinaryData)]` proc macro |
| `wit/phira-plugin.wit` | 插件 ABI：package `phira:plugin@0.3.0`、world `phira-plugin-v3`、16 接口 / 72 宿主函数 |
| `server_config.yml`、`install.sh`、`install.ps1`、`deploy/`、`docker-compose.yml`、`Dockerfile` | 默认配置模板、Linux/Windows 安装器、systemd unit 与容器部署 |
| `scripts/` | 文档/版本校验（`check-docs.py`、`check-versioning.py`、`sync-workspace-version.py`）、`docgen.sh`、benchmark 更新脚本 |
| `docs/`、`AGENTS.md`、`tests/` | 文档、代码导航、集成/契约测试（`tests/test-plugin/` 为 WASM fixture crate） |

版本轴（`versioning.json`、`docs/versioning.md`）：`server`、`plugin_sdk`、`server_api`、`wit_abi`、`wire_protocol`、`db_schema` 六轴各自独立；`docs/development/` 下的开发文档面向贡献者，用户/运维文档见 `docs/README.md`。

## 技术栈

| 技术 | 用途 |
|---|---|
| Rust（2021 edition） | 主开发语言；workspace 见 `Cargo.toml` |
| Tokio | 异步运行时 |
| Axum + tower-http | HTTP/SSE/WebSocket 与插件路由 |
| PostgreSQL + SQLx | 持久化（迁移由 `sqlx::migrate!` 执行） |
| wasmtime（component model） | WASM 插件运行时（`plugin-system`/`wit-bindgen` feature） |
| ratatui + crossterm | `pmp` 客户端 TUI |
| Clap | `pmpd`/`pmp`/`pmp-admin` 参数解析 |
| fluent | 本地化（en-US / zh-CN / zh-TW，三语键集一致） |
| tracing + tracing-appender | 结构化日志与滚动 |
| reqwest | 出站 HTTP（Phira API、插件 HTTP 请求） |
| serde / serde_json / serde_yaml | 配置与 JSON 编解码 |
| tikv-jemallocator（Linux） | 替代默认分配器（`MALLOC_CONF` 可覆盖） |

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

> 写入顺序/确认语义与 HighFrequency 内部细节见 [persistence.md](persistence.md)；数据表与内存数据边界见 [data-model.md](data-model.md)；配置键见 [reference/config.md](../reference/config.md)。

```
Event → PersistenceWorker（有界 FIFO 队列）
          ├─ 权威事件（用户/轮次/房间快照）→ PostgreSQL 单事务提交 → 提交成功后 ACK 调用方
          ├─ 非权威事件（审计/统计/benchmark）→ PostgreSQL 尽力写入；队列满/失败丢弃并计数
          └─ Touch/Judge 用户数据 → HighFrequencyWriter → PostgreSQL 批量 COPY/事务写入
```

PostgreSQL 是唯一持久化权威，崩溃一致性由数据库事务保证。默认由 `pmpd` 通过系统 `initdb`/`pg_ctl`/`createdb` 管理 loopback-only 的内嵌子进程（`embedded_postgres`，见 `src/embedded_postgres.rs`，`enabled` 默认 `true`）；显式外部 `database_url`（含环境变量）优先于内嵌默认，`embedded_postgres.enabled: false` 且无外部 URL 时 fail-closed。权威事件只有在 PostgreSQL 事务提交成功后才向调用方确认；提交失败会返回错误并使就绪探针降级，直到后续权威写入成功。非权威事件 best-effort 写入，队列满或写入失败时丢弃并通过指标/日志观测。旧版本遗留的本地 WAL/dead-letter 文件不会被重放：启动恢复会 fail-closed 拒绝（除非显式传 `--ignore-legacy-wal`）。Touch/Judge 数据继续批量写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`。

### 插件系统

```
PMP → wasmtime (component model)
    → capability-based 权限
    → fuel/memory 资源限制
    → quarantine 故障隔离
```

插件通过 WIT ABI v3 定义 host API，每插件独立 capability 声明。

## 典型调用链

- **认证**：TCP `Authenticate` → `session.rs`/`session_auth.rs`（Phira `/me` 校验与 token 缓存）→ 认证响应 flush → 进入 Active；`UserAuthenticated` 在 Active 之后异步提交 PostgreSQL（失败记录并降级，下一次认证补齐），不阻塞握手。
- **房间命令**：`session_room.rs` → `RoomCommandGateway` / per-room mailbox → `room_actor/handler.rs` 修改 `RoomActorState` → 刷新快照 → 广播；权威房间状态只经 mailbox 变更。
- **只读查询**：`pmp` 客户端、HTTP、WIT host 或 CLI → `core_service`（`state_query`/`openuds` 只读注册表）或 `server/query.rs` 同步查询引擎 → 快照/数据库只读视图。
- **持久化**：`PersistenceWorker` 有界 FIFO → `persistence/pipeline.rs` → `DbManager`：权威事件（认证/离线/断连/轮次结算/房间快照）提交成功后才 ACK，非权威事件 best-effort 并计数；Touch/Judge 经 `HighFrequencyWriter` 批量写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`；轮次开闭经 `RoundStore` → `persistence/rounds.rs`。
- **启动/停机**：`main.rs` 在默认内嵌模式下先启动内嵌 PostgreSQL（外部 URL 优先时跳过）→ 初始化日志与配置 → `PlusServer::new` → 启动受监督任务；收到 SIGTERM/Ctrl+C 后在 `graceful_shutdown_timeout_secs` 共享 deadline 内依次处理会话、插件、扩展持久化、高频写入与 `PersistenceWorker`，最后停止内嵌 PostgreSQL。

## 关键不变量

1. Room 状态变更必须经过 mailbox
2. 权威写入仅在 PostgreSQL 事务提交成功后 ACK；失败必须返回错误并使健康降级，不得假成功
3. 插件调用有 fuel/timeout 上限；阻塞的宿主调用仍会占住该插件的执行槽
4. 会话发送有界队列，慢消费者不会阻塞其他客户端
