# Phira-mp+ 部署与运维

本文档涵盖 PMP 的安装、环境配置、备份/恢复、升级/回滚、内嵌 PostgreSQL、自动更新与运行时行为。全量配置项与示例见 [reference/config.md](reference/config.md)，排障/事故/容量见 [operations/troubleshooting.md](operations/troubleshooting.md)，持久化模型见 [development/persistence.md](development/persistence.md)；配置的 JSON Schema 见 [`operations/config-schema.json`](operations/config-schema.json)。

---

## 一键安装与生命周期（推荐）

无需克隆仓库，直接使用发布页脚本：

```sh
curl -fsSL https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.sh -o install.sh
sudo sh install.sh
```

下载通过 HTTPS 完成，并用 Release 的 `SHA256SUMS` 校验每个二进制；缺失或不匹配时退出 `4`。

> [!NOTE]
> **服务端默认为内嵌 PostgreSQL**：直接运行 `pmpd`（或使用其配置模板生成命令）时，若未配置外部 `database_url`/`PM_DATABASE_URL`，会自动使用内嵌 PG 子进程；外部 PostgreSQL 为可选/大服方案（见下文「一、环境配置」）。
>
> 一键安装脚本默认使用内嵌 PostgreSQL（与 `pmpd` 默认一致）：未指定 `--db-url`/`--db-url-file`（且环境变量、已有配置与 `$ETC_DIR/database_url` 中均无外部 URL）时，安装器识别 `apt-get`/`dnf`/`yum`/`apk` 安装 PostgreSQL 服务端包，探测 `initdb`/`pg_ctl`/`createdb`/`postgres`（写入 `embedded_postgres.binaries_dir`），生成内嵌配置（`data/postgres`、端口 `54329`、`user`/`database` 为 `pmp`），**不启动系统 PostgreSQL 服务、不创建系统角色/数据库、不写 `/etc/pmpd/database_url`**，systemd unit 不含 `postgresql.service` 依赖。显式 `--db-url`/`--db-url-file`（或 `PM_DATABASE_URL`、已有配置/`database_url` 文件中的外部 URL）继续走外部 PostgreSQL：安装器不自动安装/启动本机 PostgreSQL，配置保留 `database_url`，unit 保留 `After=network-online.target postgresql.service`。

安装器依赖与数据库细节：默认内嵌模式下自动安装缺失的 `curl`、`ca-certificates` 与 PostgreSQL 服务端包；找不到服务端二进制且无法安装（非 root、无包管理器）或安装后仍缺 `initdb`/`pg_ctl`/`createdb`/`postgres` 时退出 `5` 并给出指引。使用外部数据库传 `--db-url`/`--db-url-file`；完全跳过自动依赖传 `--no-deps`（仍须显式传 `--db-url`/`--db-url-file`，此时只写外部 PostgreSQL 配置）。`--dry-run` 只打印将执行的包与内嵌/外部模式，不改系统。升级/回滚/`doctor` 在已有配置、`$ETC_DIR/database_url` 或显式参数存在外部 URL 时保持外部模式，否则使用内嵌模式（升级不会因缺少 URL 失败）；`doctor` 对内嵌模式检查 PostgreSQL 服务端二进制与配置，不会因没有外部 URL 误报数据库连接失败。

用户级安装（无需 root，不创建 systemd，也不会安装依赖或 PostgreSQL；默认使用内嵌 PostgreSQL，需本机已有服务端二进制，否则退出 `5` 并提示自备外部 URL）：

```sh
sh install.sh --user
sh install.sh --user --db-url 'postgres://user:password@host:5432/phira_mp_plus'
```

