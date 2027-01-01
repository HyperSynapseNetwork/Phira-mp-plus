# 文档贡献指南

本文说明 PMP 文档的归属约定、自动校验、写作/格式与迁移规则。文档总索引与按角色阅读路径见[文档地图](../README.md)；贡献流程见 [CONTRIBUTING](../../CONTRIBUTING.md)，项目结构与命令见 [AGENTS](../../AGENTS.md)，测试入口见 [测试指南](testing.md)。

## 1. 文档归属（当前结构）

| 主题 | 归属文件 | 说明 |
|---|---|---|
| 项目门面与最短上手 | [README](../../README.md) | 只保留“是什么 + 最短安装/启动路径 + 文档入口 + 性能参考”；细节下沉到 `docs/` |
| 文档总索引 | [docs/README.md](../README.md) | 按角色阅读路径、全部文档清单与维护约定摘要 |
| 功能与行为总览 | [features.md](../features.md) | PMP 相对官方 phira-mp 的新增能力、数据存储总览 |
| 消息显示契约 | [message-display.md](../message-display.md) | 系统聊天前缀/触发/范围/历史回放/频率/长度/本地化键与去重策略 |
| 部署、升级、备份、运行行为 | [deployment.md](../deployment.md) | 安装/升级/备份/恢复/内嵌 PG/自动更新/运行时重载/关闭与排障入口 |
| 配置参考 | [reference/config.md](../reference/config.md)（+ [config-schema.json](../operations/config-schema.json)） | 加载规则、最小/完整示例、全量配置项与 `compatibility`/`welcome`/`runtime`/`idle` 等分组；机器可读定义在 schema |
| 排障与事故 | [operations/troubleshooting.md](../operations/troubleshooting.md) | 容量参考、排障指南、事故处理 |
| 协议参考 | [reference/protocol.md](../reference/protocol.md) | wire 协议命令/消息/状态枚举 |
| 持久化/数据模型 | [development/persistence.md](persistence.md)、[development/data-model.md](data-model.md) | 事务权威、写入顺序/确认语义、HighFrequency 内部语义；22 张表与内存数据边界 |
| 对外接口 | [api.md](../api.md)（总览与能力表）+ [reference/http-api.md](../reference/http-api.md)、[reference/plugin-api.md](../reference/plugin-api.md)、[reference/openuds.md](../reference/openuds.md) | API 总览（HTTP/插件 API/能力表/OpenUDS 入口）；HTTP/SSE/WS、插件 WIT 逐接口参考与 OpenUDS 细节在 `reference/` 三页；能力表仍在 `api.md` |
| 插件开发 | [plugin-dev.md](../plugin-dev.md) | 插件作者教程、能力声明、manifest v2、示例 |
| CLI / 客户端 | [cli.md](../cli.md) | `pmpd`/`pmp` 选项、管理控制台命令、benchmark、update |
| 版本与兼容 | [versioning.md](../versioning.md) | 六轴版本、兼容/弃用记录 |
| 架构与实现 | [architecture.md](architecture.md) | 系统边界、代码地图、调用链、不变量 |
| 测试 | [testing.md](testing.md) | 24 个集成 target、PG/内嵌 PG、CI job（测试入口的唯一维护点） |
| 错误码/退出码参考 | [error-codes.en.md](error-codes.en.md) | 二进制/安装器退出码、错误消息格式（英文）；命令语法统一链到 `cli.md` |
| 隐私与安全 | [privacy-policy.md](../privacy-policy.md)、[SECURITY](../../SECURITY.md) | 数据收集/保留/共享、漏洞报告 |

**一事实一归属**：

