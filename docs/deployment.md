# Phira-mp+ 部署与运维

本文档涵盖 PMP 的环境配置、`server_config.yml` 配置说明、备份/恢复、升级/回滚、容量规划与排障。配置的 JSON Schema 见 [`operations/config-schema.json`](operations/config-schema.json)。

---

## 一键安装与生命周期（推荐）

无需克隆仓库，直接使用发布页脚本：

```sh
curl -fsSL https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.sh -o install.sh
sudo sh install.sh
```

下载通过 HTTPS 完成，并用 Release 的 `SHA256SUMS` 校验每个二进制；缺失或不匹配时退出 `4`。

默认 `install` 未指定 `--db-url`/`--db-url-file` 时会自动准备本机 PostgreSQL：识别 `apt-get`/`dnf`/`yum`/`apk`，安装缺失的 `curl`、`ca-certificates` 与 PostgreSQL，启动数据库，创建角色 `pmp` 和数据库 `phira_mp_plus`，并把随机密码写入 `/etc/pmpd/database_url`（`0600`）。使用外部数据库传 `--db-url`/`--db-url-file`；完全跳过自动依赖传 `--no-deps`（此时必须自备数据库）。`--dry-run` 只打印将执行的包与建库动作，不改系统。

用户级安装（无需 root，不创建 systemd，也不会安装依赖或 PostgreSQL）：

```sh
sh install.sh --user --db-url 'postgres://user:password@host:5432/phira_mp_plus'
```

默认目录：`PREFIX=~/.local`（二进制在 `~/.local/bin`）、`ETC_DIR=~/.config/pmpd`、`DATA_DIR=~/.local/share/pmpd`、`LOG_DIR=~/.local/state/pmpd/log`、`BACKUP_DIR=~/.local/state/pmpd/backups`；可用 `--prefix`/`--etc-dir`/`--data-dir`/`--log-dir`/`--backup-dir` 覆盖。未提供 `--db-url`/`--db-url-file` 时退出 `5`。安装会把 `$PREFIX/bin` 幂等写入当前 shell 的 rc（bash/zsh/fish/sh/ash，带 `# pmpd` 标记），`--no-modify-path` 关闭；GitHub Actions 写入 `$GITHUB_PATH`。`install`/`upgrade`/`rollback`/`uninstall`/`doctor` 均支持 `--user`；升级保留 `.bak`，卸载默认保留 data/config。

| 命令 | 说明 |
|---|---|
| `install`（默认） | 安装二进制与 `pmp-admin`、生成配置/systemd、健康检查（`--user` 时无 systemd/健康门禁） |
| `upgrade` | 校验新版本、备份并重启；健康失败自动回滚（不可逆迁移时退出 9；`--user` 仅替换二进制并保留 `.bak`） |
| `rollback` | 恢复 `.bak` 二进制并重启（`--user` 仅替换二进制） |
| `uninstall` | 停止并移除服务；默认保留 data/config/log（`--user` 不修改 shell rc） |
| `doctor` | 检查环境、配置、服务与数据库 |
| `version` | 打印已安装版本 |

常用选项：`--version vX.Y.Z`、`--db-url` / `--db-url-file`、`--no-deps`、`--user`、`--no-modify-path`、`--prefix`、`--data-dir`、`--log-dir`、`--backup-dir`、`--no-service`、`--print-config`、`--non-interactive --json`、`--dry-run`、`--local-admin PATH`；完整列表见 `./install.sh --help`。

退出码：`0` 成功；`2` 用法；`3` 环境不支持；`4` 下载/校验失败；`5` 数据库/依赖；`6` 配置；`7` 服务；`8` 健康失败；`9` 不可逆迁移后拒绝自动回滚。Linux 安装器支持 x86_64/aarch64；Windows 使用下一节的 `install.ps1`；不支持 macOS 服务端。

升级前保存二进制 `.bak`、`VERSION.bak`、配置副本与 DB schema 快照；下载受限时可设置 `HTTPS_PROXY`，或用 `--version vX.Y.Z` / `--local-binary PATH` 跳过在线查询。下载默认走 GitHub Releases，版本查询或下载失败时会自动回退 Gitee Releases 镜像；也可用 `PMP_BASE_URL=https://mirror.example/pmp`（或 `--base-url`）指向自建镜像/代理，必须为 `https://`，尾随 `/` 会归一化，镜像需提供相同 release 目录结构（显式基址不自动回退，建议同时指定 `--version`）。TTY 且非 `--json` 时显示下载进度条，否则保持安静；磁盘写满（curl 23）会给出明确提示。

发布产物为静态 musl；x86_64 为通用 baseline（不要求 AVX2），安装前会检查 `/proc/cpuinfo` 的 `sse4_2`/`popcnt`，缺失时仅告警、不中止安装。

## Windows 安装与 Windows 服务

Windows x86_64 使用发布页的 `install.ps1`（PowerShell 5.1+；Windows 10/11 或 Server 2019+）。安装器**不会**自动安装 PostgreSQL：请先准备可访问的 PostgreSQL，并用 `-DbUrl` 或 `-DbUrlFile` 传入连接串（首次安装必填）；注册/启动 Windows 服务需要管理员 PowerShell。

```powershell
Invoke-WebRequest https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.ps1 -OutFile install.ps1
.\install.ps1 install -Version v2.1.0 -DbUrl 'postgres://pmp:password@127.0.0.1:5432/phira_mp_plus'
```

- **下载与校验**：从 GitHub Releases 下载 `pmpd-windows-x86_64`（保存为 `pmpd.exe`）、`pmp-windows-x86_64.exe`、`pmp-admin-windows-x86_64.exe`，逐个用 `SHA256SUMS` 校验；失败退出 `4`。可用 `-BaseUrl`（或 `PMP_BASE_URL`）指向镜像，或用 `-LocalBinary`/`-LocalClient`/`-LocalAdmin` 离线安装。
- **目录**：`%ProgramFiles%\pmpd\bin`（`pmpd.exe`、`pmp.exe`、`pmp-admin.exe`、`VERSION`）；`%ProgramData%\pmpd`（`server_config.yml`、`data\`、`plugins\`、`log\`、`backups\`）；`-UserMode` 时改用 `%LOCALAPPDATA%\Programs\pmpd` 与 `%LOCALAPPDATA%\pmpd`。
- **服务**：注册名为 `pmpd`（`-ServiceName` 可改）的自动启动 Windows 服务，命令行 `"<Prefix>\bin\pmpd.exe" --service --config "<DataDir>\server_config.yml" --work-dir "<DataDir>"`，默认以 `LocalSystem` 运行（`-ServiceAccount` 可改；LocalSystem/LocalService/NetworkService 直接设置，其余账户需预先具备服务登录权限）。安装器设置机器级 `PMP_SOCKET=\\.\pipe\pmp-<service-sid>-<hash12>`，启动服务后轮询 `http://127.0.0.1:<HttpPort>/health/live` 与 `/health/ready`；失败退出 `8` 并打印 `Get-Service`/`sc.exe query`/`sc.exe qc` 与日志尾部诊断。
- **命令**：`install`（默认）、`upgrade`（先备份当前二进制为 `*.bak`，启动/健康失败自动恢复旧版）、`rollback`（恢复 `.bak` 并重启）、`uninstall`（停止并删除服务、移除二进制/PATH 条目/安装器管理的 `PMP_SOCKET`；默认保留数据与配置，`-Purge -Yes` 才清理）、`doctor`（二进制/配置/服务/健康/数据库/OpenUDS）、`version`。
- **选项摘要**：`-Version`、`-BaseUrl`、`-LocalBinary`/`-LocalClient`/`-LocalAdmin`、`-Prefix`、`-DataDir`、`-ServiceName`、`-ServiceAccount`、`-UserMode`、`-NoService`、`-NoModifyPath`、`-Yes`、`-DbUrl`、`-DbUrlFile`、`-Port`、`-HttpPort`、`-HttpBind`、`-ServerName`、`-AdminIds`、`-ForceConfig`、`-NonInteractive`、`-DryRun`、`-SelfTest`、`-Help`；完整说明见 `.\install.ps1 -Help`。
- **退出码**：`0` 成功；`1` 未预期错误/自检失败；`2` 用法；`4` 下载/校验；`5` 数据库/配置；`6` 配置写入；`7` 服务/安装；`8` 健康失败。
- **行为细节**：`-HttpPort` 为 1–65535（0 被拒绝；已有配置若 `http_port: 0` 会在健康门禁失败并退出 `8`）；首次安装必须提供数据库 URL；已有配置默认保留（`-ForceConfig` 覆盖前会备份到 `DataDir\backups`）；`install` 覆盖现有安装时先备份 `.bak`；`upgrade` 允许显式指定较旧版本（同版本且无本地覆盖时为空操作），回退优先用 `rollback`；`-UserMode` 不注册服务、不做健康门禁、不设置机器级 `PMP_SOCKET`、无需管理员；`-Purge` 在非交互模式需同时给 `-Yes`。
- **OpenUDS**：服务模式下客户端管道名由服务账户 SID 决定，安装器已写入机器级 `PMP_SOCKET`，管理员终端直接运行 `pmp attach` / `pmp status` 即可；前台运行（`pmpd.exe --config ... --work-dir ...` 不带 `--service`）按当前用户 SID 生成管道，无需 `PMP_SOCKET`。
- **验证**：`.github/workflows/windows-installer.yml` 的 `self-test` job 在 PR 上离线运行（Windows PowerShell 5.1 与 PowerShell 7）；`install-e2e` job 为发布后手动触发（`workflow_dispatch`，输入 `release_version`），在 windows-latest 上使用自带 PostgreSQL 安装真实 Release 资产、注册并启动服务、校验 `pmp status`/`doctor` 后卸载。首次真实 E2E 在包含 `--service` 的 2.1.0 发布后执行。

