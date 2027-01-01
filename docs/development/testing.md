# 测试指南

本文件是测试入口的唯一维护点：测试目标、本地命令、PostgreSQL/内嵌 PostgreSQL 测试与 CI job。CI 权威配置是 `.github/workflows/build.yml`（以及 `benchmark.yml`、`windows-installer.yml` 等）。

## 本地命令

```bash
# 快速校验（文档 / 版本 / 安装器 / README 性能块生成器）
python3 scripts/check-docs.py
python3 scripts/check-versioning.py --check
python3 scripts/sync-workspace-version.py --check
python3 scripts/update-readme-benchmark.py --self-test
sh install.sh --self-test

# Rust 门禁（与 CI `check` job 对应；本机无法运行 cargo 时以 CI 为准）
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets --all-features
cargo check --locked --workspace --all-targets
cargo test --locked --workspace --all-features
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```

> CI `check` job 还执行 `cargo check --locked --workspace --release` 与 headless benchmark smoke（`pmpd benchmark run ramp ... --output json --headless`）；完整步骤见 `.github/workflows/build.yml`。WASM fixture 构建命令见下文。

`cargo test` 运行各 crate `src/` 内的单元测试和 `phira-mp-plus-server/tests/*.rs` 集成测试。

## 集成测试目标

单跑某个 target：

```bash
cargo test --locked -p phira-mp-plus-server --all-features --test <target>
# 只跑某个测试函数：
cargo test --locked -p phira-mp-plus-server --all-features --test <target> <test_name> -- --nocapture
```

`phira-mp-plus-server/tests/*.rs` 共 24 个 target：

| target | 内容 | 额外依赖 |
|---|---|---|
| `admin_command_contracts` | 管理 `_` 命令解码与 `--` 续行 | — |
| `auth_concurrency_contracts` | 认证回滚、锁顺序、注册代次（含扫描 `src/session.rs` 等源码的结构化断言） | — |
| `backup_admin_tests` | `#![cfg(unix)]`；启动 `pmp-admin`，注入 fake `pg_dump`/`pg_restore`；含默认内嵌/显式外部 URL 推导 | — |
| `chart_duration_tests` | 谱面时长状态机：切图清旧时长/忽略过期探测、失败回退、合理性闸门与进度通知去重 | — |
| `command_surface_contracts` | 命令 audience、数量上限、帮助文本；已移除旧命令/能力的守卫 | — |
| `config_cli_tests` | `pmpd --check-config` / `--init-config` / 首启模板的进程级契约：默认内嵌、`--external`、默认配置走内嵌、显式外部 URL/`PM_DATABASE_URL` 优先、显式禁用/非法内嵌 fail-closed、`database_mode` 报告 | — |
| `config_schema_contracts` | 配置 schema 默认值 ↔ `PlusConfig::default()` / `PhiraHttpPolicy::default()`、顶层键往返与 `CONFIG_SUMMARY_ROWS` tier 计数、`compatibility` 范围与 `validate()` 边界（含负对照） | — |
| `control_plane_contracts` | OpenUDS 单一控制面/headless 守卫；`pmp` 经 daemon 获取目录、无硬编码命令列表 | — |
| `core_service_adapters` | OpenUDS 只读方法经 CoreService 分发与 parity（含 `capabilities`/`commands`/`confirmation.list`）与宿主确认 `confirmation.respond`/鉴权契约 | — |
| `docs_contracts` | README、`docs/`、`server_config.yml`、`config-schema.json` 与代码契约（含负对照） | — |
| `embedded_postgres_tests` | 内嵌 PostgreSQL 子进程启动/复用/迁移/停止 | 系统 `initdb`/`pg_ctl`/`createdb`（见下文） |
| `message_display_tests` | 房主变更/管理员开局只广播官方协议消息（不重复追加系统聊天）；系统房主保留说明聊天；三语消息前缀、清洗、欢迎语首行前缀、结算合并/上限/续条/溢出、赛事抑制、`_`/`/` CLI 输出摘要与 512 行 API 上限、广播前缀入口统一与房间历史一致性、三语 FTL 键集 | — |
| `persistence_contracts` | PG JSONB/迁移/留存、直接 PostgreSQL 权威（commit-then-ack/原子回滚/降级恢复）、遗留 WAL/DLQ fail-closed | `PM_TEST_DATABASE_URL`（部分用例）；见下文 |
| `phira_http_contracts` | 扫描 Phira HTTP 客户端源码路径与禁用模式 | — |
| `plugin_timeout_tests` | 插件调用超时/取消语义 | — |
| `plugin_updater` | manifest v2/内嵌 `pmp-manifest`、敏感能力审批、更新/回滚/3 版保留 | — |
| `pmp_client_cli` | `pmp` 进程级契约（行式/只读/命令/`capabilities`/`pmp confirm` 经 OpenUDS） | — |
| `reload_contracts` | 配置热重载契约 | — |
| `room_state_machine_tests` | 通过 `room_actor/test_harness.rs` 驱动真实 `RoomCommandHandler` 与 ready 倒计时 | — |
| `sse_tests` | `SseHub` 与 `PluginHttpServer` 的 SSE 广播、注册、卸载 | — |
| `supervisor_contracts` | Supervisor 任务回收/失败上报契约 | — |
| `wasm_api_tests` | `#[cfg(feature = "wit-bindgen")]`；加载 `test-plugin.component.wasm` | WASM fixture |
| `wasm_lifecycle_tests` | 检查 fixture 文件存在；验证 `abi-wit-v3` | WASM fixture |
| `wit_abi_contracts` | 校验 `wit/phira-plugin.wit`、`plugin_abi` 与文档一致性 | — |

