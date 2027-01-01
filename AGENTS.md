# AGENTS.md — Phira-mp+（PMP）代码导航

本文件只列仓库中可核实的事实；细节以源码、Cargo 配置、workflow 与 `docs/` 为准。

## 项目概览

Phira 多人游戏服务端，Rust workspace；见 `README.md`、`Cargo.toml`。包含 TCP 游戏协议、每房间 Actor 状态机、PostgreSQL 事务权威持久化、WIT/WASM 插件、CLI/TUI 与 HTTP/OpenUDS 管理接口。

## Crate 与目录

| 路径 | 内容 |
|---|---|
| `phira-mp-plus-server/` | 主服务 crate；`[features]` 含 `postgres`、`plugin-system`、`wit-bindgen` |
| `src/main.rs`、`src/bin/pmp.rs`、`src/bin/pmp-admin.rs` | 服务端入口（`pmpd`）；`pmp` 客户端（TUI/CLI，经 OpenUDS）入口；`pmp-admin` backup/restore 入口 |
| `src/server/` | `state.rs`（`PlusServerState`/`ServerHandles`）、`config.rs`、`accept.rs`、`init.rs`、`rooms.rs`、`query.rs`、`events.rs`、`snapshot.rs`、`recovery.rs`、`disconnect.rs`、`reload.rs`、`proxy_protocol.rs` |
| `src/session*.rs` | 会话、认证、生命周期、命令分发、权限、房间命令（`session.rs` 等） |
| `src/room.rs`、`src/room_actor/` | `Room` 广播总线；per-room mailbox、`RoomCommandGateway`、`RoomActorState`、`test_harness.rs` |
| `src/persistence/` | `worker.rs`、`pipeline.rs`、`legacy.rs`、`high_frequency/`、`queries.rs`、`events.rs`、`rounds.rs`、`users.rs`（另有 `admin/benchmark/diagnostics/message/schema/stats/telemetry` 等，完整列表见目录） |
| `src/db.rs`、`migrations/` | PostgreSQL 连接/迁移；迁移文件按时间戳命名 |
| `src/plugin*.rs`、`src/plugin_manifest/`、`src/plugin_http/`、`src/plugin_tcp/`、`src/openuds/` | 插件注册与 manifest v2（内嵌 `pmp-manifest` custom section、更新/审批/回滚/快照）、HTTP/SSE/WS 与 TCP 扩展、本地控制面（Unix UDS / Windows Named Pipe；只读 `capabilities`/`commands` 目录 RPC） |
| `src/windows_service.rs`、`src/ui_client/`、`src/capabilities/`、`src/core_service/` | Windows 服务托管；OpenUDS 客户端库与 TUI；插件能力单一源（`capabilities/mod.rs`）；只读查询统一入口 |
| `src/wasm_host.rs`、`src/wit_host/`、`src/plugin_abi/` | wasmtime 组件加载、WIT host、ABI 版本判断 |
| `src/cli/`、`src/benchmark/` | 管理控制台命令（经 `pmp exec` / TUI 输入）与 benchmark |
| `src/official_client_compat/` | 官方客户端兼容层：响应时序/延迟预算、ProtocolHack 补偿消息、`ProtocolTrace` 观测（配置段 `compatibility`） |
| `src/backup.rs` | `pmp-admin` 的备份/恢复实现（`src/bin/pmp-admin.rs` 以 `#[path]` 单独编译，不进入 `pmpd` 运行时） |
| `tests/`、`tests/test-plugin/` | 集成/契约测试；WASM fixture crate |
| `phira-mp/phira-mp-common/`、`phira-mp/phira-mp-macros/` | wire 协议、`BinaryData` 编解码、`PROTOCOL_VERSION`、`Stream`；`#[derive(BinaryData)]` proc macro |
| `phira-mp-plus-server-api/` | 服务端与插件共享的 `PluginEvent`、API 类型 |
| `phira-plugin-sdk/` | 插件侧 `wit_bindgen!` 宏 |
| `wit/phira-plugin.wit` | 插件 ABI，world `phira-plugin-v3` |