---

> [!IMPORTANT]
> 以下为手动、容器与发行版部署方式，仅在一键安装不可用时使用。

## 一、环境配置

PMP 需要 **PostgreSQL**。外部模式下 `database_url` **必填**（留空会启动失败），也可通过环境变量 `PM_DATABASE_URL` 指定；也可以启用 `embedded_postgres` 由 `pmpd` 管理本机 PostgreSQL 子进程（见下文「内嵌 PostgreSQL 子进程」）。

### 安装 PostgreSQL（Ubuntu/Debian）

```bash
sudo apt update && sudo apt install -y postgresql
sudo systemctl start postgresql
```

### 配置数据库

```bash
# 外部模式：database_url 必填，不能留空；内嵌模式见 embedded_postgres
sudo -u postgres psql -c "ALTER USER postgres PASSWORD 'your_password';"
sudo -u postgres createdb phira_mp_plus
```

> 外部模式下 `database_url` **必填**（留空会启动失败）：PMP 需要 PostgreSQL 连接。
> 数据库需先创建（`createdb`），PMP 启动后自动 sqlx 迁移建表。
> 以非 postgres 用户运行时，`localhost` 走密码认证，需先设置 postgres 密码（`ALTER USER`）。
> 不想手工准备 PostgreSQL 时，可改用下方 `embedded_postgres` 内嵌子进程模式。

### 启动（环境变量方式）

```bash
PM_DATABASE_URL="postgres://postgres:your_password@localhost:5432/phira_mp_plus" ./pmpd-linux-musl
# （如需自定义其它配置，可用 --config 指定 server_config.yml）
```

配置加载优先级：**YAML < 环境变量（`PM_DATABASE_URL`）< CLI 参数**。

---

## 服务发现（SRV）

PMP 不发布 mDNS；如客户端依赖 `_phira._tcp` SRV 记录，请在 DNS/反向代理侧配置，使记录指向同一 TCP 游戏端口：

```dns
_phira._tcp.example.com. 300 IN SRV 0 5 12346 game.example.com.
```

`Target` 必须是客户端可解析的主机名，`Port` 必须与 `port`（默认 12346）一致；HTTP 端口不参与该记录。

## 二、配置说明

本文档说明 `server_config.yml`、运行时数据文件和常见环境变量。示例配置见项目根目录的 [`server_config.yml`](../server_config.yml)。

> **编译特性**：当前默认特性为 `postgres` 和 `wit-bindgen`，常规 `cargo build --release` 已包含 PostgreSQL 与完整 WIT 插件系统。需要裁剪功能时再使用 `--no-default-features`。

> **注意**：`http_port` 是内部 HTTP/SSE/WebSocket 端口，不应直接暴露到公网。

### 配置加载规则

- 默认读取项目当前工作目录下的 `server_config.yml`。
- 可用 `--config <FILE>` 指定其他 YAML 配置文件。
- 配置文件不存在时自动生成完整模板；生成需要创建父目录并写盘。父目录不可创建、目标不可写、写盘后被截断或生成内容无法被 `config reload` 解析时，启动直接失败并返回非零退出码，错误信息包含具体路径与权限提示；不会静默降级为默认配置。
- 配置文件存在但 YAML 解析失败或校验不通过时直接拒绝启动。
- YAML 可以只写需要覆盖的字段，其余字段使用结构体默认值；未知字段会被忽略。
- 只有显式提供的命令行参数才覆盖 YAML：`--port`、`--http-port`、`--forwarded-http-port`、`--monitor`、`--plugins-dir`、`--ext-file`。未提供的 CLI 参数不会再用其默认值覆盖 YAML。
- `config reload` 仍遵循同一优先级：显式 `--monitor` 不会被 YAML 重载覆盖；运行时或数据库维护的管理员/压测凭据在 YAML 与持久化文件均未声明时保持不变。
- CLI `config reload` 与 OpenUDS `server.config_reload` 共用同一实现：先完整读取/解析/规范化/校验，全部成功后才提交到运行时；失败保留当前配置，两者失败语义一致（不会因为运行时锁被短暂持有而返回“忙”）。
- `phira_api_endpoint` 在启动和重载时会去除首尾空白及末尾 `/`，并校验必须为 HTTP(S) URL。
- `RUST_LOG`、`NO_COLOR`、`TERM`、`STY`、`TMUX` 等环境变量只影响日志或终端显示，不会覆盖业务配置项。
- 敏感凭据：`PM_DATABASE_URL` / `PM_DATABASE_URL_FILE`（数据库）、`HSN_SECRET_KEY`（与 HSN 监控代理共享的密钥，未设置时使用进程内临时值）。

### 最小可用配置

数据库二选一（外部 PostgreSQL 或内嵌 PostgreSQL）；其余字段可省略并使用默认值。复制后请把占位连接串改成实际值；若配置有误，启动校验会指出字段与范围，修正后重启即可。

```yaml
# 1) 数据库：二选一（外部模式必填）
database_url: "postgres://pmp:CHANGE_ME@127.0.0.1:5432/phira_mp_plus"
# 或内嵌模式（需系统 PostgreSQL 服务端二进制；以非 root 用户运行）：
# database_url: ""
# embedded_postgres:
#   enabled: true
#   data_dir: data/postgres
#   port: 54329
#   user: pmp
#   database: pmp

# 2) 监听与对外地址（默认值已可用；对外部署请确认 http_bind_address）
port: 12346
http_port: 12347
# http_bind_address: "127.0.0.1"

# 3) Phira API 上游（默认官方；自建/代理时修改）
phira_api_endpoint: "https://phira.5wyxi.com"
```

### 完整配置示例

按主题列出的全量示例；未列出的键使用默认值，完整字段与默认值见 [`operations/config-schema.json`](operations/config-schema.json) 与仓库根的 [`server_config.yml`](../server_config.yml)。

