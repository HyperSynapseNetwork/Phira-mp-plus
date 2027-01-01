# Changelog

近期版本摘要如下；更早版本见 GitHub Releases 与对应 tag。

## Unreleased

### Added

- 内嵌 PostgreSQL 子进程成为**默认与推荐数据库模式**（`embedded_postgres`）：使用系统 `initdb`/`pg_ctl`/`createdb` 与现有 `tokio::process`，不新增 Rust 依赖或 `Cargo.lock` 变更。无外部 `database_url`/`PM_DATABASE_URL` 时，`pmpd` 在启动前初始化并启动仅监听 `127.0.0.1` 的本地集群（非 root、Unix 数据目录 `0700`、trust + `sslmode=disable`），首次自动 initdb 并创建应用数据库，停机最后执行 `pg_ctl stop -m fast`（失败使停机非零退出），崩溃遗留集群下次启动复用；二进制缺失/权限不足/启动失败 fail-closed。
- 数据库选择与向后兼容：`embedded_postgres.enabled` 默认 `true`；显式外部 `database_url`（或 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）**优先**于内嵌默认，既有外部 PostgreSQL 配置无需修改继续工作；`embedded_postgres.enabled: false` 可显式声明外部模式（无外部 URL 时启动失败），内嵌字段仅在内嵌生效时校验。`pmpd --check-config` 新增 `database_mode = embedded|external|none` 生效模式；`--init-config` 默认生成内嵌模板，新增 `--external` 生成外部模板，`--embedded` 保留兼容；仓库根 `server_config.yml` 与首启模板默认内嵌；`pmp-admin` 按相同优先级推导 loopback URL（默认无 embedded 块时使用默认端口/库）。Linux 一键安装器 `install.sh` 默认切换为内嵌 PostgreSQL：未传 `--db-url`/`--db-url-file`（且环境变量、已有配置与 `$ETC_DIR/database_url` 中均无外部 URL）时安装 PostgreSQL 服务端包、自动探测 `initdb`/`pg_ctl`/`createdb`/`postgres` 并写入 `embedded_postgres` 配置，不启动系统 PostgreSQL 服务、不创建系统角色/数据库、不写 `/etc/pmpd/database_url`，systemd unit 不再依赖 `postgresql.service`；显式 `--db-url`/`--db-url-file` 继续走 external（配置保留 `database_url`、unit 保留 `postgresql.service` 依赖）；升级对已有外部配置保持 external、对内嵌配置保持 embedded 且不因缺少 URL 失败；`--user` 无外部 URL 时默认内嵌（需本机已有服务端二进制，缺失退出 `5`），`--no-deps` 仍要求显式 `--db-url`/`--db-url-file`；`doctor` 内嵌模式检查服务端二进制与配置。Windows `install.ps1` 当前仍要求外部 `-DbUrl`（默认内嵌为后续独立 PR）。CI 新增 `embedded-pg-tests` job；Windows 暂仅代码路径适配，建议外部 PostgreSQL。

### Added

- 宿主确认 broker 与 `pmp confirm`：daemon 内存维护宿主待确认（`confirmations: [{id, kind, origin, title, body_lines, choices, created_at_ms, expires_at_ms, danger}]`，默认 TTL 60s、上限 32 条、纯文本清洗/限长；仅 host 内部可创建，插件/WIT 不可达、不新增 capabilities/WIT 能力）；OpenUDS 新增只读 `confirmation.list` 与仅已认证宿主会话可用的 `confirmation.respond {id, choice}`（choices 白名单 `approve`/`reject`/`later`/`confirm`/`cancel`；`later` 保留 pending；未知/已处理/过期/非法 choice 返回明确 `CONFIRM_*` 错误码；TTL 到期自动拒绝并审计，审计只记 id/kind/origin/action/choice 不记 title/body；预留 `uds_pair`/`plugin_update` 类型与 provider trait，本次不接配对/插件 provider）。`pmp confirm list [--json]` / `approve <id>` / `reject <id> [--json]` 提供非交互无头处理（缺参退出 `2`、daemon 拒绝退出 `1`、绝不读 stdin 提示）；`pmp` TUI attach 先拉一次并约 1s 轮询 `confirmation.list`，header 显示三语 `[! 待确认 N]`，通用 modal 排队展示（`↑/↓`/`Enter`/`y/n`/`Esc=later`，不误批/不阻塞输入），处理结果刷新并显示；旧 daemon 无该 RPC 时忽略；`--plain`/非 TTY在 attach 时打印待确认摘要与 `pmp confirm` 命令提示、不弹窗。`docs/cli.md`、`docs/reference/openuds.md`、`docs/api.md`、`docs/features.md`、`docs/deployment.md`、`docs/development/testing.md` 同步。