（`src/` 均指 `phira-mp-plus-server/src/`。）

Crate 依赖：`phira-mp-common` → `phira-mp-macros`；`pmpd` → common、macros、server-api；`phira-mp-plus-server-api`、`phira-plugin-sdk` 独立于主服务；插件 guest 依赖 SDK 与 `wit-bindgen`。

## 入口与状态 owner

- **进程**：`src/main.rs` 的 `main`；配置在 `server/config.rs`，初始化在 `server/init.rs`。
- **全局状态**：`server/state.rs` 的 `PlusServerState` 持有 `sessions`、`users`、`rooms`、`room_commands`、`persistence_worker`、`high_frequency_writer`、`plugin_manager`、`db_manager` 等；`handles()` 返回 `ServerHandles`。
- **会话/用户**：`session.rs` 的 `Session`、`session_lifecycle.rs` 的 `User`；`user_registration_gate` 串行化同账号注册/替换；认证在 `session_auth.rs`，断线/封禁在 `server/disconnect.rs`、`ban.rs`。
- **房间**：`room.rs` 的 `Room` 是广播总线；`room_actor/` 的 `RoomActorState` 由 per-room mailbox 持有。`room_actor/mod.rs` 注明已有房间的写变更经 `RoomCommandGateway`，并列出建房初始化等非 mailbox 路径。
- **持久化**：`persistence/worker.rs` 的 `PersistenceWorker` 是有界 FIFO 队列 + 直接 PostgreSQL 写入：权威事件提交成功后才向调用方 ACK，非权威事件 best-effort 丢弃计数；`persistence/pipeline.rs` 调用 `DbManager` 的幂等事务方法；`persistence/legacy.rs` 检测旧版遗留 WAL/DLQ（fail-closed）；`db.rs` 的 `DbManager` 执行连接与 `sqlx::migrate!`。Touch/Judge 用户数据由 `persistence/high_frequency/` 批量写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`。`embedded_postgres.rs` 实现默认的系统二进制内嵌 PG 子进程（`initdb`/`pg_ctl`/`createdb` + `tokio::process`；loopback-only、非 root；`enabled` 默认 `true`，无外部 `database_url`/`PM_DATABASE_URL` 时启用，外部 URL 优先；`enabled: false` 且无外部 URL 时 fail-closed），由 `main.rs` 在 `PlusServer::new` 前按 `uses_embedded_postgres()` 启动、停机最后停止；`server/config.rs` 的 `uses_embedded_postgres()`/`effective_database_url()` 决定外部/内嵌模式。
- **插件**：`plugin.rs` 管理生命周期；`wasm_host.rs` 的 `WitPluginComponent` 加载 component；`wit_host/` 实现 host API；`plugin_http.rs` 管理 HTTP/SSE 注册与卸载。
- **停机**：`main.rs` 用 `graceful_shutdown_timeout_secs` 形成共享 deadline，依次处理会话、插件、扩展持久化、高频写入与 `PersistenceWorker`；`server/config.rs` 将该值限制在 `1..=20`。

## 文档索引

- 入口与地图：`README.md`（文档表）、`docs/README.md`（文档总索引与按角色路径）；文档组织/校验/写作约定：`docs/development/docs-contributing.md`。
- 开发：`docs/development/architecture.md`、`docs/development/persistence.md`、`docs/development/data-model.md`、`docs/development/testing.md`、`docs/development/error-codes.en.md`。
- 使用/运维：`docs/deployment.md`、`docs/reference/config.md`、`docs/reference/protocol.md`、`docs/operations/troubleshooting.md`、`docs/cli.md`、`docs/features.md`、`docs/api.md`、`docs/plugin-dev.md`。
- 版本/合规：`docs/versioning.md`、`docs/privacy-policy.md`、`docs/operations/config-schema.json`。

## 构建与测试命令

完整步骤以 `.github/workflows/build.yml` 的 `check` job 为准；核心命令：

```bash
python3 scripts/sync-workspace-version.py --check
python3 scripts/check-versioning.py --check
python3 scripts/check-docs.py
python3 scripts/update-readme-benchmark.py --self-test
rustup target add wasm32-unknown-unknown
make -C phira-mp-plus-server/tests/test-plugin
sh install.sh --self-test
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets --all-features
cargo check --locked --workspace --all-targets
cargo test --locked --workspace --all-features
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```

CI `check` job 另执行 `cargo check --locked --workspace --release` 与 headless benchmark smoke；`benchmark.yml`、`windows-installer.yml`、`licenses.yml`、`docker.yml` 等见 `docs/development/testing.md` 的 CI job 表。

`db-tests` job：

```bash
PM_TEST_DATABASE_URL=postgres://pmp:pmp@localhost:5432/pmp_test \
PM_REQUIRE_PG_TESTS=1 \
cargo test --locked -p phira-mp-plus-server --all-features --test persistence_contracts
```

`embedded-pg-tests` job：在 ubuntu-latest 上确保存在 PostgreSQL 服务端二进制后运行

```bash
PM_REQUIRE_EMBEDDED_PG=1 \
cargo test --locked -p phira-mp-plus-server --all-features --test embedded_postgres_tests
```

`check-windows` job：Windows 目标 `cargo check`，并实际运行 `openuds`（Named Pipe）、`ui_client`、`persistence`、`pmp_client_cli` 测试。

## 测试入口

24 个集成测试 target（`phira-mp-plus-server/tests/*.rs`）的逐项说明、额外依赖（PG/内嵌 PG/WASM fixture）与单跑命令见 [`docs/development/testing.md`](docs/development/testing.md)；该页是测试入口的唯一维护点，新增/重命名 target 时同步更新它。

最常用：

```bash
# 全量
cargo test --locked --workspace --all-features
# 单跑某个 target（target 列表见 testing.md）
cargo test --locked -p phira-mp-plus-server --all-features --test <target>
# 文档/契约
python3 scripts/check-docs.py
cargo test --locked -p phira-mp-plus-server --all-features --test docs_contracts
cargo test --locked -p phira-mp-plus-server --all-features --test config_schema_contracts
```

## WASM fixture

`phira-mp-plus-server/tests/test-plugin/Makefile` 执行 `cargo build --target wasm32-unknown-unknown --release` 与 `wasm-tools component new`，输出 `phira-mp-plus-server/tests/test-plugin.component.wasm`；`wasm_api_tests` 从该路径读取。

## PostgreSQL 测试

`phira-mp-plus-server/tests/persistence_contracts.rs`：

- `PM_TEST_DATABASE_URL`：测试库 URL。
- `PM_REQUIRE_PG_TESTS`：设置后，缺少 URL 时 panic；未设置时相关用例直接返回。
- 升级用例以 URL 前缀连接 `postgres` 库并创建临时数据库（`old_database_with_duplicate_user_visits_upgrades_cleanly`），结束时删除。

## 环境与依赖

- `rust-toolchain.toml`：channel `1.96.0`；组件 `rustfmt`、`clippy`、`rust-src`；CI 使用 `Cargo.lock` 与 `--locked`。
- `db-tests` 使用 `postgres:16` service，数据库 `pmp_test`；`backup_admin_tests` 不需要真实 PostgreSQL。
- WASM fixture 构建需要 wasm32 target 与 `wasm-tools`（Makefile 注释列出 `cargo install wasm-tools`）。`openuds` 跨平台：`openuds/socket.rs` 按平台分发 Unix UDS（`socket_unix.rs`）/ Windows Named Pipe（`socket_windows.rs`）；`windows_service.rs` 提供 Windows 服务模式。

## 源码事实索引

- **插件能力**：`src/capabilities/mod.rs` 是唯一声明源（16 项能力、敏感标记、默认授予、WIT 函数与 api-call 方法映射；`wasm_host_helpers::required_capability` 委托该表）。manifest v2 解析顺序：wasm 内嵌 `pmp-manifest` custom section → 同级 `<stem>.manifest.json` → 旧 `<stem>.capabilities.json` sidecar → 默认授予（`plugin_manifest/embedded.rs`、`plugin_manifest/updater.rs`）。
- **OpenUDS 目录 RPC**：`capabilities`（`capabilities::catalog_json()`）与 `commands`（`CommandRegistry` 命令目录）为只读方法（`core_service::openuds::READONLY_METHODS`）；`pmp capabilities` 与 TUI `Ctrl-P`/`Tab` 补全经 daemon 获取。
- **wire**：`phira-mp/phira-mp-common/src/lib.rs` 的 `PROTOCOL_VERSION: u8 = 1`；同文件定义 packet 编解码与 `HEARTBEAT_*` 常量。
- **ABI**：`plugin_abi/mod.rs` 只声明 `abi-wit-v3`；`wit/phira-plugin.wit` 的 package/world 为 `phira:plugin` / `phira-plugin-v3`。
- **持久化权威**：PostgreSQL 是唯一持久化权威，无本地 WAL/DLQ；`persistence/worker.rs` 有界 FIFO 队列按序调用 `DbManager` 事务方法，权威事件提交成功后才 ACK 调用方（失败返回 `PersistenceError` 并置 `PersistenceHealth.degraded`，下一次权威提交成功清除）；非权威事件 best-effort（队列满/失败计入 `dropped`）。启动恢复的 `legacy-artifact-check` 检测旧版遗留 `data/persistence-worker.wal.jsonl`/`data/persistence-dead-letter.jsonl`/非 clean marker 并 fail-closed，除非 `--ignore-legacy-wal`。
- **迁移**：`docs/versioning.md` 记录 `db_schema` 取 `migrations/` 最新时间戳且只新增前向迁移；`db.rs` 调用 `sqlx::migrate!`。
- **停机**：`server/config.rs` 的 `graceful_shutdown_timeout_secs` 范围 `1..=20`；`main.rs` 停机流程使用同一 deadline，任一阶段失败返回错误。
- **健康检查**：`plugin_http.rs` 注册 `/health/live`、`/health/ready`、`/metrics`（仅 loopback 绑定可见，否则 404）、`/api/version`；`readiness_issues` 检查 shutdown、supervisor、`PersistenceHealth`（权威写入降级/worker 已关闭）与 PostgreSQL 探针。
- **内嵌 PG（默认数据库模式）**：`embedded_postgres.rs` 的 `EmbeddedPostgres::start/stop`；`EmbeddedPostgresConfig`（`enabled` 默认 `true`、`data_dir`/`port`/`user`/`database`/`binaries_dir`/`timeout_secs`）在 `server/config.rs` 的 `PlusConfig.embedded_postgres`；`uses_embedded_postgres()` = `enabled && database_url.trim().is_empty()`，显式外部 `database_url`/`PM_DATABASE_URL` 优先；`embedded_postgres.enabled: false` 且无外部 URL 校验 fail-closed；内嵌字段仅在内嵌生效时校验。`main.rs` 在 `PlusServer::new` 前启动（仅内嵌模式），在 supervisor 停止后执行 `pg_ctl stop -m fast`（失败记 `ShutdownStage::EmbeddedPostgresStop`，非零退出）；`pmp-admin`/`backup.rs` 按相同优先级从配置推导 loopback URL（默认无 embedded 块时用默认端口/库），不自动拉起/停止集群。`--init-config` 默认生成内嵌模板，`--external` 生成外部模板，`--embedded` 兼容保留；`--check-config` 输出 `database_mode = embedded|external|none`。