```yaml
# ---- 安全配置 ----
# profile: production          # production 额外要求 http_bind_address 非 0.0.0.0 且 max_rooms 有限

# ---- 数据库（外部或内嵌，二选一） ----
database_url: "postgres://user:password@localhost:5432/phira_mp_plus"
# 或内嵌模式：清空 database_url 并启用：
# embedded_postgres:
#   enabled: true
#   data_dir: data/postgres
#   port: 54329
#   user: pmp
#   database: pmp
#   timeout_secs: 30

# ---- 网络 ----
port: 12346
http_port: 12347
# http_bind_address: "127.0.0.1"
# trusted_forwarded_http_port: 12344  # 可信 X-Forwarded-For 兼容监听；不是 PROXY v1/v2
# proxy_allow_cidr: "10.0.0.0/8"      # HAProxy PROXY protocol 可信来源 CIDR
max_sessions: 4096
max_pending_auth: 256
graceful_shutdown_timeout_secs: 20

# ---- 认证 / Phira API ----
monitors: []
phira_api_endpoint: "https://phira.5wyxi.com"

# ---- 房间 / 游玩 ----
# max_rooms: 100
# max_users_per_room: 100
ready_countdown_secs: 60
playing_timeout_offset_secs: 60
room_creation_enabled: true
chat_history_limit: 50
play_history_cache_size: 100

# ---- 插件 / 数据 ----
plugins_dir: plugins
extensions_file: data/extensions.json
log_retention_days: 7
table_retention:
  mp_events: { days: 30, time_col: created_at }

# ---- 功能开关 ----
chat_enabled: true
# cli_enabled: true    # 已弃用：仅保留旧配置兼容，不再启动进程内控制台

# ---- 容量与限速 ----
connection_rate_limit: 30
connection_rate_window: 10

# ---- 展示 / 管理 ----
# server_name: "My Phira Server"
admin_phira_ids: []
# filtered_player_ids: []
# welcome:
#   messages:
#     zh-CN: ["欢迎 [user_name] 来到本服！当前在线 [player-count] 人。"]
#   show_time: true

# ---- WASM 运行时限制 ----
wasm_runtime:
  max_memory_mb: 64
  fuel_per_call: 10000000
  max_stack_bytes: 2097152
  http_timeout_secs: 10
  max_http_response_bytes: 2097152
  max_file_bytes: 4194304
  allow_private_network: false
  max_event_concurrency: 8
  event_queue_capacity: 2048
  call_timeout_ms: 2000
  init_timeout_ms: 10000
```

### 配置项说明

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `profile` | `String` | `development` | 运行配置档：`development` / `staging` / `production`。`production` 额外校验：`http_bind_address` 不能为 `0.0.0.0`，且必须设置有限的 `max_rooms`（同时把 `max_rooms` 设为正整数）。 |
| `port` | `u16` | `12346` | TCP 游戏协议监听端口。Phira 客户端连接这个端口。 |
| `http_port` | `u16` | `12347` | PMP HTTP/SSE/WebSocket 端口 |
| `cors_allow_origins` | `Vec<String>` | `[]` | 允许跨域调用 HTTP API 的浏览器 Origin（如 `https://hns.example`）；默认同源 only。 |
| `http_bind_address` | `String` | `127.0.0.1` | HTTP/SSE/WebSocket 监听地址。默认仅本机；直接对外需显式改为 `0.0.0.0` 或具体网卡地址。 |
| `trusted_forwarded_http_port` | `u16` | `0` | 可信转发头（`X-Forwarded-For`）兼容监听端口；`0` 禁用；不是 PROXY protocol v1/v2。启用时需 `http_port > 0` 且不能与 `port`/`http_port` 冲突。 |
| `proxy_allow_cidr` | `String?` | 无 | 逗号分隔的 HAProxy PROXY protocol v1/v2 来源 CIDR 白名单；仅从这些来源读取 PROXY 头并用其客户端地址做认证/限速；须部署在可信网络内。 |
| `monitors` | `Vec<i32>` | `[]` | Phira 用户 ID 白名单，允许用 room monitor 协议旁观的用户；可通过 `config reload` 热更新，重载后下一次 `JoinRoom{monitor:true}` 立即按新名单判定（白名单 Normal 账号兼容官方 `TeamFlos/phira-monitor`）。 |
| `phira_api_endpoint` | `String` | `https://phira.5wyxi.com` | 全局 Phira API 地址。认证默认访问它；房间未配置覆盖时，查谱面、查成绩也访问它。 |
| `plugins_dir` | `String` | `plugins` | WASM 插件目录。服务端启动时会自动创建。 |
| `extensions_file` | `String?` | `data/extensions.json` | 扩展数据持久化 JSON 路径。 |
| `cli_enabled` | `bool` | `true` | 已弃用：管理控制台已拆分到独立 `pmp` 客户端（经 OpenUDS 连接）；该键保留兼容，不再启动进程内控制台。 |
| `chat_enabled` | `bool` | `true` | 是否允许聊天；可通过 `config reload` 热更新。 |
| `max_rooms` | `usize?` | 不限制 | 最大房间数。达到上限后会拒绝继续创建房间；`production` profile 必须设为正整数。 |
| `max_users_per_room` | `usize?` | 不限制 | 每个房间最大玩家数；设置时必须大于 0 且不超过 `max_sessions`。 |
| `play_history_cache_size` | `usize` | `100` | 每房间内存保留的最近游玩轮次上限（房间信息 `rounds` 展示用）。 |
| `chat_history_limit` | `usize` | `50` | 每房间内存保留的最近聊天消息条数（新人加入时回放；0 = 不缓存）。 |
| `ready_countdown_secs` | `u64` | `60` | 准备倒计时（秒）：发起游戏后未在此时长内准备的玩家自动弃权。 |
| `playing_timeout_offset_secs` | `u64` | `60` | 对局超时相对谱面时长的额外宽限（秒）；谱面时长未知时回退 10000s；开赛后首个完成者会再顺延一个 offset。 |
| `room_creation_enabled` | `bool` | `true` | 是否允许玩家建房；`false` 时只有管理员可通过 CLI 创建房间。可由 `roomcreation` 运行时开关切换。 |
| `max_sessions` | `usize` | `4096` | 在线/已注册会话硬上限；容量名额从认证前预留到 Session 生命周期结束。 |
| `max_pending_auth` | `usize` | `256` | 并发认证握手上限；必须大于 0 且不超过 `max_sessions`。 |
| `graceful_shutdown_timeout_secs` | `u64` | `20` | 会话通知、插件事件、持久化 flush 和后台任务退出共享的总时限；范围 1..=20，必须低于 systemd/Compose 的 30s 外部停止超时。 |
| `log_retention_days` | `u32` | `7` | `log/` 日志保留天数（已完成日打包成 tar.gz，超保留期的明文/归档删除；0 = 不清理），默认 7 天。 |
| `connection_rate_limit` | `u32` | `30` | 每个统计窗口内允许的连接次数。 |
| `connection_rate_window` | `u32` | `10` | 连接限速窗口，单位秒。 |
| `database_url` | `String` | 无（外部模式必填） | 外部 PostgreSQL 连接串，格式 `postgres://user:password@host:port/dbname`。与 `embedded_postgres.enabled: true` 互斥；外部模式下空串/未设置启动失败，也可通过 `PM_DATABASE_URL` 提供；数据库需预先创建（PMP 只执行迁移，不会建库）。 |
| `embedded_postgres` | `object` | 关闭 | 内嵌 PostgreSQL 子进程配置：`{ enabled, data_dir, port, user, database, binaries_dir?, timeout_secs }`。启用后 `database_url`/`PM_DATABASE_URL` 必须留空；由 `pmpd` 调用系统 `initdb`/`pg_ctl`/`createdb` 管理 loopback-only 本地集群（非 root 运行）。详见「内嵌 PostgreSQL 子进程」。 |
| `db_max_connections` | `u32` | `10` | PostgreSQL 连接池上限，范围 1..=1000。高并发部署按实际连接需求提高。 |
| `db_acquire_timeout_ms` | `u64` | `5000` | 从连接池获取连接的最长等待时间（毫秒），范围 1..=60000。 |
| `db_statement_timeout_ms` | `u64` | `15000` | 每条池连接生效的 PostgreSQL `statement_timeout`（毫秒）；0 表示禁用。单条语句超过该预算会报错而不是无限占用连接。 |
| `db_lock_timeout_ms` | `u64` | `5000` | 每条池连接生效的 PostgreSQL `lock_timeout`（毫秒）；0 表示禁用。等锁超时返回错误而不是长期挂起。 |
| `db_idle_in_transaction_timeout_ms` | `u64` | `30000` | 每条池连接生效的 PostgreSQL `idle_in_transaction_session_timeout`（毫秒）；0 表示禁用。事务空闲超时后连接被服务端回收，避免脏连接长期占用池。 |
| `table_retention` | `map` | 事件/遥测 30 天 | 每表保留策略：`{ max_rows?: u64, days?: u32, time_col?: string }`；**仅对内置白名单表与合法时间列生效**（`db.rs` 的 `RETENTION_TABLES`），未知表/未知时间列会跳过并记录告警；`time_col` 缺省时该表跳过（`days`/`max_rows` 不生效），清理按 `(time_col, 主键)` 分批执行。默认（DEC-08）仅清理 `mp_events`、`mp_runtime_telemetry_batches`、`mp_runtime_telemetry_items`（`days: 30`，`created_at`），核心数据永久保留；显式条目按表覆盖默认值（`days: 0` 关闭该表默认清理）。旧的全局 retention_days / table_row_caps 配置已移除，未知字段会被忽略。 |
| `runtime` | `object` | 见下文 | 持久化内部策略（持久化队列、Phira HTTP、Touch/Judge 批写）；见下文「持久化内部策略」。 |
| `idle` | `object` | 见下文 | 会话超时与断线宽限（配置组名 `idle` 为历史命名，**不是低功耗/空载模式开关**）；见下文「会话与断线超时」。 |
| `server_name` | `String?` | 未设置 | 服务器展示名称，可用于欢迎语等场景。 |
| `admin_phira_ids` | `Vec<i32>` | `[]` | 游戏内管理员 Phira ID。管理员可在创建房间弹窗输入 `_命令` 执行 CLI 命令。 |
| `filtered_player_ids` | `Vec<i32>` | `[]` | 全局过滤玩家（如测试站 Bot）：不计游玩时长/排行榜/房间历史/领域事件，只计入在线数与访问人次；自动更新空闲判定剔除；已有数据启动时自动清除。 |
| `welcome` | `object` | 内置国际化默认 | 欢迎语配置（`messages`/`show_time`/`time_format`）；缺省回落内置国际化并随版本更新；见下文「欢迎语」。 |
| `compatibility` | `object` | 见下文 | 官方客户端兼容时序参数（最低响应延迟、命令/认证 deadline、认证屏障等）；见下文「官方客户端兼容」。 |
| `openuds` | `object` | 默认启用 | 本地控制面（Unix 域套接字 / Windows 命名管道）：`enabled`/`socket_path`/`auth_token`/`max_connections`/`event_buffer_size`/`heartbeat_interval_secs`；见下文「TUI / 终端相关配置」与 [api.md](api.md)。 |
| `wasm_runtime` | `object` | 见下表 | WASM 插件运行时资源限制。 |
| `auto_update` | `object` | 见下表 | 自动更新配置（默认关闭）。 |