- 配置字段、默认值、范围：以 `phira-mp-plus-server/src/server/config.rs` 与 [`docs/operations/config-schema.json`](../operations/config-schema.json) 为准；参考说明集中写 `reference/config.md`，部署/运维步骤写 `deployment.md`，其它文档只写摘要并链接。
- WIT 接口/函数/记录：以 `wit/phira-plugin.wit` 为准；能力以 `phira-mp-plus-server/src/capabilities/mod.rs` 为单一源；`api.md`（接口概览与能力表）、`plugin-dev.md`、`features.md` 的计数/清单与 `reference/plugin-api.md` 的逐接口参考必须与其一致（见 §3）；能力表仍在 `api.md`。
- CLI 命令/参数：以 `phira-mp-plus-server/src/cli/commands/specs/` 为准；`cli.md` 是唯一命令参考，`error-codes.en.md` 只保留退出码/错误格式并链接过去。
- 测试 target：以 `phira-mp-plus-server/tests/*.rs` 为准；`testing.md` 是唯一维护点，`AGENTS.md` 只保留指针与最常用命令。
- README 性能参考块：由 `scripts/update-readme-benchmark.py` 从 benchmark 结果生成，不要手改。

## 2. 写作与格式

- **链接**：文档间用相对 Markdown 链接；不要写会逃出仓库的链接。正文中提到的 `docs/...`、`src/...`（相对 `phira-mp-plus-server/`）、`scripts/...` 路径必须真实存在（`scripts/check-docs.py` 会检查）。
- **代码块**：`pmpd [OPTIONS]` 块中的选项必须存在于 `src/main.rs`（`check-docs` 校验）；`cargo test ... --test <target>` 的 target 必须是 `phira-mp-plus-server/tests/<target>.rs`；`docs/deployment.md` 的“一键安装与生命周期”段落中出现的 `--选项` 必须是 `install.sh` 支持的选项。
- **命令示例**：管理控制台命令优先写 `pmp exec "<命令>"`；`pmpd`/`pmp`/`pmp-admin` 的选项用 `--kebab-case`，与 `cli.md` 保持一致。
- **命名**：WIT 函数/接口用 kebab-case（如 `generate-uuid`、`phira-room-mgmt`）；配置键、环境变量、表名、JSON 字段用反引号原样书写；中文首次出现的术语可括注英文或代码标识（如“轮次（round）”“内嵌 PostgreSQL（`embedded_postgres`）”）。
- **配置示例**：示例应尽量可运行或明确标注占位符（如 `CHANGE_ME`）；说明字段时写清单位（`_secs`/`_ms`/`_days`）与是否可热更新；不要只写“见源码”。
- **语言**：中文为主；英文固定术语（WIT、OpenUDS、capability、deadline 等）保留。`error-codes.en.md` 为英文参考页，其余文档以中文撰写。
- **不写内部流程编号**：产品仓库的文档、注释、PR/提交信息只写技术事实与用户/维护者可见的影响；不写内部审计/施工编号或委托人语境。涉及版本兼容时写进 `versioning.md`/`CHANGELOG.md`。
- **性能与容量**：README 的性能块是 CI 沙箱参考，**不是容量承诺/SLO**；不要在其它文档中把它写成容量保证。避免在 README 性能块之外写旧容量数字（`docs_contracts` 会检查）。
- **PR 文案**：说明改了什么、影响哪些读者、如何验证（如 `python3 scripts/check-docs.py`、CI `check`）；搬迁/拆分文档时列出保留的旧路径/契约与同步更新的检查器。

## 3. 自动校验与契约

改文档后至少运行：

```bash
python3 scripts/check-docs.py
```

它检查：Markdown 相对链接、`docs/`/`src/`/`scripts/` 路径、`cargo test --test` target、`install.sh` 选项、`pmpd [OPTIONS]` 块、WIT 接口/宿主函数计数（16 接口 / 72 函数）、能力表三处一致性（`api.md` / `plugin-dev.md` / `features.md` 对照 `capabilities/mod.rs`）、`cli.md` 命令标题与注册表、配置 schema/`server_config.yml`/`reference/config.md`/`CONFIG_SUMMARY_ROWS` 的键、tier 分组、默认值抽检与范围样本、README 性能块标记与免责声明、禁用词表。

Rust 侧契约由 CI `check` job 的 `cargo test --locked --workspace --all-features` 执行，重点是：