说明：

- 部分 target 包含直接读取 `src/` 的**结构守卫**（`auth_concurrency_contracts`、`control_plane_contracts`、`phira_http_contracts`、`reload_contracts`、`supervisor_contracts`）；移动/重命名被断言的函数、路径或文本时需同步更新这些测试。
- 只依赖 `test_harness` 的用例（`room_state_machine_tests`）不启 PostgreSQL、插件或网络；改动房间状态机时优先在这里补行为测试。

## 模块 → 测试入口（按需维护）

| 改动范围 | 首选测试 / 守卫 |
|---|---|
| `session*.rs`、认证、命令分发 | `auth_concurrency_contracts`、`pmp_client_cli`、`session.rs` 内单元测试、`room_state_machine_tests` |
| `room_actor/`、房间命令 | `room_state_machine_tests`（`test_harness`）、`admin_command_contracts`、`command_surface_contracts` |
| `server/config.rs`、`server/reload.rs` | `reload_contracts`、`config.rs` 单测、`docs_contracts`、`config_schema_contracts` |
| `persistence/`、`db.rs`、`migrations/` | `persistence_contracts`（`db-tests`）、`embedded_postgres_tests`、`backup_admin_tests` |
| `plugin*.rs`、`wasm_host.rs`、`wit_host/`、`wit/` | `wasm_api_tests`、`wasm_lifecycle_tests`、`wit_abi_contracts`、`plugin_updater`、`plugin_timeout_tests` |
| `openuds/`、`core_service/`、`capabilities/` | `control_plane_contracts`、`core_service_adapters`、`pmp_client_cli`、`openuds` 内单元测试 |
| `ui_client/`（TUI / modal）、`cli/commands/specs/` | `ui_client/modal.rs` 单元测试（modal 状态机、正文清洗/截断）、`ui_client/tui.rs` 单元测试（危险命令确认、宿主确认轮询/badge/队列/later/只读模式、`TestBackend` 渲染）、`command_surface_contracts`、`core_service_adapters`、`pmp_client_cli` |
| `confirmation.rs`、`openuds/dispatch.rs`、`bin/pmp.rs` | `confirmation.rs` 单元测试（broker 状态机/并发/幂等/过期/审计/provider 扩展）、`core_service_adapters`（`confirmation.*` 契约与鉴权）、`control_plane_contracts`（宿主专属/无插件能力守卫）、`pmp_client_cli`（`pmp confirm` 与行式提示） |
| `cli/commands/`、`cli.rs` | `command_surface_contracts`、`admin_command_contracts`、`pmp_client_cli` |
| `server/snapshot.rs`、`server/query.rs` | `core_service_adapters`、`phira_http_contracts`、`server/query.rs` 内 parity 单测 |
| `benchmark/`、README 性能块 | `build.yml` 的 headless benchmark smoke、`scripts/update-readme-benchmark.py --self-test` |
| `docs/`、README、`server_config.yml`、`config-schema.json` | `docs_contracts` + `config_schema_contracts` + `scripts/check-docs.py` |
| `install.sh`/`install.ps1` | `install.sh --self-test`、`install.ps1 -SelfTest`、`deploy-config` job |

该表是导航而非穷举；新增/重命名 target 时同步本表。

## WASM fixture

`wasm_api_tests` 和 `wasm_lifecycle_tests` 读取 `phira-mp-plus-server/tests/test-plugin.component.wasm`。fixture 由 `tests/test-plugin` crate 构建，CI 在测试前执行：

```bash
rustup target add wasm32-unknown-unknown
make -C phira-mp-plus-server/tests/test-plugin
```

`tests/test-plugin/Makefile` 调用 `cargo build --target wasm32-unknown-unknown --release` 和 `wasm-tools component new`。构建需要 `wasm-tools`；Makefile 注释中列出的安装命令是 `cargo install wasm-tools`。

## PostgreSQL 集成测试

`persistence_contracts` 中需要数据库的用例读取两个环境变量：

- `PM_TEST_DATABASE_URL`：测试库连接 URL。
- `PM_REQUIRE_PG_TESTS`：设置后，缺少 `PM_TEST_DATABASE_URL` 时 panic；未设置时相关用例直接返回。

CI 的 `db-tests` job 使用 `postgres:16`，执行：