端口校验规则：`port`、`http_port` 和启用后的 `trusted_forwarded_http_port` 不能冲突；设置 `trusted_forwarded_http_port > 0` 时必须同时启用 `http_port`。`trusted_forwarded_http_port` 只解析可信代理写入的 `X-Forwarded-For`，不实现 PROXY v1/v2。`max_rooms` 与 `max_users_per_room` 若设置，必须大于 0；`max_sessions`、`max_pending_auth` 和关闭时限也必须为正。`max_rooms` 同时约束客户端建房与管理端/WIT 创建空房。

### 自动更新（`auto_update`）

自动更新默认关闭，需显式开启。开启后服务器启动时与每隔 `check_interval_secs`
检查 GitHub 最新 Release；检测到新版本且无在线玩家超过 `min_idle_minutes` 时，
自动下载匹配当前平台的资产、校验后替换自身可执行文件。

自动更新只在**自管进程**（直接运行、无 systemd/容器包装）下可用：替换二进制后
进程走完优雅停机并以退出码 10 退出，**不会 spawn 新进程**，需要操作者或自管
supervisor 重新拉起。容器、systemd 托管（`INVOCATION_ID`/`JOURNAL_STREAM`）与
只读目录会被直接拒绝（返回“不支持自替换”，不改动二进制）；这些部署请通过镜像
重建或包管理器升级。默认 `install.sh` 系统安装即 systemd 形态。

Release 必须同时发布 `SHA256SUMS`（或 `SHA256SUMS.txt`），且包含所选二进制的精确文件名与 SHA-256。下载使用 `data/update/<asset>.part` 持久临时文件、HTTP Range 续传与最多三次退避重试；校验失败会删除临时文件，不会进入替换阶段。

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `auto_update.enabled` | `bool` | `false` | 自动更新总开关。可通过 CLI `update auto on\|off` 运行时切换；`config reload` 会按 YAML 重新应用该值（随后检查器下一轮即生效）。 |
| `auto_update.check_interval_secs` | `u64` | `3600` | 检查新版本间隔（秒）。 |
| `auto_update.min_idle_minutes` | `u64` | `10` | 无在线玩家达到此分钟数才允许自动更新。 |
| `auto_update.github_repo` | `String` | `HyperSynapseNetwork/Phira-mp-plus` | 更新来源 GitHub 仓库（owner/repo）。 |

```yaml
auto_update:
  enabled: false          # 默认关，需显式开启
  check_interval_secs: 3600
  min_idle_minutes: 10
  github_repo: "HyperSynapseNetwork/Phira-mp-plus"
```

注意事项：

- 资产选择按平台精确匹配：Linux 产物统一为静态 musl（x86_64 用
  `linux-musl`，aarch64 用 `linux-arm64-musl`，纯静态、无 glibc 依赖、兼容
  任意 Linux 版本），Release 不再发布 glibc 构建；全部未命中返回明确错误、
  不下载错误资产。下载内容校验非空。
- 替换可执行文件后当前进程退出（退出码 10），由操作者或自管 supervisor
  重新启动；进程不会 spawn 新进程，systemd/Docker 形态在替换前即被拒绝。
  重启后若端口尚未释放，listener 绑定处提供约 3 秒重试窗口。
- 更新流程在替换二进制后向 `data/update/updated-version` 写入目标版本号；
  下次启动时若与当前版本一致，会输出一次"更新完成：已更新到 vX"提示并清除
  标记（不一致则告警并清除，不重复提示）。
- 检查失败（网络/API 错误）静默降级，只记 warn，不影响启动与运行。
- 手动更新：`update check` 查看新版本；`update schedule` 预约更新（下线满
  `min_idle_minutes` 后自动执行）；`update apply` 立即更新（不满足空闲条件
  只返回原因，不预约）；`update force` 跳过在线玩家检查强制更新；
  `update cancel` 取消预约更新。

### 官方客户端兼容（`compatibility`）

PMP 以未修改的官方 Phira 客户端为兼容目标；`compatibility.*` 控制响应时序与认证屏障预算。一般无需修改；调优或差分测试前请先阅读 [`server_config.yml`](../server_config.yml) 的对应注释。

| 配置项 | 默认值 | 说明 |
|---|---:|---|
| `official_phira_client` | `true` | 是否启用官方客户端兼容延迟；`false` 用于差分/压测。 |
| `minimum_response_latency_ms` | `0` | 请求型命令响应的最低服务端延迟（毫秒），从收到命令开始计时。 |
| `session_command_deadline_ms` | `4500` | 单条普通客户端命令的总业务 deadline（毫秒，范围 100..=6000），需小于官方客户端约 7 秒等待。 |
| `commit_response_reserve_ms` | `1000` | 权威提交后保留的响应/发送/flush 预算（毫秒，范围 200..=2500），必须严格小于 `session_command_deadline_ms`。 |
| `auth_deadline_ms` | `5000` | 认证绝对预算（毫秒，范围 1000..=6500）；`minimum_response_latency_ms + commit_response_reserve_ms` 必须严格小于它。 |
| `gate_max_pending_events` | `256` | 认证握手期间出站认证屏障缓冲的事件数上限（范围 64..=4096）。 |
| `gate_max_pending_bytes` | `1048576` | 认证屏障缓冲字节上限（范围 64KiB..=8MiB）。 |
| `gate_max_auth_duration_ms` | `8000` | 认证屏障最大持续时间（毫秒，范围 1000..=15000），超过后强制关闭认证（fail-closed）。 |
| `protocol_hack_delay_ms` | 省略（回退 `minimum_response_latency_ms`） | ProtocolHack 补偿消息延迟（毫秒，最大 1000）；设为 `0` 用于差分测试。 |