- `phira-mp-plus-server/tests/docs_contracts.rs`：README/docs/`server_config.yml`/`config-schema.json` 的内容断言与负对照（例如 README 不得出现旧容量数字/已移除短语；deployment 必须保留遗留 WAL 升级与内嵌 PG 关键说明；config-schema 不得发明字段）。
- `phira-mp-plus-server/tests/config_schema_contracts.rs`：配置 schema 默认值 ↔ `PlusConfig::default()` / `PhiraHttpPolicy::default()`、顶层键往返、`CONFIG_SUMMARY_ROWS` tier 覆盖/计数与 `validate()` 范围边界的契约测试与负对照。
- `phira-mp-plus-server/tests/wit_abi_contracts.rs`、`scripts/check-versioning.py --check`：WIT/ABI 与六轴版本一致性。
- `scripts/sync-workspace-version.py --check`：版本号在源码、`Cargo.lock` 与 `versioning.json` 间一致。

**改契约测试/检查器时**：

- 必须保留或补充负对照（negative control）测试，确保守卫不是空转；不要删除已有负对照来“让 CI 变绿”。
- 同步修改 `scripts/check-docs.py` 中硬编码的路径/标题/计数（例如 `docs/api.md` 的 `### 接口概览`、`## 三、Capability 映射表`；`docs/cli.md`；`docs/development/error-codes.en.md`）与 `docs_contracts.rs` 的断言；两边都改才算完成搬迁。
- 本地无法运行 cargo 时以 CI `check` job 结果为准；失败时读取 Actions 原始日志定位到文件:行（不要只看 `gh run view --log` 的空输出）。

## 4. 按改动类型的检查清单

| 改动 | 需要同步的位置 |
|---|---|
| 配置键 / 默认值 / 范围 | `server/config.rs`（类型/默认/校验）、`docs/operations/config-schema.json`（含 `x-pmp-tier`/`x-pmp-order`）、`server_config.yml`、`docs/reference/config.md` 配置表/示例、`docs/deployment.md`（部署相关说明，若涉及）、`docs/features.md` 配置摘要（若涉及）、`server/config.rs` 单测、`docs_contracts` 与 `config_schema_contracts`、`scripts/check-docs.py` 的 `check_config_drift` |
| CLI 命令 / 选项 | `src/cli/commands/specs/*.rs`（注册/usage/audience）、实现、`docs/cli.md`（`### \`usage\`` 标题须与注册表匹配）、`tests/command_surface_contracts.rs`（数量上限/帮助文本）、必要时的 `error-codes.en.md`（仅退出码/格式） |
| 对外接口（HTTP/SSE/WS、OpenUDS） | 总览与能力表：`docs/api.md`（hub）；HTTP/SSE/WS 细节：`docs/reference/http-api.md`；插件 WIT 逐接口：`docs/reference/plugin-api.md`；OpenUDS：`docs/reference/openuds.md`；入口索引：`docs/README.md`；涉及契约时确认 `scripts/check-docs.py` 与 `tests/docs_contracts.rs` 仍通过 |
| WIT / 插件能力 | `wit/phira-plugin.wit`、`src/capabilities/mod.rs`、`docs/api.md`（接口概览/能力表；能力表仍在 api.md）、`docs/reference/plugin-api.md`（WIT 逐接口参考）、`docs/plugin-dev.md`（能力允许值/默认授予/WIT 概览）、`docs/features.md`（能力计数/插件概览）、`tests/wit_abi_contracts.rs`；涉及兼容性时更新 `versioning.json`/`docs/versioning.md`/`CHANGELOG.md` |
| 测试 target | `phira-mp-plus-server/tests/<target>.rs`、`docs/development/testing.md`（目标表与模块→测试映射）、`AGENTS.md` 的测试指针、必要时 `.github/workflows/build.yml` |
| 安装器选项 / 默认配置 | `install.sh`/`install.ps1`、`docs/deployment.md`（安装段与配置示例）、`README.md` 最短安装、`sh install.sh --self-test` / `install.ps1 -SelfTest`、`deploy-config` job |
| 版本 / 兼容 / 弃用 | `versioning.json`、`docs/versioning.md`、`CHANGELOG.md`、`scripts/check-versioning.py --check`；弃用项写清“旧名/替代/弃用版本/计划移除版本” |
| 架构 / 模块边界 | `docs/development/architecture.md`（代码地图/调用链/不变量）；若改变 `server/` 分层约定，同步 `src/server/mod.rs` 顶部注释与 `AGENTS.md` |
| README 性能块 | 只改 `scripts/templates/readme-benchmark.md` 或生成器；不要手改 README 的 `BENCHMARK:START/END` 之间内容 |