默认目录：`PREFIX=~/.local`（二进制在 `~/.local/bin`）、`ETC_DIR=~/.config/pmpd`、`DATA_DIR=~/.local/share/pmpd`、`LOG_DIR=~/.local/state/pmpd/log`、`BACKUP_DIR=~/.local/state/pmpd/backups`；可用 `--prefix`/`--etc-dir`/`--data-dir`/`--log-dir`/`--backup-dir` 覆盖。未提供 `--db-url`/`--db-url-file` 且本机没有 PostgreSQL 服务端二进制时退出 `5`（`--user` 无法安装包；可手动安装服务端包、设置 `PMP_PG_SERVER_BIN`，或改传 `--db-url`）。安装会把 `$PREFIX/bin` 幂等写入当前 shell 的 rc（bash/zsh/fish/sh/ash，带 `# pmpd` 标记），`--no-modify-path` 关闭；GitHub Actions 写入 `$GITHUB_PATH`。`install`/`upgrade`/`rollback`/`uninstall`/`doctor` 均支持 `--user`；升级保留 `.bak`，卸载默认保留 data/config。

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

### 安装完成后

默认系统安装已启动 `pmpd.service`，无需再手动启动守护进程。二进制装在 `/opt/pmpd`，安装器不改系统 `PATH`，所以直接输入 `pmp` 或 `pmpd` 可能提示 `command not found`。默认配置下：

```sh
systemctl status --no-pager pmpd.service
sudo journalctl --no-pager -n 50 -u pmpd.service
sudo -u pmp /opt/pmpd/pmp --socket /run/pmp/pmp.sock status
sudo -u pmp /opt/pmpd/pmp --socket /run/pmp/pmp.sock attach
```

OpenUDS 只接受与 `pmpd` **同一 Unix UID** 的客户端，不要放宽 socket 权限。如果修改了 `openuds.socket_path` 或服务环境中的 socket 路径，请用实际路径。`attach` 默认只读；需要输入管理命令时，在 `attach` 前加 `--write`。自定义服务名、账号和目录时，以安装器打印的命令为准。

`--user`、`--no-service` 或没有 systemd 时，安装器**没有启动服务**。确认没有实例在运行后，复制安装器打印的前台启动命令：使用能访问配置和数据的非 root 账号（内嵌 PostgreSQL 不能以 root 运行），通过 `--work-dir` 和 `--config` 指向安装的数据与配置目录。手动启动示例通过 `PMP_SOCKET` 使用数据目录下的私有 `run/pmp.sock`，不依赖 systemd 创建 `/run/pmp`。启动后，在另一个终端以相同 UID 连接；离线安装未提供 `pmp` 时，先取得对应版本的客户端。`--json` 不输出这些面向人的命令。

## Windows 安装与 Windows 服务

Windows x86_64 使用发布页的 `install.ps1`（PowerShell 5.1+；Windows 10/11 或 Server 2019+）。安装器**不会**自动安装 PostgreSQL：请先准备可访问的 PostgreSQL，并用 `-DbUrl` 或 `-DbUrlFile` 传入连接串（首次安装必填）；注册/启动 Windows 服务需要管理员 PowerShell。

> Windows 说明：`pmpd` 服务端默认数据库模式同样是内嵌 PostgreSQL（`embedded_postgres.enabled` 默认 `true`），但 Windows 下需要自备 PostgreSQL 服务端二进制（`initdb.exe`/`pg_ctl.exe`/`createdb.exe`，在 PATH 或 `embedded_postgres.binaries_dir` 中）且服务账号需有权限；当前 CI 仅验证 Linux 内嵌模式。Linux 安装器 `install.sh` 已默认内嵌；Windows 安装器 `install.ps1` 目前仍要求 `-DbUrl` 外部 PostgreSQL（默认内嵌为后续独立 PR）；Windows 上优先使用外部 PostgreSQL。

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

PMP 使用 **PostgreSQL** 作为唯一持久化权威。数据库连接有两种方式：