跨字段约束（`commit_response_reserve_ms < session_command_deadline_ms`、`minimum_response_latency_ms + commit_response_reserve_ms < auth_deadline_ms` 等）由启动校验检查，不满足会拒绝启动。生效的时序参数会写入启动日志（`compat_official_phira_client` 等字段），可用 `runtime` 诊断的 latency 分区观察。

### 欢迎语（`welcome`）

欢迎语在 `server_config.yml` 的 `welcome` 段配置（单文件，按用户语言渲染）；缺省使用内置国际化默认（随版本更新）。

| 配置项 | 默认值 | 说明 |
|---|---:|---|
| `welcome.messages` | 内置国际化默认 | `语言 → 模板列表`；可用占位符如 `[user_name]`、`[player-count]`、`[active_rooms]`。 |
| `welcome.show_time` | `true` | 是否在欢迎语中显示时间。 |
| `welcome.time_format` | `%Y-%m-%d %H:%M` | 时间格式串。 |

修改欢迎语后重启服务生效（热更新字段以「运行时重载」一节为准）。

### WASM 运行时限制

| 配置项 | 默认值 | 语义 |
|---|---:|---|
| `max_memory_mb` | `64` | 单个插件 Store 的线性内存增长上限。 |
| `fuel_per_call` | `10000000` | 每次 guest 调用重置的 fuel；PMP 拒绝 `0`，避免无计量执行。 |
| `max_stack_bytes` | `2097152` | Wasmtime guest 栈上限，最小 65536。 |
| `http_timeout_secs` | `10` | 插件出站 HTTP 超时。 |
| `max_http_response_bytes` | `2097152` | 出站 HTTP 流式读取上限。 |
| `max_file_bytes` | `4194304` | 插件文件读取/写入大小上限。 |
| `allow_private_network` | `false` | 是否允许插件访问私网地址；默认拒绝。 |
| `max_event_concurrency` | `8` | 单个有序事件内并行执行的插件数量上限；事件之间仍按队列顺序处理。 |
| `event_queue_capacity` | `2048` | 可靠低/中频插件事件队列容量。 |
| `call_timeout_ms` | `2000` | init/event/API 的墙钟期限。fuel 约束 guest CPU，但进程内宿主阻塞调用不能获得 OS 级强杀保证。 |
| `init_timeout_ms` | `10000` | 插件 init（WASM 加载与初始化）的一次性墙钟期限。 |

插件能力声明按顺序解析：wasm 内嵌 `pmp-manifest` custom section → 同级 manifest v2 `<stem>.manifest.json`（内联 `capabilities` 字段）→ 旧版 `<stem>.capabilities.json` sidecar → 默认非特权能力。内嵌与同级 manifest 同时存在时以内嵌为准；格式错误的声明会拒绝加载，不会静默回退。未知能力会被拒绝加载；新增敏感能力需要 `plugin approve` 审批（旧版继续服务），`plugin rollback` 可回到上一个备份版本。详见 [plugin-dev.md](plugin-dev.md)。

### 运行时重载

```text
config reload
```

命令会重新读取启动时 `--config` 指定的同一文件，而不是固定读取当前目录下的 `server_config.yml`。CLI 与 OpenUDS `server.config_reload` 走同一实现。

立即生效的字段：

- `chat_enabled`、`phira_api_endpoint`
- `monitors`（含 monitor 白名单入房判定）
- `connection_rate_limit` / `connection_rate_window`（限流桶保留，仅更新限额）
- `auto_update.enabled` / `check_interval_secs` / `min_idle_minutes` / `github_repo`（后台检查器每轮重新读取 `LiveConfig`）
- `admin_phira_ids`：YAML 显式声明时同步；YAML 为空时读取 `data/admin-phira-ids.json`；两者都未声明则保留当前运行时管理员列表

显式 `--monitor` 仍保持最高优先级，不会被 YAML 重载覆盖。端口、目录、数据库、`runtime`/持久化内部策略仍需重启服务端。配置或相关持久化列表读取、解析或校验失败时保留当前运行配置并返回明确错误，不会用空列表覆盖现有状态；未知字段会被忽略。

### 有序关闭语义

收到 Ctrl+C/SIGTERM 后，PMP 在 `graceful_shutdown_timeout_secs` 总时限内依次停止接入、摘除并关闭会话、刷新插件事件队列、执行插件 cleanup、保存扩展数据、Flush/Shutdown 持久化 Worker，并取消和等待受监督后台任务。所有步骤共享同一 deadline，避免每个子系统分别消耗完整超时。

该机制保证“进程仍正常运行且依赖可响应”条件下已接收队列项按顺序 drain，并把 Flush/Shutdown 的真实失败返回给调用方。权威事件只有在 PostgreSQL 事务提交成功后才向调用方确认；提交失败会返回错误并使就绪探针降级。非权威审计/统计事件为 best-effort：队列满或写入失败时丢弃并计数，不影响就绪状态。进程被 `kill -9` 或主机掉电时，尚未完成 PostgreSQL 提交的权威写入不会确认成功，一致性由 PostgreSQL 事务保证。

### 统一 PostgreSQL 持久化

PMP 需要 PostgreSQL：外部模式下 `database_url` 必填（也可通过 `PM_DATABASE_URL` 提供），空串/未设置启动失败，数据库需预先创建（PMP 只执行迁移，不会建库）；也可以启用 `embedded_postgres` 由 `pmpd` 管理本地子进程集群（与 `database_url` 互斥，详见「内嵌 PostgreSQL 子进程」）。所有结构化数据统一写入 PostgreSQL。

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
database_url: "postgres://user:password@localhost:5432/phira_mp_plus"
# 默认已启用事件/遥测 30 天保留；此处仅演示按表覆盖：
table_retention:
  mp_events: { days: 7, time_col: created_at }
  mp_runtime_telemetry_items: { days: 0 }

```

### 内嵌 PostgreSQL 子进程（`embedded_postgres`）

不想手工部署 PostgreSQL 时，可让 `pmpd` 通过**系统已安装的 PostgreSQL 服务端二进制**（`initdb`、`pg_ctl`、`postgres`、`createdb`）管理一个仅监听 `127.0.0.1` 的本地集群；不新增 Rust 依赖，也不需要更新 `Cargo.lock`。

```yaml
database_url: ""            # 必须留空（且不要设置 PM_DATABASE_URL）
embedded_postgres:
  enabled: true
  data_dir: data/postgres   # 不能含空白或引号；Unix 下权限收紧为 0700
  port: 54329               # 1024..=65535；仅监听 127.0.0.1
  user: pmp                 # [A-Za-z_][A-Za-z0-9_]*（initdb 创建的超级用户）
  database: pmp             # [A-Za-z_][A-Za-z0-9_]*（首次启动自动 createdb）
  # binaries_dir: /usr/lib/postgresql/16/bin   # 默认从 PATH 查找
  timeout_secs: 30          # initdb / pg_ctl 就绪与停止等待（1..=300）
