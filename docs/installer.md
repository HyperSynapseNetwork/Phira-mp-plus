# 一键安装与生命周期（`install.sh`）

`install.sh` 是 POSIX sh 编写的单文件安装器/运维入口，覆盖 `INST-01..18` 验收矩阵：环境识别、安全下载验签、数据库检查、配置与服务生成、健康门禁、指定版本安装/升级/回滚/卸载、幂等与 JSON 无人值守。

## 快速开始

无需克隆仓库，使用发布页脚本：

```sh
curl -fsSL https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.sh -o install.sh
sudo sh install.sh
```

从源码仓库运行时，下面的 `./install.sh` 等价。旧版本 Release 尚未附带脚本时，可从
`https://raw.githubusercontent.com/HyperSynapseNetwork/Phira-mp-plus/main/install.sh` 获取。

```sh
# 交互式安装（TTY 下中文引导；非 TTY 自动转为无人值守）
sudo ./install.sh

# 无人值守 + 机器可读
sudo ./install.sh install --non-interactive --json \
  --version v1.2.3 \
  --db-url 'postgres://pmp@127.0.0.1/phira_mp_plus' \
  --admin-ids 10001,10002

# 只预览配置（不写任何文件）
./install.sh --print-config --non-interactive --port 12346

# 诊断 / 升级 / 回滚 / 卸载
sudo ./install.sh doctor
sudo ./install.sh upgrade --version v1.2.4
sudo ./install.sh rollback
sudo ./install.sh uninstall            # 保留 data/config
sudo ./install.sh uninstall --purge --yes
```

退出码：`0` 成功；`2` 用法；`3` 环境不支持；`4` 下载/校验失败；`5` 数据库；`6` 配置；`7` 服务；`8` 健康检查失败；`9` 前向迁移后拒绝自动回滚。

## 命令

| 命令 | 说明 |
|---|---|
| `install`（默认） | 下载/校验固定版本 → 安装二进制 → 建目录/账号 → 生成配置 → 注册并启动 systemd → `/health/live`+`/health/ready` 门禁 |
| `upgrade` | 校验新版本 → 备份二进制 `.bak` 与 `VERSION.bak`、配置、DB schema 快照 → 重启 → 健康失败自动回滚（不可逆迁移时改为停机告警，退出 9） |
| `rollback` | 恢复 `.bak` 二进制与对应版本标记并重启 |
| `uninstall` | 停止并移除二进制/unit；默认保留 data/config/log；`--purge` 需 `--yes` |
| `doctor` | 环境、二进制版本、配置、服务状态、数据库连通、健康端点 |
| `version` | 打印已安装版本 |

## 选项

### 版本与来源

| 选项 | 默认 | 说明 |
|---|---|---|
| `--version vX.Y.Z` | latest GitHub release | 精确安装任意历史/预发布版本；`upgrade` 默认拒绝降级，需 `--allow-downgrade` |
| `--base-url URL` | `https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/download` | Release 下载基址；仅 HTTPS |
| `--local-binary PATH` | — | 离线安装/升级（跳过下载，仅用于内网或自建构建） |
| `--pubkey PATH` | — | `SHA256SUMS.sig`（minisign）公钥；存在签名而未提供会拒绝安装 |
| `--allow-unsigned` | 关 | 无 `.sig` 且无法用 `gh attestation verify` 验证 provenance 时仍接受 checksum-only（默认拒绝） |

### 路径与身份

| 选项 | 默认 |
|---|---|
| `--prefix DIR` | `/opt/phira-mp-plus`（二进制 + `VERSION`/`VERSION.bak`） |
| `--etc-dir DIR` | `/etc/phira-mp-plus`（`server_config.yml`，0600） |
| `--data-dir DIR` | `/var/lib/phira-mp-plus`（WAL/DLQ、插件，0750） |
| `--log-dir DIR` | `/var/log/phira-mp-plus`（0750） |
| `--backup-dir DIR` | `/var/lib/phira-mp-plus-backups`（升级快照） |
| `--user NAME` | `pmp`（不存在时 `useradd --system`） |
| `--service-name NAME` | `phira-mp-plus` |
| `--no-service` | 不写/不启动 systemd（容器或测试环境） |

### 配置