### Changed

- TUI 危险命令确认与命令危险元数据：`CommandSpec` 新增 `dangerous` 标记（`exit`、`room close`、`kick`、`room kick`、`room force-move`、`ban`（含 `ban ip`）、`broadcast all`/`broadcast room`、`update apply`/`force`/`schedule`、`plugin remove`/`update`/`rollback`），`commands` RPC 每项新增 additive 的 `dangerous: bool`（旧字段、`capabilities` 16 项与 WIT 不变）；`pmp` TUI 写模式在执行危险命令前弹出通用确认 modal（命令与影响摘要、默认取消、`↑/↓` 选择、`Enter` 确认、`Esc` 取消不执行、`y/n` 快捷，取消后焦点回到输入框并保留原命令；命令面板对危险命令显示 `[danger]` 标记；保守终端使用无边框/无颜色的内联 panel），确认后才经 `cli.execute` 执行；只读模式不弹不执行，`pmp exec` 与 `--plain` 行式保持显式调用不二次确认（非交互绝不读 stdin 确认），`detach`/`logout` 不确认；确认文案三语本地化（zh-CN/en-US/zh-TW），通用 modal 组件独立于危险命令以便后续宿主确认交互复用。
- 系统聊天显示统一与去重：欢迎语首条加本地化 `[欢迎]` 前缀，谱面信息加 `[谱面]`，结算排行合并为 `[结算]` 多行消息（每条 ≤20 行/≤1500 字符，超长拆为最多 2 条并带续行前缀，赛事模式仍抑制），系统通知/封禁/踢出/关房/重试/关服统一加 `[系统]`，`_<命令>` 与聊天 `/` 管理 CLI 回显聚合/截断为最多 20 行/1500 字符（首条保留 `[CLI] > 命令` 并附截断说明，`pmp exec`/OpenUDS 512 行 API 不变）；`broadcast all/room/user` 在 CLI 与 OpenUDS 入口统一使用三语本地化前缀 `[系统广播]`/`[房间广播]`/`[管理员消息]`，房间广播写入 `chat_history` 的内容与发送内容一致；Phira 重试通知与 `phira-retry-notice` 文案统一；新增[消息显示契约](docs/message-display.md)。
- 持久化精简：取消自研本地 WAL/dead-letter（`persistence/wal/`、marker、DLQ、WAL replay/compact/ACK、恢复扫描器及 `wal inspect`/`dead-letter list/replay` 命令），PostgreSQL 成为唯一持久化权威。权威事件（`UserAuthenticated`、`UserOffline`、`UserDisconnect`、`RoundCompleted`、`RoomSnapshot`）由有界 FIFO 持久化 worker 直接执行 PostgreSQL 事务，**提交成功后才向调用方 ACK**；重试耗尽返回错误并使 `/health/ready` 降级；非权威审计/统计事件 best-effort 写入，队列满或失败丢弃并计数。Touch/Judge 用户数据保留：`mp_round_player_data`、`mp_runtime_telemetry_*` 与 `HighFrequencyWriter` 批量写入路径不变。
- 升级 fail-closed：启动恢复新增 `legacy-artifact-check`，检测旧版本遗留的非空 `data/persistence-worker.wal.jsonl` / `data/persistence-dead-letter.jsonl`、遗留 replay/临时文件或非 clean marker 时拒绝启动（文件不重放、不删除），需先用旧版本清空或显式传 `--ignore-legacy-wal`。
- 配置/备份/CLI：移除 `runtime.persistence_wal_path`、`runtime.persistence_dead_letter_path`、`runtime.startup_recovery_timeout_secs`（旧配置中的这些字段被忽略）；`pmp-admin` 备份/恢复不再包含 WAL/DLQ 与 `--allow-empty`，仅保留 config/extensions/plugins/PostgreSQL dump；`runtime` 诊断与 `/health/ready` 改报直接 PostgreSQL 写入指标（权威失败次数、丢弃计数、worker 降级/关闭）。

## 2.2.1

### Fixed