- **内嵌 PostgreSQL 子进程（默认与推荐）**：无需手工建库/建角色。`pmpd` 通过系统 PostgreSQL 服务端二进制（`initdb`/`pg_ctl`/`postgres`/`createdb`）管理一个仅监听 `127.0.0.1` 的本地集群（数据目录默认 `data/postgres`）。需要以**非 root** 用户运行，并安装发行版 PostgreSQL 服务端包；不新增 Rust 依赖。
- **外部 PostgreSQL（可选；大服/托管数据库/已有实例）**：设置 `database_url`（或 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）即自动优先使用外部数据库；旧配置无需改动继续工作。数据库需预先创建，PMP 只执行迁移、不会建库。

选择规则：显式外部 URL **优先于**内嵌默认；无外部 URL 时若 `embedded_postgres.enabled` 为 `true`（默认）使用内嵌 PG；`embedded_postgres.enabled: false` 且无外部 URL 则启动失败（fail-closed）。

### 默认：内嵌 PostgreSQL（推荐）

安装 PostgreSQL 服务端二进制（仅需服务端包，无需 systemd 启动系统数据库；内嵌模式会启动自己的本地集群）：

```bash
sudo apt update && sudo apt install -y postgresql
# 二进制通常在 /usr/lib/postgresql/<ver>/bin，不在 PATH 时在配置里设置
# embedded_postgres.binaries_dir: /usr/lib/postgresql/16/bin
```

生成默认模板（内嵌 PG 已启用、`database_url` 为空），或直接使用仓库根 `server_config.yml`：

```bash
# 以普通用户（非 root）运行；输出/写入默认内嵌模板
pmpd --init-config server_config.yml
pmpd --check-config --config server_config.yml   # database_mode = embedded
pmpd --config server_config.yml                  # 首次启动自动 initdb/createdb 并启动本地集群
```

数据目录默认 `data/postgres`（Unix 权限收紧为 `0700`，首次启动自动 `initdb --auth=trust --encoding=UTF8 --no-locale`，随后 `pg_ctl start` 仅监听 `127.0.0.1` 并创建应用数据库）。日志写入 `<data_dir>/pmpd-postgres.log`。详见下文「内嵌 PostgreSQL 子进程」。

> 系统级 systemd 部署请让服务以普通用户（如 `pmp`）运行，而不是 root；PostgreSQL 服务端拒绝 root。

### 可选：外部 PostgreSQL（大服/托管数据库/已有实例）

```bash
sudo apt update && sudo apt install -y postgresql
sudo systemctl start postgresql
sudo -u postgres psql -c "ALTER USER postgres PASSWORD 'your_password';"
sudo -u postgres createdb phira_mp_plus
```

然后设置 `database_url`（或 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）；生成外部模板：

```bash
pmpd --init-config server_config.yml --external --force
# 把模板中的 CHANGE_ME 占位符替换为真实连接串（或设置 PM_DATABASE_URL 覆盖）
```

> 外部 URL 非空时外部 PostgreSQL 优先于内嵌默认，`embedded_postgres` 配置被忽略且不参与校验；可同时设置 `embedded_postgres.enabled: false` 显式声明外部模式。仓库根 `server_config.yml` 默认是内嵌模式样例，外部占位连接串以注释形式给出（不要直接取消注释后不替换就启动）。
> 数据库需先创建（`createdb`），PMP 启动后自动 sqlx 迁移建表。
> 以非 postgres 用户运行时，`localhost` 走密码认证，需先设置 postgres 密码（`ALTER USER`）。

### Docker Compose（外部 PostgreSQL）

`docker-compose.yml` 通过 `PM_DATABASE_URL` 连接 Compose 内的 `postgres` 服务，并只读挂载 `./server_config.yml`。外部 URL 优先于内嵌默认，因此 Compose 部署始终使用外部 PostgreSQL、不会启动内嵌集群，也**无需修改 `docker-compose.yml` 或 `server_config.yml`**；`server_config.yml` 仍可保持默认的内嵌模式样例。若想显式声明外部模式，可在 Compose 环境中改用外部模板（`pmpd --init-config --external`）并保持 `PM_DATABASE_URL`。Docker 镜像不包含 PostgreSQL 服务端二进制，不能使用内嵌模式。