| 选项 | 默认 | 生成键 |
|---|---|---|
| `--port N` | 12346 | `port` |
| `--http-port N` | 12347（0 关闭 HTTP） | `http_port` |
| `--http-bind ADDR` | 127.0.0.1 | `http_bind_address` |
| `--db-url URL` / `--db-url-file PATH` | `postgres://pmp@127.0.0.1/phira_mp_plus` | `database_url`（文件形式便于 secret 挂载；也支持 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`） |
| `--admin-ids LIST` | 空 | `admin_phira_ids` |
| `--monitors LIST` | 空 | `monitors` |
| `--server-name NAME` | `Phira-mp+` | `server_name`（YAML 转义） |
| `--log-retention N` | 7 | `log_retention_days` |
| `--shutdown-timeout N` | 20 | `graceful_shutdown_timeout_secs`（unit 的 `TimeoutStopSec=30`） |
| `--auto-update` / `--no-auto-update` | 关 | `auto_update.enabled` |
| `--force-config` | 关 | 允许覆盖已有配置（默认严格保护） |
| `--print-config` | — | 输出 YAML 后退出，不写文件 |

### 行为

| 选项 | 说明 |
|---|---|
| `--non-interactive` | 不提示；stdin 非 TTY 自动启用 |
| `--yes` | 确认破坏性步骤（`uninstall --purge` 必需） |
| `--json` | NDJSON 输出，`--json`/非 TTY 下零中文提示污染 |
| `--dry-run` | 打印计划，不落盘、不下载 |
| `--skip-health` | 跳过健康门禁（不推荐） |
| `--skip-db-check` | 跳过 `psql` 连通检查（离线安装） |
| `--allow-downgrade` | 允许 `upgrade` 安装更旧版本 |
| `--purge` | 卸载时同时删除 data/config/log/backups |
| `--self-test` | 离线自检（CI 使用；含安装→升级→回滚→卸载沙箱） |

## 安全与数据保护

- 下载只走 HTTPS + TLS 1.2；固定 tag 从 `releases/download/<tag>/` 获取；先校验 `SHA256SUMS`，再尝试 `.sig`/GitHub attestation。
- 数据库只读探测（`select 1`），绝不创建/清空库；首次启动由服务端执行迁移。
- 配置首次生成后默认不覆盖；`--force-config` 才替换。
- 升级前保存二进制 `.bak`、`VERSION.bak`、配置副本与 DB schema 版本；健康失败自动回滚。
- **不可逆迁移护栏**：升级前后 `_sqlx_migrations` 最大版本变化时拒绝自动回滚（退出 9），保留快照供人工恢复。
- 临时文件使用 `mktemp -d` 并在 EXIT/INT/TERM/HUP 清理；下载校验成功后才原子替换。

## INST-01..18 对照

| 编号 | 实现 |
|---|---|
| INST-01 | `detect_os/arch/libc/init`，`--dry-run` 输出 backend；`port_in_use` 辅助 |
| INST-02 | `install` 一条命令完成二进制、目录、配置、unit、启动、健康 |
| INST-03 | HTTPS-only、固定 tag、SHA256SUMS + `.sig`/attestation，默认拒绝未验证 |
| INST-04 | `--db-url/--db-url-file`、`psql select 1`、缺失 psql 警告 |
| INST-05 | `render_config` + 原子写 + 0600 + 默认不覆盖 |
| INST-06 | `useradd --system`、目录 0750、配置 0600；root 检查 |
| INST-07 | 生成 unit（`TimeoutStopSec=30`、含 log 的 `ReadWritePaths`、无 `MemoryDenyWriteExecute`） |
| INST-08 | 安装/升级后轮询 `/health/live` 与 `/health/ready` |
| INST-09 | `--version` 任意 tag；tag 语法校验 |
| INST-10 | 升级备份 `.bak`/`VERSION.bak`/配置/DB schema 快照 |
| INST-11 | 健康失败自动回滚；schema 变化时退出 9 |
| INST-12 | `mktemp -d` + trap 清理 + 校验后替换 |
| INST-13 | 幂等：已有用户/目录/配置不重复创建、不覆盖 |
| INST-14 | 默认保留数据；`--purge --yes` 才彻底删除 |
| INST-15 | `--non-interactive --yes --json`、稳定退出码 |
| INST-16 | 仅 TTY 中文引导（含“少女祈祷中…”）；JSON/非 TTY 静默 |
| INST-17 | 需在真实 systemd/Docker 发行版执行（CI `--self-test` 覆盖离线生命周期，真实 E2E 仍为外部验收） |
| INST-18 | 本文档给出安装→体检→升级→回滚→卸载闭环；`docs/deployment.md` 链接至此 |

## 中国大陆网络提示

安装器使用官方 GitHub 下载源。网络受限时可：

```sh
# 1) 走系统/终端代理（curl 自动遵循 HTTPS_PROXY）
export HTTPS_PROXY=http://127.0.0.1:7890
sudo -E ./install.sh install --version v1.2.3 ...

# 2) 用 --version 跳过 GitHub API，只下载固定版本资产
sudo ./install.sh install --version v1.2.3

# 3) 完全离线：先自行下载并校验资产，再本地安装
sudo ./install.sh install --local-binary /path/to/phira-mp-plus-server
```

## 限制

- 仅支持 Linux x86_64/aarch64；Windows 不提供安装器。
- 未提供 `SHA256SUMS.sig` 的旧版本默认会被拒绝（可用 `--allow-unsigned` 显式降级为 checksum-only）。
- 真实发行版/Docker E2E 必须在具备 systemd/docker 的环境执行；CI 只跑离线自检和生命周期沙箱。
