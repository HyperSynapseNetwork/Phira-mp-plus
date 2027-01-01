# PMP 文档地图

> 本页是 PMP（Phira-mp+）文档的总索引：按角色给出阅读路径，并说明文档维护与自动校验约定。第一次接触项目请先看根目录 [README](../README.md)。

## 按角色阅读路径

### 服主 / 运维

1. [部署与运维](deployment.md)：一键安装与生命周期、Windows 安装与服务、手动/容器部署、运行/升级/备份恢复；配置见[配置参考](reference/config.md)，排障与事故见[排障与事故处理](operations/troubleshooting.md)。
2. [配置参考](reference/config.md)：全量配置项/默认值/示例、`compatibility`/`welcome`/`runtime`/`idle` 等分组与加载规则。
3. [CLI 手册](cli.md)：`pmpd`/`pmp` 用法、管理控制台命令、`pmp-admin` 备份恢复、基准测试与自动更新。
4. [功能总览](features.md)：PMP 相对官方 phira-mp 的新增行为（房间/游玩、认证、插件、持久化、OpenUDS、自动更新等）。
5. [配置 Schema](operations/config-schema.json)：`server_config.yml` 的机器可读字段、类型、默认值与 `x-pmp-tier` 分层元数据。
6. [隐私政策](privacy-policy.md) / [SECURITY](../SECURITY.md)：数据收集、保留期限与安全报告流程。

### 插件作者

1. [插件开发指南](plugin-dev.md)：从创建工程、WIT ABI、能力声明、HTTP/SSE 扩展到构建、部署与 manifest v2。
2. [对外 API 总览](api.md)：插件 WIT 接口概览（16 个接口）与 Capability 映射表、HTTP/SSE/WS 与 OpenUDS 的入口。
3. [插件 API 参考](reference/plugin-api.md)：WIT 逐接口的方法、参数、返回值与所需 Capability。
4. [功能总览](features.md)：插件事件、能力与宿主 API 概览。
5. 可编译示例与 fixture：`phira-mp-plus-server/tests/test-plugin/`。

### 集成方 / 外部工具

1. [对外 API 总览](api.md)：HTTP/SSE/WS、插件 API、Capability 映射表与 OpenUDS 的入口。
2. [HTTP / SSE / WebSocket API 参考](reference/http-api.md)：SSE/WS、插件 SSE 与动态路由、健康探针与可观测端点、插件状态查询补充。
3. [OpenUDS 本地控制 API 参考](reference/openuds.md)：本地控制 API（Unix 域套接字 / Windows 命名管道）的传输、认证、命令表、错误码、事件与订阅模型。
4. [CLI 手册](cli.md)：`pmp` 客户端子命令与 `cli.execute`。
5. [版本策略](versioning.md)：六轴版本、wire/DB/WIT 兼容规则与弃用记录。

### 贡献者

1. [CONTRIBUTING](../CONTRIBUTING.md)：反馈、PR 流程、本地门禁与发布说明。
2. [AGENTS.md](../AGENTS.md)：仓库结构、入口与状态 owner、构建/测试命令、关键不变量。
3. [架构](development/architecture.md)：系统边界、代码地图、Actor/持久化/插件与关键不变量；持久化模型见[持久化与数据一致性](development/persistence.md)，数据表见[数据存储总览](development/data-model.md)。
4. [测试指南](development/testing.md)：24 个集成测试 target、PostgreSQL/内嵌 PG 测试、CI job 与单跑方式。
5. [文档贡献指南](development/docs-contributing.md)：文档归属、自动校验、写作/格式、按改动类型的检查清单、迁移与术语约定（改文档前先读）。
6. 对外 API 参考页：[HTTP / SSE / WebSocket](reference/http-api.md)、[插件 API](reference/plugin-api.md)、[OpenUDS](reference/openuds.md)。
7. [错误码与 CLI 参考（英文）](development/error-codes.en.md) 与 [CHANGELOG](../CHANGELOG.md)。

### 安全与审计