### 启动

```bash
# 启动前可离线校验（不启动服务/不连 DB/不写文件）：0=合法，1=非法
# 首行 database_mode 会显示 embedded / external / none
pmpd --check-config --config server_config.yml

# 默认内嵌模式（非 root；使用默认模板或仓库 server_config.yml）
./pmpd-linux-musl --config server_config.yml

# 或外部 PostgreSQL：环境变量优先于内嵌默认
PM_DATABASE_URL="postgres://postgres:your_password@localhost:5432/phira_mp_plus" ./pmpd-linux-musl
# 首次启动若 --config 文件不存在：会生成默认内嵌模板并打印下一步后以非零退出，按提示校验/启动
```

配置加载优先级：**YAML < 环境变量（`PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）< CLI 参数**；数据库选择优先级：**外部 `database_url`（含环境变量）> 内嵌 PG 默认**。

---

## 服务发现（SRV）

PMP 不发布 mDNS；如客户端依赖 `_phira._tcp` SRV 记录，请在 DNS/反向代理侧配置，使记录指向同一 TCP 游戏端口：

```dns
_phira._tcp.example.com. 300 IN SRV 0 5 12346 game.example.com.
```

`Target` 必须是客户端可解析的主机名，`Port` 必须与 `port`（默认 12346）一致；HTTP 端口不参与该记录。

## 二、配置说明

本节保留部署/运行相关的配置加载、重载、关闭、内嵌 PostgreSQL 与自动更新；**全量配置项、默认值、最小/完整示例、数据文件路径与 `compatibility`/`welcome`/`wasm_runtime`/`runtime`/`idle` 等字段参考见 [reference/config.md](reference/config.md)**（机器可读定义见 [`operations/config-schema.json`](operations/config-schema.json)，模板见仓库根 [`server_config.yml`](../server_config.yml)）。

> 持久化模型（事务权威、写入顺序与确认语义、Touch/Judge 批写、HighFrequency 内部语义）见 [development/persistence.md](development/persistence.md)；数据表清单见 [development/data-model.md](development/data-model.md)；排障/事故/容量见 [operations/troubleshooting.md](operations/troubleshooting.md)。
>
> 离线校验 `pmpd --check-config`、模板生成 `pmpd --init-config` 与首次启动行为见 [reference/config.md](reference/config.md) 的「离线校验与模板生成」。

> **编译特性**：当前默认特性为 `postgres` 和 `wit-bindgen`，常规 `cargo build --release` 已包含 PostgreSQL 与完整 WIT 插件系统。需要裁剪功能时再使用 `--no-default-features`。

> **注意**：`http_port` 是内部 HTTP/SSE/WebSocket 端口，不应直接暴露到公网。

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

### 内嵌 PostgreSQL 子进程（`embedded_postgres`，默认与推荐）

`pmpd` 通过**系统已安装的 PostgreSQL 服务端二进制**（`initdb`、`pg_ctl`、`postgres`、`createdb`）管理一个仅监听 `127.0.0.1` 的本地集群；不新增 Rust 依赖，也不需要更新 `Cargo.lock`。**这是默认与推荐的数据库模式**：没有外部 `database_url` 时自动启用；外部 PostgreSQL 为可选方案。

```yaml
# 默认（enabled 可省略，默认 true）：无外部 database_url 时使用内嵌 PG
embedded_postgres:
  enabled: true              # 默认 true；false 表示只允许外部 PostgreSQL（无外部 URL 时 fail-closed）
  data_dir: data/postgres   # 不能含空白或引号；Unix 下权限收紧为 0700
  port: 54329               # 1024..=65535；仅监听 127.0.0.1
  user: pmp                 # [A-Za-z_][A-Za-z0-9_]*（initdb 创建的超级用户）
  database: pmp             # [A-Za-z_][A-Za-z0-9_]*（首次启动自动 createdb）
  # binaries_dir: /usr/lib/postgresql/16/bin   # 默认从 PATH 查找
  timeout_secs: 30          # initdb / pg_ctl 就绪与停止等待（1..=300）