```

行为与约束：

- **依赖**：需要 PostgreSQL 服务端包（Debian/Ubuntu：`postgresql`；RHEL 系：`postgresql-server`）。二进制不在 PATH 时用 `binaries_dir` 指定（如 `/usr/lib/postgresql/16/bin`）。找不到 `initdb`/`pg_ctl`/`createdb` 时启动 **fail-closed** 并提示安装或设置 `binaries_dir`。
- **非 root**：PostgreSQL 服务端拒绝以 root 运行；`pmpd` 以 root 启动内嵌模式会在启动前 fail-closed，请改用普通用户运行（或外部 `database_url`）。系统级安装建议使用专用服务账号。
- **首次启动**：`data_dir` 不存在或无 `PG_VERSION` 时自动执行 `initdb --auth=trust --encoding=UTF8 --no-locale`；随后 `pg_ctl start` 以 `-h 127.0.0.1 -p <port>`（Unix 额外 `-k <data_dir>` 放置 Unix socket）启动，等待 TCP ready 后创建应用数据库。`initdb` 输出与 `pg_ctl` 启动日志写入 `<data_dir>/pmpd-postgres.log`；失败时错误信息带日志尾部。
- **认证/监听面**：仅 TCP `127.0.0.1` 与数据目录内 Unix socket；本地 `trust` 认证且连接串带 `sslmode=disable`——不要把 `data_dir` 暴露给不可信用户，也不要改监听地址。
- **与外部模式互斥**：`embedded_postgres.enabled: true` 与 `database_url`/`PM_DATABASE_URL` 只能二选一，配置校验失败即拒绝启动；外部 PostgreSQL 模式行为不受影响。
- **崩溃/复用**：上次进程异常退出遗留的集群会在下次启动时通过 `pg_ctl status` 检测并复用；优雅停机时在持久化 worker、心跳与受监督任务全部结束后执行 `pg_ctl stop -m fast`（失败会使停机非零退出且不视为干净重启）。`kill -9` 后可能残留 PostgreSQL 进程，下次启动会复用并在停机时停止。
- **备份/恢复**：`pmp-admin` 会从配置中的 `embedded_postgres` 推导同一 loopback URL，仍使用 `pg_dump`/`pg_restore`。由于 `pmpd` 停机时会停止内嵌集群：备份请在 `pmpd` 运行期间执行（在线 `pg_dump`），或先手动启动集群；恢复必须先停 `pmpd`，内嵌模式下请手动启动集群后再运行 `pmp-admin backup restore`，完成后再停止 PG（或临时改用外部 PostgreSQL 执行恢复）。手动启动示例：`pg_ctl -D <data_dir> -l <data_dir>/pmpd-postgres.log -o "-p <port> -h 127.0.0.1" -w start`（Unix 可加 `-k <data_dir>`）。`pmp-admin` 不会自动拉起/停止内嵌集群。
- **Windows**：代码路径按平台处理 `.exe` 与参数差异，但 PostgreSQL 服务端在 Windows 下对服务账号/权限敏感；当前 CI 仅验证 Linux 内嵌启动/迁移/停止，Windows 建议使用外部 PostgreSQL（或手动验证后启用）。
- **已有外部数据**：内嵌模式首次会创建空集群，不会自动迁移外部数据库数据；切换前请用 `pmp-admin backup create` + `pmp-admin backup restore` 或逻辑导出导入。

**切换注意**：从旧版本升级时先按「从旧版本升级（遗留 WAL/DLQ）」清空旧 WAL/DLQ；切换到内嵌模式前确认 `database_url` 已清空且 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE` 未设置。

### 持久化内部策略（配置键 `runtime`）

持久化内部策略优先放在配置文件中，避免继续新增过多管理命令。测试阶段可直接修改这些值并重启服务。

```yaml
runtime:
  persistence_queue_capacity: 2048
  phira_http:
    timeout_ms: 5000
    max_retries: 3
    base_backoff_ms: 200
    max_backoff_ms: 3000
    circuit_breaker:
      enabled: true
      failure_threshold: 8
      open_duration_ms: 20000
  high_frequency:
    channel_capacity: 4096
    max_batch_size: 256
    flush_interval_ms: 500
    max_retries: 3
    overflow_capacity: 1024
    overflow_max_age_ms: 5000
    retry_max_age_ms: 30000
```

生产 Touch/Judge 用户数据统一通过 `HighFrequencyWriter` 写入 PostgreSQL（批量 COPY/事务写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`），保留重要用户数据并启用 PostgreSQL COPY 以最大化吞吐量。

PostgreSQL 是唯一持久化权威，不再写本地 WAL/dead-letter 文件。权威事件（认证、离线、断连、轮次结算、持久房间快照）使用稳定幂等键与 3 次内联重试（100/300ms 退避），在单个 PostgreSQL 事务内提交成功后才向调用方 ACK；重试耗尽返回错误并使就绪探针降级，直到后续权威写入成功。非权威审计/统计事件（`ServerEvent`、`UserRoomHistory`、`BenchmarkReport`）为 best-effort，单次尝试，失败或队列满时丢弃并计入 `dropped` / `db_dispatch_failures`。Touch/Judge 批次使用有界队列/溢出队列与重试上限，停机时 flush 并核对 accepted/committed/dropped/pending。

`phira_http` 控制统一 Phira RetryClient。默认策略会在连续失败达到阈值后短暂打开熔断器，避免 Phira 官方服务 502/超时期间继续把认证、选谱、成绩查询压在业务热路径上。基准测试（`benchmark run`）为进程内内部调用，不走线协议，认证/选谱不经过该 client。

插件/WIT/host API 可读取：

```text
persist.events          # 参数：since_sequence, limit, kind?, room_id?, user_id?
persist.rooms           # 参数：since_sequence, limit
persist.playtime        # 参数：user_id
persist.top_playtime    # 参数：limit
persist.touches         # 参数：since_sequence?, limit?, round_uuid?, player_id?
persist.judges          # 参数：since_sequence?, limit?, round_uuid?, player_id?
```

### 房间独立 Phira API endpoint

`server_config.yml` 中的 `phira_api_endpoint` 是全局默认值。管理员可以为某个正在运行的房间单独配置 endpoint：

```bash
room set <房间ID> phira_api_endpoint https://phira.example.com
room set <房间ID> phira_api_endpoint default
```

规则：

- 房间覆盖值只保存在运行中的房间状态中，设置后立即生效。
- 值必须是 `http://` 或 `https://` URL；末尾 `/` 会自动去掉。
- `default` / `global` / `none` / `null` / `clear` / `默认` / `全局` / `清除` 会清除覆盖，恢复全局配置。
- 能确定房间上下文的服务端 Phira API 请求优先使用房间 endpoint，例如房间命令查谱、服务端记录校验、终端/欢迎语/Web API 展示中的谱面名和用户名刷新。
- MP 服务端不会尝试改写客户端本机 Phira API 请求行为。
- 登录认证 `/me` 仍使用全局 `phira_api_endpoint`。

WASM/host API 也支持：`room.create_empty`、`room.set_persistent_empty`、`room.set_host`、`room.clear_host`、`room.set_phira_api_endpoint`、`room.get_phira_api_endpoint`、`room.clear_phira_api_endpoint`。

无人持久房间配置不写入全局配置文件，而是运行时房间状态：

```bash
room create-empty <房间ID> [phira_api_endpoint]
room set <房间ID> persistent true
room set <房间ID> persistent false
room set <房间ID> host ?          # 显式设为系统房主，不被后续加入者自动接管
```

`persistent=true` 时最后一名玩家离开后房间仍保留；空房间没有房主，首个普通玩家加入时会静默成为房主，不会广播 `NewHost` 造成 `? 成为房主` 提示。

### 游戏内管理员与 `_` 命令入口

管理员 Phira ID 可写在配置文件：

```yaml
admin_phira_ids:
  - 123456
  - 234567
```

### 全局过滤玩家

不想让某些用户（如测试站 Bot）计入任何数据时，用 `filtered_player_ids`——过滤玩家**不计游玩时长/排行榜/房间历史/领域事件**，只计入在线数与服务访问人次；**自动更新空闲判定也剔除**（常驻 Bot 不会阻塞更新）；其既有数据在服务器启动时自动清除。

```yaml
filtered_player_ids:
  - 999999
  - 888888
```

也可在 `pmp` 客户端中维护（`pmp exec ...` / attach 后输入）：

```text
admin-id list
admin-id add <Phira用户ID>
admin-id remove <Phira用户ID>
admin-id set <ID1> <ID2> ...
```

WIT/host API 支持：

```text
admin.ids
admin.is_admin
admin.add_id
admin.remove_id
admin.set_ids
```

管理员在客户端”创建房间”弹窗输入 `_<CLI命令>` 时，服务端不会创建房间，而是执行对应 CLI 命令，并将输出通过聊天消息发回该客户端。非管理员输入 `_...` 会按普通房间名处理。

### 隐藏房间配置与行为

隐藏房间不是全局配置项，而是房间状态：

- 房间名以 `-` 开头时默认隐藏。
- 可用 `room set <房间ID> hidden true|false` 修改。
- WASM/host API 可用 `room.set_hidden`、`room.is_hidden` 管理。
- 隐藏房间不会出现在房间列表（`rooms.list`，插件挂载的 `GET /api/rooms` 等端点基于此列表）、`[active_rooms]` 欢迎语占位符和房间 SSE 初始公开快照中。
- 隐藏只影响公开展示，不等于权限隔离；管理员命令和有权限插件仍可定向管理该房间。