1. [SECURITY](../SECURITY.md)、[隐私政策](privacy-policy.md)。
2. [版本策略](versioning.md)、[AGENTS.md](../AGENTS.md) 的“源码事实索引”。
3. 文档/契约校验入口：`scripts/check-docs.py`、`phira-mp-plus-server/tests/docs_contracts.rs` 与 `phira-mp-plus-server/tests/config_schema_contracts.rs`。

## 文档清单

### 根目录

| 文件 | 内容 |
|---|---|
| [README](../README.md) | 项目简介、最短安装路径、文档入口与性能参考 |
| [CONTRIBUTING](../CONTRIBUTING.md) | 反馈与贡献流程、本地门禁、分支与发布 |
| [AGENTS.md](../AGENTS.md) | 面向编码代理/贡献者的代码导航、命令与不变量 |
| [SECURITY](../SECURITY.md) | 漏洞报告流程、范围与加固预期 |
| [CHANGELOG](../CHANGELOG.md) | 版本变更摘要 |
| [THIRDPARTY_LICENSES](../THIRDPARTY_LICENSES) | 第三方依赖许可证声明 |

### `docs/`

| 文件 | 内容 | 何时看 |
|---|---|---|
| [features.md](features.md) | PMP 相对官方 phira-mp 的功能/行为总览（协议/数据模型见对应参考页） | 想知道“PMP 多了什么” |
| [message-display.md](message-display.md) | 系统聊天消息显示契约：前缀、触发点、范围、聊天历史回放、频率、长度、本地化键与去重策略 | 改消息文案/前缀、排查 `?：` 显示或历史回放 |
| [deployment.md](deployment.md) | 安装/升级/回滚/备份恢复/内嵌 PG/自动更新/运行行为 | 部署、升级、备份 |
| [reference/config.md](reference/config.md) | 全量配置参考：最小/完整示例、配置项表、compatibility/welcome/runtime/idle 等 | 改配置、查默认值/范围 |
| [reference/protocol.md](reference/protocol.md) | wire 协议命令/消息/状态枚举 | 看协议语义 |
| [operations/troubleshooting.md](operations/troubleshooting.md) | 容量参考、排障指南、事故处理 | 出问题、扩容 |
| [api.md](api.md) | 总览（HTTP/插件 API/能力表/OpenUDS 入口） | 写插件、做外部集成；查总览 |
| [reference/http-api.md](reference/http-api.md) | HTTP/SSE/WS、健康探针与可观测端点、插件 SSE 与动态路由、插件状态查询补充 | 集成 HTTP/SSE/WS |
| [reference/plugin-api.md](reference/plugin-api.md) | 插件 WIT 逐接口参考（方法、参数、返回值与所需 Capability） | 写插件、查 WIT 方法与能力 |
| [reference/openuds.md](reference/openuds.md) | OpenUDS 本地控制 API：传输、认证、命令表、错误码、跨层命名对照、事件、订阅模型、实现与配置 | 做外部工具/本地控制面集成 |
| [cli.md](cli.md) | `pmpd`/`pmp`、管理控制台命令、benchmark、update | 用 CLI/TUI 管理服务器 |
| [plugin-dev.md](plugin-dev.md) | 插件开发教程、能力、manifest v2、示例 | 开发/发布插件 |
| [versioning.md](versioning.md) | 六轴版本、发布与兼容/弃用记录 | 升级、判断兼容性 |
| [privacy-policy.md](privacy-policy.md) | 数据收集、存储、保留、共享与安全 | 部署合规、数据问题 |
| [development/architecture.md](development/architecture.md) | 系统边界、代码地图、核心组件、不变量 | 读懂实现、准备改代码 |
| [development/persistence.md](development/persistence.md) | 持久化模型：事务权威、写入顺序/确认语义、Touch/Judge 批写、HighFrequency 内部语义 | 改持久化/排障深入 |
| [development/data-model.md](development/data-model.md) | 房间/用户内存数据、22 张 PostgreSQL 表、保留与隐私边界 | 看数据模型/表清单 |
| [development/testing.md](development/testing.md) | 测试目标、PG/内嵌 PG 测试、CI job | 加测试、复现 CI |
| [development/docs-contributing.md](development/docs-contributing.md) | 文档归属/自动校验/写作/迁移/术语约定 | 改文档前 |
| [development/error-codes.en.md](development/error-codes.en.md) | 退出码、CLI 参考与错误消息格式（英文） | 自动化/外部工具 |
| [operations/config-schema.json](operations/config-schema.json) | `server_config.yml` 的 JSON Schema | 编辑器校验、配置字段查询 |
| [logo/phira-mp-banner.svg](logo/phira-mp-banner.svg) | 项目横幅 | — |