# 外部 PostgreSQL（可选/大服方案）：设置 database_url 后外部 URL 优先于内嵌默认，
# 内嵌配置被忽略；可同时设置 embedded_postgres.enabled: false 显式声明外部模式。
# database_url: "postgres://user:password@host:5432/phira_mp_plus"
```

行为与约束：

- **默认与优先级**：`embedded_postgres.enabled` 默认 `true`，无外部 `database_url`/`PM_DATABASE_URL`/`PM_DATABASE_URL_FILE` 时自动使用内嵌 PG；显式外部 URL 优先（旧外部 PostgreSQL 配置无需改动继续工作）；`embedded_postgres.enabled: false` 且无外部 URL 时启动前 fail-closed。内嵌字段仅在内嵌模式生效时校验；外部 URL 存在时忽略内嵌字段且不校验。
- **依赖**：需要 PostgreSQL 服务端包（Debian/Ubuntu：`postgresql`；RHEL 系：`postgresql-server`）。二进制不在 PATH 时用 `binaries_dir` 指定（如 `/usr/lib/postgresql/16/bin`）。找不到 `initdb`/`pg_ctl`/`createdb` 时启动 **fail-closed** 并提示安装或设置 `binaries_dir`。
- **非 root**：PostgreSQL 服务端拒绝以 root 运行；`pmpd` 以 root 启动内嵌模式会在启动前 fail-closed，请改用普通用户运行（或外部 `database_url`）。系统级安装建议使用专用服务账号。
- **首次启动**：`data_dir` 不存在或无 `PG_VERSION` 时自动执行 `initdb --auth=trust --encoding=UTF8 --no-locale`；随后 `pg_ctl start` 以 `-h 127.0.0.1 -p <port>`（Unix 额外 `-k <data_dir>` 放置 Unix socket）启动，等待 TCP ready 后创建应用数据库。`initdb` 输出与 `pg_ctl` 启动日志写入 `<data_dir>/pmpd-postgres.log`；失败时错误信息带日志尾部。
- **认证/监听面**：仅 TCP `127.0.0.1` 与数据目录内 Unix socket；本地 `trust` 认证且连接串带 `sslmode=disable`——不要把 `data_dir` 暴露给不可信用户，也不要改监听地址。
- **崩溃/复用**：上次进程异常退出遗留的集群会在下次启动时通过 `pg_ctl status` 检测并复用；优雅停机时在持久化 worker、心跳与受监督任务全部结束后执行 `pg_ctl stop -m fast`（失败会使停机非零退出且不视为干净重启）。`kill -9` 后可能残留 PostgreSQL 进程，下次启动会复用并在停机时停止。
- **备份/恢复**：`pmp-admin` 会从配置推导同一 loopback URL（默认内嵌模式无需 `embedded_postgres` 块即可推导默认端口/库；显式块则按其 `port`/`user`/`database`；外部 URL 优先），仍使用 `pg_dump`/`pg_restore`。由于 `pmpd` 停机时会停止内嵌集群：备份请在 `pmpd` 运行期间执行（在线 `pg_dump`），或先手动启动集群；恢复必须先停 `pmpd`，内嵌模式下请手动启动集群后再运行 `pmp-admin backup restore`，完成后再停止 PG（或临时改用外部 PostgreSQL 执行恢复）。手动启动示例：`pg_ctl -D <data_dir> -l <data_dir>/pmpd-postgres.log -o "-p <port> -h 127.0.0.1" -w start`（Unix 可加 `-k <data_dir>`）。`pmp-admin` 不会自动拉起/停止内嵌集群。
- **Windows**：代码路径按平台处理 `.exe` 与参数差异，但 PostgreSQL 服务端在 Windows 下对服务账号/权限敏感；当前 CI 仅验证 Linux 内嵌启动/迁移/停止，Windows 建议使用外部 PostgreSQL（或手动验证后启用）。Windows 服务/安装器 `install.ps1` 当前仍要求外部 PostgreSQL（Linux `install.sh` 已默认内嵌）。
- **已有外部数据**：内嵌模式首次会创建空集群，不会自动迁移外部数据库数据；切换前请用 `pmp-admin backup create` + `pmp-admin backup restore` 或逻辑导出导入。

**切换与升级兼容**：
- 已有 `database_url`/`PM_DATABASE_URL` 的部署升级后仍走外部 PostgreSQL，无需修改配置；`embedded_postgres.enabled: false` + 外部 URL 同样有效。
- 旧版本中无数据库配置（`database_url` 为空、未启用 embedded）会启动失败；升级后同一配置会默认使用内嵌 PG（这是新默认）。如需外部 PostgreSQL，请设置 `database_url` 或 `embedded_postgres.enabled: false` + 外部 URL。
- 从旧版本升级时先按「从旧版本升级（遗留 WAL/DLQ）」清空旧 WAL/DLQ；显式切到内嵌模式前确认 `database_url` 已清空且 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE` 未设置。
- 使用一键安装脚本的现有部署升级时，`/etc/pmpd/server_config.yml` 与 `/etc/pmpd/database_url` 中已有的外部 PostgreSQL 配置会被保留，继续走外部模式；未配置外部 URL 的安装（含新安装与内嵌配置）继续使用内嵌模式。