- 修复自动发布（Bump Version → Release）后 Benchmark 工作流不触发、README 性能参考数据停留在旧版本的问题：`release.yml` 在发布完成后显式 `workflow_dispatch` 触发 `benchmark.yml`（headless 一次性入口 `pmpd benchmark run ramp ... --output json --headless`），不再依赖被 GITHUB_TOKEN 抑制的 `release: published` / `workflow_run` 链；保留 `release: published` 触发以覆盖在网页手工发布的 Release。

## 2.2.0

### Added

- 插件能力声明内联与内嵌（manifest v2）：`<stem>.manifest.json` 内联 `capabilities`；manifest 可作为 wasm custom section `pmp-manifest` 内嵌进 wasm（核心 module 与 component 二进制均支持）。解析顺序：内嵌 `pmp-manifest` → 同级 `<stem>.manifest.json` → 旧 `<stem>.capabilities.json` sidecar → 默认授予；内嵌优先于同级 manifest / sidecar / `--manifest` 显式覆盖；内嵌损坏（截断、坏 UTF-8/JSON、非法 schema、未知或重复能力、重复 section）fail-closed，不回退；`plugin update` 安装内嵌版本后清理旧同级声明文件，回滚恢复旧布局。HSNPhira v2 插件迁移为 manifest 内联 + wasm 内嵌（同级 `hsnphira-v2-pmp-plugin.manifest.json` 保留用于旧 host 兼容，`capabilities.json` 移除）。
- OpenUDS 只读命令 `capabilities`（宿主能力目录）与 `commands`（控制台命令目录，来自 daemon 命令注册表）；`pmp capabilities [--json]` 改为经 OpenUDS 查询 daemon（输出契约不变；daemon 不可达时按连接错误失败）；`pmp` TUI 的 `Ctrl-P` 命令面板与 `Tab` 补全改用 daemon 下发的命令目录（移除客户端硬编码命令列表）。
- 插件管理命令 `plugin approve` / `plugin reject` / `plugin update` / `plugin rollback` / `plugin versions` 登记进命令注册表（出现在 `help all`、补全与命令面板）。

### Fixed

- 插件能力声明收口到单一源 `phira-mp-plus-server/src/capabilities/mod.rs`：api-call 方法 → 能力规则从 `wasm_host_helpers` 移入能力表，`required_capability` 委托能力表；修正能力目录 / 文档 / 运行时不一致（`phira-crypto.get-node-public-key` 归为公开 API；`phira-handler.list-handlers` 与 `request-capability` 按目录与文档要求强制 `handler` 能力）。

### Changed

- 文档：`docs/plugin-dev.md`、`docs/cli.md`、`docs/deployment.md`、`docs/features.md`、`docs/api.md` 补齐 manifest v2 内联/内嵌声明与解析顺序、更新/审批/回滚命令、OpenUDS `capabilities`/`commands` 与 `pmp capabilities` 内连；`docs/api.md` 能力表与单一源对齐；`scripts/docgen.sh` 改为从 `docs/api.md` 能力表派生（移除过期重复映射）；`scripts/check-docs.py` 增加能力表 / manifest 文档 drift 校验；`docs/development/testing.md` 补 Windows `persistence::wal` 测试与 `check-windows` 说明；`AGENTS.md` / `docs/versioning.md` 更新。

## 2.1.2

### Fixed

- 修复 Windows 上 OpenUDS 控制监听未启动的问题：`server/init.rs` 启动 OpenUDS 的代码仍带 `#[cfg(unix)]`，Windows 服务/前台健康检查通过但 `\\.\pipe\pmp-<sid>-<hash>` 不存在、`pmp status` / `pmp attach` 无法连接（os error 2）；现在 Windows 同样启动命名管道控制面。
- 修复 `session_telemetry.rs` 中 OpenUDS touches/judges 流投递被 `#[cfg(unix)]` 门控的问题；Windows 上事件/流订阅与 Unix 一致。
- 新增结构守卫测试：OpenUDS server 启动与 touches/judges 流投递不得再被 Unix-only 门控。

## 2.1.1

### Fixed

- 修复 Windows 上 WAL / instance marker 的父目录 fsync 失败导致持久化 worker 在启动恢复阶段进入 degraded、健康门禁超时（`install.ps1` exit 8）的问题：新增平台 helper `sync_parent_dir()`（Unix 保持父目录 fsync；Windows 为 no-op），WAL 新建/回滚/升级/compact/损坏备份/截断与 dead-letter 统一使用；Unix 行为与错误语义不变。
- 修复 Windows 上 WAL 追加句柄无法执行回滚截断（`set_len` Access Denied）的问题：回滚截断失败时改用独立写句柄截断，追加句柄继续在 EOF 追加。
- `check-windows` 新增 `persistence::wal` 测试（38 项，含 `sync_parent_dir` 回归与截断回滚）。