## 文档维护约定

> 以下为摘要；完整规范（按改动类型的检查清单、迁移/拆分步骤、术语速查）见[文档贡献指南](development/docs-contributing.md)。

- **一事实一归属**：配置字段与默认值以 [`docs/operations/config-schema.json`](operations/config-schema.json) 和 `phira-mp-plus-server/src/server/config.rs` 为准，参考说明集中写 [`docs/reference/config.md`](reference/config.md)（部署/运维步骤写 [`docs/deployment.md`](deployment.md)）；WIT 接口/函数以 `wit/phira-plugin.wit` 为准，能力以 `phira-mp-plus-server/src/capabilities/mod.rs` 为单一源；CLI 命令以 `phira-mp-plus-server/src/cli/commands/specs/` 为准并集中写 [`docs/cli.md`](cli.md)；测试入口集中写 [`docs/development/testing.md`](development/testing.md)。其它文档只保留摘要并链接到归属页，避免多处手写漂移。
- **自动校验**（改文档后至少运行第一项；涉及文档契约时以 CI `check` job 为准）：
  - `python3 scripts/check-docs.py`：Markdown 相对链接、`docs/`/`src/`/`scripts/` 路径、`cargo test --test` target、`install.sh` 选项、`pmpd [OPTIONS]` 块、WIT 接口/宿主函数计数、能力表三处一致性、`cli.md` 命令标题、配置 schema/模板/参考表/tier 分组与默认值抽检（`check_config_drift`）、README 性能块与禁用词。
  - `phira-mp-plus-server/tests/docs_contracts.rs`：README、`docs/`、`server_config.yml`、`config-schema.json` 的契约断言（含负对照）；由 CI `check` job 的 `cargo test --locked --workspace --all-features` 执行。
  - `phira-mp-plus-server/tests/config_schema_contracts.rs`：配置 schema 默认值/顶层键/`x-pmp-tier` 元数据与 `PlusConfig`、`PhiraHttpPolicy`、`CONFIG_SUMMARY_ROWS`、`validate()` 范围的对齐测试（含负对照）；同样由 CI `check` job 执行。
  - `python3 scripts/check-versioning.py --check`、`tests/wit_abi_contracts.rs`：版本轴与 WIT/ABI 一致性。
- **不要手改生成内容**：`README.md` 的 `<!-- BENCHMARK:START -->` / `<!-- BENCHMARK:END -->` 之间由 `scripts/update-readme-benchmark.py` 生成，仅通过该脚本更新；`docs/api.md` 的接口概览与 Capability 映射表、`docs/reference/plugin-api.md` 的逐接口参考需与 WIT、能力单一源保持一致（`scripts/check-docs.py` 会校验接口概览与能力表）。
- **链接与路径**：使用相对路径；文档中写到的 `docs/...`、`src/...`（相对 `phira-mp-plus-server/`）、`scripts/...` 路径必须真实存在；移动/重命名文档时同步更新所有入链与 `scripts/check-docs.py`/`tests/docs_contracts.rs` 中的路径。
- **命名与格式**：WIT 函数/接口用 kebab-case（如 `generate-uuid`、`phira-room-mgmt`），配置键/环境变量/表名用反引号原样书写；中文首次出现的术语可括注英文或代码标识；命令示例优先用 `pmp exec "<命令>"` 或 `pmpd [OPTIONS]` 代码块（`check-docs` 会解析后者）。
- **PR 文案**：面向用户与维护者，写清“改了什么、影响哪些读者、如何验证（如 `python3 scripts/check-docs.py`）”，不要写内部流程编号或审计编号；涉及契约/配置模板的改动同时说明保留/迁移了哪些字段。

> 更完整的贡献流程见 [CONTRIBUTING](../CONTRIBUTING.md)；项目结构与关键不变量见 [AGENTS.md](../AGENTS.md)。