### PostgreSQL 事务权威（无本地 WAL/DLQ）

> 写入顺序、确认语义与 Touch/Judge 批写细节见 [development/persistence.md](development/persistence.md)。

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

> 排障、事故处理与容量规划见 [operations/troubleshooting.md](operations/troubleshooting.md)；持久化写入顺序与确认语义见 [development/persistence.md](development/persistence.md)；全量配置参考见 [reference/config.md](reference/config.md)。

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

### 宿主确认与无头处理

- **信任模型不变**：OpenUDS 仍是本地控制面（Unix socket `0700`/`0600` + 同 UID `SO_PEERCRED`；Windows 命名管道 ACL + 客户端进程 token；或 `auth_token` 模式）；同 UID 本机进程已被视为完全可信。`confirmation.*` 不是远程鉴权边界，也不改变默认 full-trust；只是把宿主需要操作员裁决的待确认放到 daemon 内存并经已认证宿主会话查询/应答。仅 host 内部代码可创建待确认，OpenUDS 只暴露列出/应答，插件与 WIT 不可达；适配器可后续接入 `uds_pair`（配对）与 `plugin_update`（插件审批），本次构建不创建这两类确认。
- **生命周期与无头处理**：pending 仅存在于 daemon 内存，不持久化、不进入备份/PG，重启即清空；每条带 TTL（默认 60 秒，范围 10ms–1h），到期在下次访问（list/respond/创建/显式 sweep）时自动拒绝并记录审计；`later` 仅保留 pending，不自动批准。TUI attach 约每秒轮询 `confirmation.list` 并显示 `[! 待确认 N]` 与通用 modal；`--plain`/非 TTY 在 attach 时打印待确认摘要与命令提示，不弹窗、不读 stdin 确认；无头环境使用 `pmp confirm list`、`pmp confirm approve <id>`、`pmp confirm reject <id>`（`--json` 可脚本化；缺参退出 `2`，daemon 拒绝退出 `1`）。审计/日志只记录 id/kind/origin/action/choice，不记录 title/body 文本；`pmp confirm --json` 只返回 daemon 清洗后的待确认载荷，不包含服务端密钥或 token。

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
