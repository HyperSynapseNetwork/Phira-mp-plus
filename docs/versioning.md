# 六轴版本

四个代码轴使用 SemVer 2.0.0；`wire_protocol` 是整数协议版本，`db_schema` 是迁移时间戳，二者不使用 SemVer。

| 轴 | 来源 | 规则 |
|---|---|---|
| `server` | `phira-mp-plus-server/Cargo.toml` | SemVer 2.0.0 |
| `plugin_sdk` | `phira-plugin-sdk/Cargo.toml` | 独立 SemVer |
| `server_api` | `phira-mp-plus-server-api/Cargo.toml` | SemVer；公共 API 破坏性变更升 MAJOR |
| `wit_abi` | `wit/phira-plugin.wit` 的 `package phira:plugin@X.Y.Z` | SemVer；兼容范围由 MAJOR.MINOR 决定 |
| `wire_protocol` | `phira-mp-common/src/lib.rs` 的 `PROTOCOL_VERSION` | 整数；当前 v1，破坏性变更才升 |
| `db_schema` | `phira-mp-plus-server/migrations/` 最新时间戳 | 只新增前向迁移，历史迁移不可修改 |

## 版本规则

- 版本号在改动它的 PR 中显式修改，CI 校验源码、`Cargo.lock` 与 `versioning.json` 一致；合并后不再自动 +1 patch。
- 发布：运行 **Bump Version**（默认 `patch`，需要时选 `minor`/`major`），它会提交版本、打 `v<server>` tag 并触发 Release。
- `server`：MAJOR 用于破坏性变更，MINOR 用于新功能，PATCH 用于兼容修复。
- `plugin_sdk` / `server_api` / `wit_abi` 各自独立递增，不跟随 `server`。
- `wire_protocol` 与 `db_schema` 只在协议或迁移发生变化时更新。

```bash
python3 scripts/check-versioning.py --check   # CI 门禁
python3 scripts/check-versioning.py --json
python3 scripts/check-versioning.py --write
python3 scripts/sync-workspace-version.py --package <package> <version>
```

## 运行时读取

- CLI：`version` 或 `version --json`。
- HTTP：`GET /api/version`，无需鉴权。

## 兼容与弃用

- **2.0.0（破坏性）**：产物硬改名（`phira-mp-plus-server` → `pmpd`，新增 `pmp`，`pmp-admin` 保留）；移除内嵌 TUI/控制台、`serve`/`ui` 子命令与 `local_transport` 第二套 RPC；默认配置/数据/日志/服务路径改为 `pmpd`。不保留旧名 symlink 或 `--embedded` 兼容。
- **2.1.x（向后兼容）**：Windows 本地控制面（Named Pipe / Windows 服务 / `install.ps1`）与 WAL/OpenUDS 修复；wire protocol v1、DB schema `20261129000004`、WIT ABI `0.3.0` 不变；`cli_enabled` 字段保留但不再影响启动；Linux 行为不变（Unix socket 语义保持）。
- **2.2.0（向后兼容新功能）**：插件 manifest v2 内联/内嵌（wasm custom section `pmp-manifest`；解析顺序：内嵌 → 同级 manifest → 旧 sidecar → 默认授予）；OpenUDS 只读目录 `capabilities`/`commands` 与 `pmp capabilities`、TUI 面板/补全内连；旧 `.capabilities.json` sidecar 继续兼容读取；wire protocol v1、DB schema、WIT ABI 不变。
- **下一版本（持久化精简与内嵌 PG 默认，升级注意）**：取消自研本地 WAL/DLQ 及相关配置/CLI（`wal inspect`、`dead-letter list/replay`），PostgreSQL 成为唯一持久化权威；Touch/Judge 用户数据继续批量写入 PostgreSQL（相关表保留）；新增 `embedded_postgres` 内嵌 PG 子进程并为**默认与推荐**数据库模式（系统 `initdb`/`pg_ctl`/`createdb`；`enabled` 默认 `true`，无外部 URL 时使用；显式外部 `database_url`/`PM_DATABASE_URL` **优先**，既有外部 PostgreSQL 配置无需修改继续工作；`enabled: false` 且无外部 URL 时 fail-closed；旧版无数据库配置会启动失败的配置升级后默认使用内嵌 PG）；`--init-config` 默认生成内嵌模板、`--external` 生成外部模板、`--embedded` 保留兼容；`--check-config` 输出 `database_mode`；仓库根 `server_config.yml`/首启模板默认内嵌；Linux 一键安装器 `install.sh` 默认切换为内嵌 PostgreSQL（安装服务端包/探测二进制并写内嵌配置，不启动系统服务、不建系统角色/库、不写 `/etc/pmpd/database_url`，unit 不依赖 `postgresql.service`；显式 `--db-url`/`--db-url-file` 或已有外部配置保持 external；升级不因内嵌配置缺少 URL 失败；`--user` 默认内嵌需已有服务端二进制；`--no-deps` 仍要求显式 `--db-url`/`--db-url-file`）；Windows 安装器 `install.ps1` 当前仍要求 `-DbUrl` 外部 PostgreSQL（默认内嵌为后续独立 PR）；旧 `server_config.yml` 中已移除的 runtime 字段会被忽略；旧版本遗留的未清空 WAL/dead-letter 文件会 fail-closed 阻塞启动，需先用旧版本清空（`pmp wal inspect` pending=0）或显式传 `--ignore-legacy-wal`；wire protocol v1、DB schema、WIT ABI 不变。
- 发布资产：`pmpd-*` / `pmp-*` / `pmp-admin-*`；`auto_update` 只选择 `pmpd-*`，不会误选 `pmp-*` / `pmp-admin-*`。