```bash
PM_TEST_DATABASE_URL=postgres://pmp:pmp@localhost:5432/pmp_test \
PM_REQUIRE_PG_TESTS=1 \
cargo test --locked -p phira-mp-plus-server --all-features --test persistence_contracts
```

升级用例 `old_database_with_duplicate_user_visits_upgrades_cleanly` 使用 URL 前缀连接 `postgres` 库、创建临时数据库并在结束时删除，测试账号需要建库权限。

直接 PostgreSQL 权威用例（`PersistenceWorker::spawn` + 隔离临时库）覆盖：认证/离线提交成功后才返回、同一认证事件幂等不重复计数、`RoundCompleted` 单事务原子提交与重放幂等、事务失败回滚且不部分提交并触发就绪降级、后续权威提交清除降级、非权威写入失败只计数不降级；遗留 WAL/DLQ 工件检测与 fail-closed 提示不依赖 PostgreSQL，在 `check` job 也会运行。

## 内嵌 PostgreSQL 集成测试

`embedded_postgres_tests` 启动真实的内嵌 PostgreSQL 子进程（`initdb` → `pg_ctl start` → `createdb` → 迁移 → 复用 → `pg_ctl stop`），需要系统 PostgreSQL 服务端二进制（`initdb`/`pg_ctl`/`createdb`）。查找顺序：`PM_EMBEDDED_PG_BIN_DIR` → `PATH` → 常见安装目录（`/usr/lib/postgresql/*/bin` 等）。缺少二进制时用例直接返回；设置 `PM_REQUIRE_EMBEDDED_PG=1` 时缺失会 panic。

默认数据库选择与配置兼容性由 `config.rs` 单元测试与 `config_cli_tests` 覆盖：默认配置（无 `database_url`、无 `embedded_postgres` 块）走内嵌；显式 `database_url`/`PM_DATABASE_URL` 走外部且优先于内嵌默认；`embedded_postgres.enabled: false` + 外部 URL 允许、无外部 URL fail-closed；内嵌模式下非法字段（如端口 80、含空格 `data_dir`）fail-closed；`--init-config` 默认生成内嵌模板、`--external` 生成外部模板、`--embedded` 保持兼容；仓库根 `server_config.yml` 与首启模板默认内嵌并通过 `--check-config`。

CI 的 `embedded-pg-tests` job 在 ubuntu-latest 上安装缺失的 `postgresql` 服务端包后执行：

```bash
PM_REQUIRE_EMBEDDED_PG=1 \
cargo test --locked -p phira-mp-plus-server --all-features --test embedded_postgres_tests
```

该用例必须在非 root 用户下运行（PostgreSQL 服务端拒绝 root）；Windows 暂不在 CI 覆盖（见 `docs/deployment.md` 内嵌 PG 限制说明）。

## CI job

| workflow / job | 内容 |
|---|---|
| `build.yml` / `check` | 版本脚本、`scripts/check-docs.py`、README benchmark updater self-test、WASM fixture 构建、`install.sh --self-test`、fmt、check（all-features / 默认 / release）、`cargo test --locked --workspace --all-features`、headless benchmark smoke、clippy |
| `build.yml` / `db-tests` | 真实 PostgreSQL `persistence_contracts` |
| `build.yml` / `embedded-pg-tests` | 安装系统 PostgreSQL 服务端二进制后运行 `embedded_postgres_tests`（内嵌子进程启动/复用/迁移/停止） |
| `build.yml` / `check-windows` | 面向 `x86_64-pc-windows-msvc` 的 `cargo check`，并实际运行 Windows 测试：`openuds`（Named Pipe 端点/SID 管道名/授权/独占绑定/双客户端往返）、`ui_client`（客户端单测）、`persistence`（持久化 worker/遗留检测/消息/统计等单测）、`pmp_client_cli`（进程级契约，stub 绑定平台端点） |
| `build.yml` / `license-check` | `cargo about` 生成并比对 `THIRDPARTY_LICENSES` |
| `build.yml` / `deploy-config` | 校验 `docker-compose.yml`、`.dockerignore`、systemd unit |
| `build.yml` / `build` | 仅在 `main` push 执行发布矩阵构建（正式发布由 `release.yml` 在 tag 上执行） |
| `benchmark.yml` / `benchmark` | Release 后/手动触发，无头 benchmark 并更新 README 性能参考块 |
| `windows-installer.yml` / `self-test`、`install-e2e` | `install.ps1` 语法解析 + 离线 `-SelfTest`（PowerShell 5.1/7）；`install-e2e` 仅 `workflow_dispatch`（发布后真机安装/服务/`pmp status`/`doctor`/卸载） |
| `licenses.yml` / `regenerate` | 定时/手动重新生成许可证清单 |
| `docker.yml` / `build` | 容器镜像构建 |

若 CI 失败，优先在本机复现对应 target；本机无法运行 cargo 时读取 Actions 原始日志定位（`gh run view --json jobs` + Actions REST 日志），定位到文件:行后再修。
