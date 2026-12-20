# 测试指南

本文件只列仓库中实际存在的测试目标与命令。CI 权威配置是 `.github/workflows/build.yml`。

## 本地命令

```bash
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets --all-features
cargo check --locked --workspace --all-targets
cargo test --locked --workspace --all-features
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
python3 scripts/sync-workspace-version.py --check
python3 scripts/check-versioning.py --check
sh install.sh --self-test
```

`cargo test` 运行各 crate `src/` 内的单元测试和 `phira-mp-plus-server/tests/*.rs` 集成测试。

## 集成测试目标

单跑某个目标：

```bash
cargo test --locked -p phira-mp-plus-server --all-features --test <target>
```

| target | 内容 |
|---|---|
| `admin_command_contracts` | 管理 `_` 命令解码与 `--` 续行 |
| `auth_concurrency_contracts` | 认证回滚、锁顺序、注册代次；扫描 `src/session.rs` 等源码做结构化断言 |
| `backup_admin_tests` | `#![cfg(unix)]`；启动 `pmp-admin` 二进制，注入 fake `pg_dump` |
| `embedded_postgres_tests` | 内嵌 PG 子进程启动/复用/迁移/停止（需系统 PostgreSQL 服务端二进制；`PM_REQUIRE_EMBEDDED_PG=1` 时缺失即失败，`PM_EMBEDDED_PG_BIN_DIR` 可指定 bin 目录）；见下文 |
| `command_surface_contracts` | 命令 audience、数量限制、帮助文本 |
| `docs_contracts` | README、`docs/`、`server_config.yml`、config-schema 与代码契约 |
| `persistence_contracts` | PG JSONB/迁移/留存、直接 PostgreSQL 权威（commit-then-ack/原子回滚/降级恢复）、遗留 WAL/DLQ fail-closed；PG 用例见下文 |
| `phira_http_contracts` | 扫描 Phira HTTP 客户端源码路径与禁用模式 |
| `room_state_machine_tests` | 通过 `room_actor/test_harness.rs` 驱动真实 `RoomCommandHandler` |
| `sse_tests` | `SseHub` 与 `PluginHttpServer` 的 SSE 广播、注册、卸载 |
| `wasm_api_tests` | `#[cfg(feature = "wit-bindgen")]`；加载 `test-plugin.component.wasm` |
| `wasm_lifecycle_tests` | 检查 fixture 文件存在；验证 `abi-wit-v3` |
| `wit_abi_contracts` | 校验 `wit/phira-plugin.wit`、`plugin_abi` 与文档一致性 |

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

CI 的 `embedded-pg-tests` job 在 ubuntu-latest 上安装缺失的 `postgresql` 服务端包后执行：

```bash
PM_REQUIRE_EMBEDDED_PG=1 \
cargo test --locked -p phira-mp-plus-server --all-features --test embedded_postgres_tests
```

该用例必须在非 root 用户下运行（PostgreSQL 服务端拒绝 root）；Windows 暂不在 CI 覆盖（见 `docs/deployment.md` 内嵌 PG 限制说明）。

## CI job

| job | 内容 |
|---|---|
| `check` | 版本脚本、`scripts/check-docs.py`（链接/路径/WIT/CLI/能力表 drift）、WASM fixture、`install.sh --self-test`、fmt、check（all-features 与默认 features）、test、clippy |
| `db-tests` | 真实 PostgreSQL `persistence_contracts` |
| `embedded-pg-tests` | 安装系统 PostgreSQL 服务端二进制后运行 `embedded_postgres_tests`（内嵌子进程启动/复用/迁移/停止） |
| `check-windows` | 面向 `x86_64-pc-windows-msvc` 的 `cargo check`，并实际运行 Windows 测试：`openuds`（Named Pipe 端点/SID 管道名/授权/独占绑定/双客户端往返）、`ui_client`（客户端单测）、`persistence`（持久化 worker/遗留检测/消息/统计等单测）、`pmp_client_cli`（进程级契约，stub 绑定平台端点） |
| `license-check` | `cargo about` 生成并比对 `THIRDPARTY_LICENSES` |
| `deploy-config` | 校验 `docker-compose.yml`、`.dockerignore`、systemd unit |
| `build` | 仅在 `main` push 执行发布矩阵构建 |
| `windows-installer` | `install.ps1` 语法解析 + 离线 `-SelfTest`（Windows PowerShell 5.1 与 PowerShell 7）；`install-e2e` 仅 `workflow_dispatch`（发布后对真实 Windows 资产安装/服务/`pmp status`/`doctor`/卸载） |