## 5. 迁移 / 拆分 / 重命名文档

1. **先改检查器与契约**：确认哪些路径/标题/计数被 `scripts/check-docs.py`、`tests/docs_contracts.rs` 硬编码（可先 `grep -n` 旧路径/旧标题）。
2. **保留入口或同步所有入链**：被契约要求存在的文件（`docs/features.md`、`deployment.md`、`api.md`、`cli.md`、`plugin-dev.md`、`development/error-codes.en.md`；以及 `reference/config.md`、`reference/protocol.md`、`operations/troubleshooting.md`、`development/persistence.md`、`development/data-model.md`）优先保留为 hub/摘要页，把明细移到新文件，避免一次性改断所有链接。
3. **同一 PR 内完成**：文档移动、链接更新、检查器/测试路径更新放在同一个 PR；跨 PR 搬迁容易让 CI 处于半红状态。
4. **验证**：`python3 scripts/check-docs.py` + CI `check`；对旧路径/旧标题做 `git grep` 确认无残留（保留的 stub 除外）。
5. **兼容外部链接**：仓库外可能有人链接 `docs/...`；删除/重命名前优先考虑保留 stub（顶部写“已迁移至 …”并链接新位置）或在 PR 说明中标注。

## 6. 术语速查（写作时统一）

| 概念 | 推荐写法 |
|---|---|
| 服务端守护进程 / 客户端 | `pmpd`（服务端） / `pmp`（独立客户端）；`pmpd` 无进程内控制台 |
| 房间 / 房间快照 | 房间；权威状态在 `RoomActorState`，只读快照 `RoomSnapshot` |
| 轮次（对局） | 面向用户可写“轮次（对局）”；数据/持久化/OpenUDS 用 `round`（`round_id`；`round_uuid` 为兼容/DB 别名） |
| 谱面 / 谱面时长 | 谱面 / 谱面时长（秒，`chart_duration`；未知回退 10000s） |
| 触控 / 判定 | 触控（touch）/ 判定（judge）；字段拼写 `judgement`（英式）保持 |
| 高频批写 | “高频批写通道（Touch/Judge）”；写 `mp_round_player_data` 与 `mp_runtime_telemetry_*` |
| 运行时遥测 | “运行时遥测”（`mp_runtime_telemetry_*`）；不要与“对局 Touch/Judge 用户数据”混称 |
| 持久化权威 | “PostgreSQL 是唯一持久化权威”；组件名 `PersistenceWorker`（持久化 worker） |
| 遗留工件 | “遗留 WAL/DLQ（dead-letter）工件”；`--ignore-legacy-wal` 同时覆盖 WAL 与 dead-letter |
| 内嵌 PostgreSQL | 首提“内嵌 PostgreSQL（`embedded_postgres`）”，后文可简称“内嵌 PG” |
| OpenUDS | “OpenUDS（Unix 域套接字 / Windows 命名管道）”；小写 `openuds` 仅用于配置键/模块/环境变量 |
| 账号 / 玩家 | 账号 = user（`user_id`）；对局内玩家 = player（`player_id`）；OpenUDS `player.*` 管理的是 Phira 用户账号 |
| 管理控制台 | `pmp` 的 TUI / `--plain` 交互 + `cli.execute`；不要称 `pmpd` 有内置控制台 |

> 更完整的命名/术语方案（含历史例外与弃用流程）见维护者方案文档；本页只固定日常写作口径，遇到不一致时以“源码/WIT/配置 schema + `scripts/check-docs.py` 的校验结果”为准。