## 2.1.0

### Added

- Windows 本地控制面：OpenUDS 在 Windows 上运行于 byte-mode 命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`（`<hash>` = SID 的 SHA-256 前 12 位十六进制；`$PMP_SOCKET` / `openuds.socket_path` 可覆盖，完整管道名或裸名字均可，裸名字自动加 `\\.\pipe\` 前缀）。默认命名管道 ACL（当前用户 / SYSTEM / Administrators）+ `PIPE_REJECT_REMOTE_CLIENTS`，并在接受连接后校验客户端进程 token（同用户或 Administrators）。`pmpd` / `pmp` 在 Windows 上提供与 Unix 相同的 TUI/行式 attach、`status`/`events`/`exec`/`capabilities` 与同一套 OpenUDS 命令/事件流；`pmp --plain`/非 TTY 自动行式同样适用于 Windows。
- `pmpd --work-dir <DIR>`：在加载配置前切换工作目录，用于 Windows 服务等没有 WorkingDirectory 的托管方式。`pmpd --service`：由 Windows Service Control Manager 启动的服务模式（SCM dispatcher、RUNNING/STOP_PENDING/STOPPED 状态上报、STOP/SHUTDOWN 转发到统一优雅停机管线）；前台运行不需要 `--service`。
- Windows 测试（`check-windows` 现在实际运行测试）：Named Pipe 端点解析/SID 管道名/授权判定/独占绑定/双客户端往返单测；`ui_client` 客户端单测；进程级 `pmp_client_cli` 契约在 Windows runner 上运行（与 Unix 同一套测试，stub 绑定平台端点）。
- Windows 安装器 `install.ps1`：`install`/`upgrade`/`rollback`/`uninstall`/`doctor`/`version`；下载并校验 Windows 资产（`pmpd-windows-x86_64` → `pmpd.exe`、`pmp-windows-x86_64.exe`、`pmp-admin-windows-x86_64.exe`）、生成配置、注册自动启动的 `pmpd` Windows 服务（`--service --config ... --work-dir ...`）、设置机器级 `PMP_SOCKET` 并等待 `/health/live` + `/health/ready`；支持 `-UserMode`/`-NoService`/`-DryRun`/`-ForceConfig`/`-SelfTest` 等；`-SelfTest` 离线覆盖校验/配置/管道名/服务命令行等纯逻辑。
- `.github/workflows/windows-installer.yml`：PR 上运行 `install.ps1` 语法检查与 PowerShell 5.1/7 离线自检；`install-e2e` 为发布后 `workflow_dispatch`（windows-latest 自带 PostgreSQL，安装真实 Release 资产、注册并启动服务、校验 `pmp status`/`doctor`、卸载）。`release.yml` 将 `install.ps1` 纳入 Release 资产与 `SHA256SUMS`。
- `src/windows_service.rs`（Windows 服务托管，纯 `extern "system"` Win32 声明，不引入新 crate 依赖）；`src/openuds/socket.rs` 跨平台传输层 API，Unix 实现在 `socket_unix.rs`（行为不变），Windows 实现在 `socket_windows.rs`。

### Changed

- OpenUDS 文档与配置说明更新为“Unix UDS / Windows Named Pipe”双传输；README 修正 Windows 支持说明（`pmpd`/`pmp`/`pmp-admin` 的 Windows 构建与命名管道控制面）。
- `openuds`、`ui_client`、`core_service::openuds` 解除 Unix-only 编译限制；Windows 上 `pmpd` 不再跳过 OpenUDS，`pmp` 不再报“仅支持 Unix”。

## 2.0.0

### Breaking changes

- 产物硬改名：`phira-mp-plus-server` → `pmpd`（headless 守护进程），新增 `pmp` 控制客户端（TUI/CLI），`pmp-admin` 保留。发布资产改为 `pmpd-linux-musl` / `pmpd-linux-arm64-musl` / `pmpd-windows-x86_64`、`pmp-linux-musl` / `pmp-linux-arm64-musl` / `pmp-windows-x86_64.exe`、`pmp-admin-*`；默认配置/数据/日志/服务改为 `/etc/pmpd`、`/var/lib/pmpd`、`/var/log/pmpd`、`pmpd.service`；不保留旧名软链接或 `--embedded` 兼容。
- 本地控制面统一到 OpenUDS：删除 `local_transport` 第二套本地 RPC、内嵌 TUI/管理控制台及无子命令一体模式；移除 `--no-cli`、`serve`、`ui` 子命令；`cli_enabled` 字段保留兼容但不再启动控制台。
- OpenUDS 默认启用（`openuds.enabled: true`）；`socket_path` 留空时按 `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock` 解析；目录 `0700`、socket `0600`，接受连接时用 `SO_PEERCRED` 校验同 UID（token/direct 均适用）。
- 安装器 E2E 改为发布后手动/周检触发（新资产名在旧 Release 上不存在）。wire protocol / DB schema / WIT ABI 不变（v1 / 20261129000004 / 0.3.0）。

### Added

- `pmp` 客户端：OpenUDS 客户端库（后台读帧、request id 匹配、事件/日志流订阅、token/direct 认证）；`attach` 交互式 TUI（状态行、房间面板、日志/事件面板、命令输入、`Ctrl-P` 命令面板、`Tab` 补全、`PgUp/PgDn` 滚动、`Ctrl-B d` detach、断线提示、panic 时恢复终端）；attach 先回放当前快照与 daemon 日志环最近 200 条，再实时订阅日志与房间/用户/轮次事件；默认只读 viewer，`--write` 才允许命令输入；`--plain`/非 TTY 自动行式；`status`、`events`（时间正序、`--level` 过滤、`--follow`）、`exec`、`capabilities [--json]`。
- 新增守卫与契约测试：OpenUDS 单一控制面（无 `local_transport`）、`pmpd` headless、插件无 `ui.*` 能力/UI host 函数、`auto_update` 只选 `pmpd-*`、OpenUDS 默认启用；socket 0700/0600/同 UID；客户端多客户端广播与单客户端 detach 隔离；`pmp` 进程级行式/非 TTY/只读/命令/错误契约。
- 插件管理命令（`plugin approve/reject/update/rollback/versions`，自 1.0.116 起）与能力审批/回滚文档；`plugin` 更新只接受本地文件 + SHA-256 校验。

### Changed

- `pmpd` 日志文件默认前缀改为 `pmpd`；auto_update 只匹配 `pmpd-*` 资产；systemd unit 增加 `RuntimeDirectory=pmp`（`0700`）；Docker/compose 服务/镜像改为 `pmpd` 并安装 `pmp` 客户端；安装器安装 `pmpd` + `pmp` + `pmp-admin`，新增 `--local-client`。
- 文档同步：`docs/cli.md`、`docs/deployment.md`、`docs/api.md`、`docs/features.md`、`docs/plugin-dev.md`、`docs/development/architecture.md`、README、AGENTS.md、systemd/Docker 说明。

## 1.0.116

### Added

- 能力单一源（capabilities 目录 + `capabilities [--json]` 子命令）；CoreService 统一入口；`serve`/`ui` 本地只读控制通道（已于 2.0.0 移除）。
- 插件 manifest v2（schema 2 / api 3）、敏感权限审批（approve/reject）、`plugin update --file --sha256` 原子安装与 3 版保留、`plugin rollback`。
- 数据库连接池与语句/锁/空闲事务超时配置项（默认值安全；0 表示禁用对应超时）。

### Fixed

- accept 资源耗尽（EMFILE/ENFILE/ENOMEM/ENOBUFS）指数退避；线协议数组/映射长度上限 65,536；`QueryRoomInfo` 不再暴露隐藏房间；`ServerEvent` 稳定 event_id（WAL/DLQ 重放幂等）；OpenUDS 超大响应回 `RESPONSE_TOO_LARGE`，越界/截断整数参数被拒绝；statvfs 失败 fail-closed；benchmark `--output json` 纯净输出。

## 1.0.115

### Fixed

- `install.sh` no longer quotes `WorkingDirectory` / `ReadWritePaths` in the
  generated systemd unit, fixing `bad unit file setting` on startup.

### CI

- Installer end-to-end workflow downloads the published release assets and
  covers both system and `--user` installs; it defaults to the latest release.

## 1.0.114

### Fixed

- Installer verification is checksum-only against `SHA256SUMS`; signature and
  provenance requirements that release assets do not carry were removed.
- `pmp-admin` reads `/etc/pmpd` by default and `restore` refuses to
  run against a live service unless explicitly forced.
- Grace-period abort is bound to the original round, heartbeat readiness can
  recover after a transient failure, and a slow plugin times out without
  blocking the other plugins.
- `auto_update`, benchmark, capacity notes, `CHANGELOG` and SDK documentation
  are aligned with the actual behavior.

## 1.0.113

### Added

- `install.sh` now auto-installs missing runtime dependencies and a local
  PostgreSQL, creates the `pmp` role/database, and stores the generated URL
  in `database_url` (0600).
- `install.sh --user` installs to `~/.local` without root, writes PATH for the
  current shell (disable with `--no-modify-path`), and skips systemd/PostgreSQL
  provisioning; pass `--db-url`/`--db-url-file`.
- `PMP_BASE_URL` overrides the release download base; downloads show progress
  on a TTY and use `TMPDIR`; x86_64 CPU feature hints are printed.
- `Bump Version` can dispatch the Release workflow directly (`actions: write`).

- Release pipeline: `Bump Version` accepts optional multi-line release notes,
  writes them into the annotated tag, and `Release` uses them as the GitHub
  release description (falling back to the commit log since the previous tag).
  Release tags must point at a commit that is an ancestor of `origin/main`.
- Release quality gate now also runs `cargo fmt --check` and
  `scripts/check-docs.py`.
- Docker Compose requires `POSTGRES_PASSWORD` from `.env` (see
  `.env.example`); no default password is shipped.

### Security

- `redact_sensitive` is a single-pass scanner again; the previous loop could
  re-match its own replacement and grow until OOM. Redaction now runs on every
  log sink (file, stdout, TUI, OpenUDS history) and keeps JSON log lines
  parseable.
- Plugin TCP `connect` rejects loopback/private/link-local/metadata targets
  and connects to the validated address (no re-resolution) unless
  `allow_private_network` is set. Plugin HTTP pins the validated DNS answer.
- `sse.register_stream`/`http.register_route` always use the calling plugin's
  identity; unknown capability methods fail closed.
- Auto-update: HTTPS-only + TLS 1.2, GitHub-only redirects, 128 MiB cap,
  asset-name sanitisation, `Content-Range` validation, prerelease-aware
  version comparison, downgrade rejection and refusal to self-replace in
  containers/systemd/read-only deployments.
- Default `http_bind_address` is loopback; production rejects `0.0.0.0`
  without an explicit opt-in.

### Changed

- Graceful shutdown budget defaults to 20s; a second SIGINT force-exits.
- Auto-update finishes through the shared shutdown pipeline and exits with the
  restart code instead of spawning a replacement process.
- Default welcome copy no longer advertises third-party sites.
- Plugin documentation no longer advertises `max_concurrent_calls`: plugin
  calls are serialized per instance and the setting was never parsed.
- Privacy policy retention wording now matches DEC-08 (core data kept,
  events/telemetry default to 30 days via `table_retention`).

### Fixed

- Room state machine: admin start no longer wedges a room, monitor ready is a
  no-op, and unknown `no room` traffic is sampled at debug level.
- PostgreSQL/WAL: JSONB round-batches, retention batching, marker fail-closed,
  and user/IP/room bans are authoritative in PostgreSQL.
- CLI: benchmark durations reject overflow, `runtime status` no longer blocks
  the async worker, dead-letter replay is bounded, and admin IDs roll back on
  persistence failure.
- Benchmark reports label their sandbox evidence boundary in text, markdown
  and JSON.
- i18n falls back from `zh-Hant`/`zh-HK` to the traditional bundle and from
  `zh-Hans` to simplified instead of English.

## 1.0.112

### Added

- Release runs refresh a README benchmark block from a CI sandbox run, kept as
  a version-to-version trend (virtual sessions/rooms, explicitly not a
  capacity promise).
- `pmp-admin` restore performs a real `pg_restore` plus file restore, with
  `--dry-run`, `--yes` and `--overwrite`; backup covers PostgreSQL, config,
  WAL/DLQ, extensions and plugins.

### Changed

- Graceful shutdown uses a 20s internal budget and returns a non-zero exit code
  when any stage fails.
- Config reload is one implementation shared by CLI and OpenUDS
  (`server.config_reload`).
- Retention follows DEC-08: core data kept, events/telemetry 30 days by
  default.
- Dependencies converge and wasmtime moves to 36.0.24.

### Fixed

- Authentication, reconnect, room-state and persistence fixes from the audit
  batch: ghost online sessions, stale-round commands, JSONB round batches,
  fail-closed WAL markers and backup/query error propagation.
- Timed-out plugin calls are cancelled and cannot write state afterwards; room
  field keys are normalized.

## 1.0.57

Baseline release documented in `docs/`.