### TUI / 终端相关配置

TUI 由独立客户端 `pmp` 提供（经 OpenUDS 连接 `pmpd`）；`pmpd` 自身不读取终端，也不受 `TERM`/tmux/Screen 影响。`pmp` 按运行环境自动选择 TUI 或行式输出：

- 普通终端（tmux、xterm、WezTerm、iTerm、Kitty 等）使用完整 TUI；GNU Screen、Linux console、`ansi`/`cons25` 等低兼容终端使用保守 TUI（不启用备用屏幕、鼠标捕获与 Bracketed Paste，修正 Ctrl+H Backspace）。
- 重定向、非 TTY 或 `--plain` 使用逐行模式；`NO_COLOR` 关闭颜色输出。
- `attach` 默认是只读 viewer（观众模式）；需要执行管理命令时显式加 `--write`（`pmp exec <命令...>` 始终执行显式命令）。`Ctrl-P` 命令面板、`Tab` 补全、`PgUp/PgDn` 滚动、`Ctrl-B d` detach；完整按键见 [cli.md](cli.md)。
- attach 先回放当前快照（状态/房间/用户）与 daemon 日志环最近 200 条（`logs.history`，含 WARN/ERROR），再订阅实时 `logs` 流与房间/用户/轮次事件；没有独立的事件历史环，告警/事件回放以该日志环为准。
- 多客户端可同时 attach（受 `openuds.max_connections` 限制，默认 4）；一个客户端 detach/崩溃不影响 `pmpd` 与其他客户端；`pmpd` 退出时客户端显示 `disconnected` 并等待退出按键。
- OpenUDS 默认启用（`openuds.enabled: true`）；Unix socket 路径留空时按 `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock` 解析，目录 `0700`、socket `0600`，只接受同 UID 对端（`SO_PEERCRED`）。
- Windows 上 OpenUDS 走命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`；ACL 限当前用户/SYSTEM/Administrators 并校验客户端进程 token（同用户或 Administrators）。Windows 服务模式通过 `pmpd --service --config <file> --work-dir <dir>` 由 SCM 启动（前台运行不需要 `--service`）；服务账户（默认 LocalSystem）的 SID 决定管道名，管理员客户端设置 `PMP_SOCKET` 指向该管道。详见 [api.md](api.md) 的 OpenUDS 传输说明。

### 日志配置

日志文件基础名称来自启动参数 `--log-file`，默认 `pmpd`。日志等级使用 `RUST_LOG`：

```bash
RUST_LOG=info ./pmpd
RUST_LOG=debug ./pmpd
```

`RUST_LOG` 只控制日志过滤级别，不会覆盖 `server_config.yml` 的业务字段。

### 会话与断线超时（配置组 `idle`）

> 配置组名 `idle` 是历史命名，**不是低功耗/空载模式开关**；它只控制心跳、认证、断线与重连宽限。当前版本没有“空闲时自动降载/卸载子系统”的行为。

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `idle.heartbeat_timeout_secs` | `u64` | `30` | 会话心跳超时阈值（秒）；小于 10 会按 10 生效。 |
| `idle.auth_timeout_secs` | `u64` | `15` | 未认证连接超时阈值（秒）；小于 5 会按 5 生效。 |
| `idle.dangle_grace_secs` | `u64` | `10` | 断线重连宽限时间（秒）；小于 5 会按 5 生效。 |
| `idle.playing_reconnect_grace_secs` | `u64` | `15` | Playing 状态断线重连宽限（秒）；Playing 中断线不立即踢出房间，保留成员资格等待重连；设为 0 恢复立即踢出。 |

说明：`idle.*` 当前未纳入启动校验；上表“最小生效值”是代码侧钳制（`session.rs`、`server/accept.rs`、`session_lifecycle.rs`），调小到阈值以下不会生效。会话/断线行为另见[功能总览](features.md)的“会话 / 认证”一节。

### jemalloc 内存分配器

Linux 下使用 `tikv-jemallocator` 替代 musl/glibc 默认分配器，并启用以下优化默认值：

| 选项 | 值 | 说明 |
|------|----|------|
| `background_thread` | `true` | 后台线程异步归还内存页，减少应用停顿 |
| `dirty_decay_ms` | `5000` | 脏页 5 秒未使用即归还 OS（默认 10 秒） |
| `muzzy_decay_ms` | `5000` | 模糊页 5 秒未使用即归还 OS（默认 10 秒） |

可通过 `MALLOC_CONF` 环境变量覆盖：

```bash
# 还原为 jemalloc 出厂默认值
MALLOC_CONF=background_thread:false,dirty_decay_ms:10000,muzzy_decay_ms:10000 ./pmpd

# 更激进：3 秒回收 + 打印统计
MALLOC_CONF=background_thread:true,dirty_decay_ms:3000,muzzy_decay_ms:3000,stats_print:true ./pmpd
```

### 数据文件路径

| 路径 | 说明 |
|---|---|
| `data/extensions.json` | 扩展数据持久化文件，受 `extensions_file` 影响。 |
| `data/postgres/` | 内嵌 PostgreSQL 数据目录（启用 `embedded_postgres` 时；`embedded_postgres.data_dir` 可改）。 |
| `data/plugins/<plugin>/` | 插件私有持久化文件目录。 |
| `data/update/` | 自动更新下载的临时/待替换二进制与 `updated-version` 标记。 |
| `log/` | 运行日志目录（按 `log_retention_days` 清理）。 |
| `welcome`（server_config.yml 段） | 欢迎语每语言配置（单文件；缺省用内置国际化，随版本更新）。 |
| `THIRDPARTY_LICENSES` | 版权归属与第三方依赖许可证声明。 |

### PostgreSQL 事务权威（无本地 WAL/DLQ）

PostgreSQL 是唯一持久化权威；当前版本不再写入、重放或压缩本地 WAL/dead-letter 文件。

- **权威事件**（`UserAuthenticated`、`UserOffline`、`UserDisconnect`、`RoundCompleted`、`RoomSnapshot`）：进入有界 FIFO 队列，由持久化 worker 调用具体 `DbManager` 事务方法写入；**只有 PostgreSQL 提交成功后才向调用方 ACK**。事务失败会回滚（不会部分提交），3 次内联重试（100/300ms 退避）耗尽后向调用方返回错误，并使 `/health/ready` 降级，直到后续权威写入成功。
- **非权威事件**（`ServerEvent`、`UserRoomHistory`、`BenchmarkReport`）：best-effort 写入；队列满或写入失败时丢弃并计入 `dropped` / `db_dispatch_failures`，不影响就绪状态。
- **Touch/Judge 用户数据**：由 `HighFrequencyWriter` 以 256 条/500ms 批量写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`；停机时 flush 并核对 accepted/committed/dropped/pending。
- **`Flush` / `Shutdown`**：作为同队列控制消息，按 FIFO 等待先前事件处理完成；停止时先把已接收事件写入 PostgreSQL（或完成丢弃计数）。

崩溃一致性由 PostgreSQL 事务保证，不再依赖本地文件重放。`kill -9` / 主机掉电时，尚未完成 PostgreSQL 提交的权威写入不会确认成功。

#### 从旧版本升级（遗留 WAL/DLQ）

旧版本可能在 `data/` 留下未清空的本地文件：

- `data/persistence-worker.wal.jsonl`（及 `data/persistence-worker.wal.wal.instance` 标记、`*.wal.tmp`）
- `data/persistence-dead-letter.jsonl`（及 `*.replaying-*` 孤儿文件）

当前版本不会重放这些文件。启动恢复的 `legacy-artifact-check` 阶段会扫描默认 `data/` 布局，并读取旧配置文件中仍保留的自定义旧 WAL/DLQ 路径；检测到非空遗留文件、遗留 replay/临时文件，或非 clean / 不可读的 instance marker 时会 **fail-closed 拒绝启动**（日志给出清单与处理指引，文件不被修改或删除）。

推荐升级步骤：

1. 先在旧版本运行至 `pmp wal inspect` 显示 `pending=0`、dead-letter 已清空，然后优雅停机（旧版本 shutdown 会把 WAL 压缩为 0 并移除）；
2. 升级并启动新版本；`legacy-artifact-check` 通过后正常 ready。

若确认遗留事件可以丢弃，可显式传 `--ignore-legacy-wal` 启动（例如 `pmpd --ignore-legacy-wal --config ...`）：启动会记录警告并忽略遗留文件，但**不会重放或删除**它们。升级前建议按「备份与恢复」创建备份。

---

## 三、运维手册

### 备份与恢复

#### 创建备份

```bash
pmp-admin backup create /path/to/backup/dir
```

`pmp-admin` 依次查找 `--config` > `$PMP_CONFIG` > `./server_config.yml` > `/etc/pmpd/server_config.yml`（`PMP_ETC_DIR` 可改标准配置目录）。标准安装可省略 `--config`；`data`/`plugins` 默认相对当前目录，建议在 systemd `WorkingDirectory`（`/var/lib/pmpd`）执行，或显式传 `--data-dir`/`--plugins-dir`。

备份内容（必需项缺失时备份失败）：
- `server_config.yml`
- `data/extensions.json`（默认布局可缺失并记为 `absent`）
- `plugins/`（默认布局可缺失/为空）
- `postgres.dump`（`pg_dump --format=custom --no-owner`）
- `BACKUP.json`、`MANIFEST.sha256`

`backup create` 要求 PATH 中有 `pg_dump`；Docker 镜像已包含 `postgresql-client`。全新安装（默认 data/plugins 路径不存在或为空）允许 `extensions`/`plugins` 记为 `absent`；显式配置的路径必须存在。PostgreSQL 承载全部权威状态，备份不再包含本地 WAL/dead-letter 文件；旧版本遗留的 WAL/DLQ 文件不会被纳入备份（升级前按「从旧版本升级」先清空）。

#### 验证备份

```bash
pmp-admin backup verify /path/to/backup/dir
```

校验 `MANIFEST.sha256` 中的每个文件、确保没有未列入清单的文件，并要求 `postgres.dump` 非空。`backup verify` 只读取备份目录，不需要 `--config`。

#### 恢复

恢复会先校验 manifest/SHA-256，再执行 `pg_restore --clean --if-exists` 导入数据库，最后恢复 config/extensions/plugins。`pg_restore --clean` 会删除并重建目标库中的线上表，恢复前必须停止服务并确认目标数据库：

```bash
# 0. 停止服务（Docker 用 docker compose stop）
sudo systemctl stop pmpd

# 1. 预演：只列出将恢复/覆盖的文件，不写入
pmp-admin backup restore --dry-run /path/to/backup/dir

# 2. 恢复前先备份当前状态
pmp-admin backup create /path/to/pre-restore-backup

# 3. 实际恢复（--yes 确认；目标已存在时需 --overwrite）
pmp-admin backup restore /path/to/backup/dir --yes --overwrite
```

`pmp-admin` 检测到 `pmpd` systemd 服务（`PMP_SERVICE_NAME` 可改）active，或 `$PMP_PID_FILE`（默认 `$XDG_RUNTIME_DIR/pmpd.pid`、`~/.local/state/pmpd/pmpd.pid`）指向的进程存活时，默认拒绝恢复；确认服务已停止，或显式加 `--allow-running`。

`pmp-admin restore ...` 是 `backup restore` 的别名。没有 `--yes` 不会写任何文件；目标文件已存在且未给 `--overwrite` 时明确拒绝覆盖。恢复要求 PATH 中有 `pg_restore`；`pg_restore` 缺失或失败时整体失败，文件恢复不会执行，并提示使用恢复前备份的 `postgres.dump` 手工回滚数据库。

### 启动恢复

PMP 启动时自动执行恢复流程：

1. **Schema 验证** — 验证 `_pmp_schema_version` 可读，失败时拒绝启动
2. **遗留 WAL/DLQ 工件检查（legacy-artifact-check）** — 检测旧版本遗留文件；发现未清空工件时 fail-closed 拒绝启动（除非显式 `--ignore-legacy-wal`）
3. **扫描未完成轮次** — 查询 `mp_rounds WHERE finished_at IS NULL`；若 `mp_events` 已有 `round.completed` 事件则跳过，否则标记为 aborted
4. **持久空房恢复** — 从 `mp_settings` 读取 `persistent_rooms` 列表并重建，并应用快照状态
5. **Playtime 会话修复** — 关闭全部残留 `session_start`（最多补偿 1h，防止停机时间计入）

Schema、遗留工件检查、未完成轮次恢复等关键步骤失败时，服务拒绝启动/进入 **not-ready** 状态（不接收客户端连接），必须人工干预。持久空房恢复默认只记录错误；设置 `runtime.persistent_rooms_required: true` 后恢复失败会中止启动。

### Playing 重连宽限

玩家在 Playing 状态断线时不会立即被踢出房间。宽限时间默认 15 秒，可通过配置：

```yaml
idle:
  playing_reconnect_grace_secs: 15  # 0 = 关闭，恢复旧行为
```

宽限期内：
- 保留房间成员资格
- 新 Session 可替换旧 Session
- timeout 后通过 Actor 执行 `remove_user` + 持久化 offline

### 持久化写入顺序与确认语义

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

#### 配置加载顺序

1. `--config <FILE>` 指定（或默认 `server_config.yml`）
2. 环境变量覆盖（`PM_DATABASE_URL` / `PM_DATABASE_URL_FILE`）
3. CLI 参数覆盖（如 `--port 12346`）

#### 关键配置项

| 项 | 默认值 | 说明 |
|----|--------|------|
| `port` | `12346` | TCP 游戏端口 |
| `http_port` | `12347` | HTTP/SSE/WS 端口 |
| `max_sessions` | `4096` | 最大在线会话数 |
| `database_url` | - | PostgreSQL 连接串 |
| `table_retention` | 事件/遥测 30 天 | 每表保留策略（days/max_rows）；显式配置按表覆盖默认值 |

完整配置说明见本文档「二、配置说明」。

### 升级与回滚

#### 升级步骤

```bash
# 1. 备份当前状态
pmp-admin backup create /tmp/pre-upgrade-backup

# 2. 替换二进制
cp pmpd /usr/local/bin/
systemctl restart pmpd

# 3. 验证
systemctl status pmpd
journalctl -u pmpd -n 50
```

#### 回滚步骤

```bash
# 1. 停止服务
systemctl stop pmpd

# 2. 恢复旧二进制
cp pmpd.bak /usr/local/bin/pmpd

# 3. 如需恢复数据：先 --dry-run 检查计划；实际恢复需要 --yes；目标已存在时加 --overwrite
pmp-admin backup restore /tmp/pre-upgrade-backup --yes --overwrite

# 4. 启动并验证
systemctl start pmpd
systemctl status pmpd
```

#### 迁移注意事项

- 数据库 migration 是版本化的，新版本会自动运行未应用的 migration
- 回滚时若已运行不可逆 migration，需手动处理
- 从旧版本升级前先按「从旧版本升级」清空旧版 WAL/dead-letter；新版本不再读取本地 WAL，遗留非空文件会 fail-closed 阻塞启动

### 容量规划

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

### 排障指南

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
- 遗留 WAL/DLQ：启动日志出现 `legacy WAL/dead-letter persistence artifacts` 时按「从旧版本升级」处理（先用旧版本清空，或确认可丢弃后传 `--ignore-legacy-wal`；文件不会被删除）
- 非权威审计/统计事件丢失：检查 `runtime` 诊断中的 `dropped` 与 `db_dispatch_failures`；这些事件为 best-effort，不影响就绪状态
- 内嵌 PG 启动失败：查看 `<data_dir>/pmpd-postgres.log`；确认以非 root 运行、`initdb`/`pg_ctl`/`createdb` 在 PATH 或 `embedded_postgres.binaries_dir` 中、端口未被占用、`data_dir` 权限可写；`database_url`/`PM_DATABASE_URL` 已清空

#### 插件问题

```bash
plugin list          # 查看插件状态
plugin info <name>   # 查看详情和错误
plugin disable <name> # 临时禁用
plugin reload         # 重载全部插件
```

### 事故处理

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

### HighFrequency Flush/Shutdown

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
