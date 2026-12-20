<div align="center">

# Phira-mp+

<img src="docs/logo/phira-mp-banner.svg" width="60%" alt="Phira-mp+ banner" />

**Phira-mp+（PMP）** — 基于 [phira-mp](https://github.com/HyperSynapseNetwork/phira-mp) 的 Phira 多人游戏服务端 · Rust / WASM 插件 / PostgreSQL / Actor 模型

<br/>

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-dea584.svg?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Build](https://github.com/HyperSynapseNetwork/Phira-mp-plus/actions/workflows/build.yml/badge.svg)](https://github.com/HyperSynapseNetwork/Phira-mp-plus/actions/workflows/build.yml)
[![Tokio](https://img.shields.io/badge/Tokio-异步-e0c0a0.svg?logo=rust&logoColor=white)](https://tokio.rs/)
[![Docker](https://img.shields.io/badge/Docker-Ready-2496ED.svg?logo=docker&logoColor=white)](https://www.docker.com/)
[![PostgreSQL](https://img.shields.io/badge/PostgreSQL-数据库-336791.svg?logo=postgresql&logoColor=white)](https://www.postgresql.org/)
[![Axum](https://img.shields.io/badge/Axum-HTTP%2FSSE%2FWS-0b0b0b.svg?logo=rust&logoColor=white)](https://github.com/tokio-rs/axum)
[![wasmtime](https://img.shields.io/badge/wasmtime-WASM%20插件-2E3B4E.svg?logo=rust&logoColor=white)](https://wasmtime.dev/)
[![WIT](https://img.shields.io/badge/插件%20ABI-WIT%20component-7f52ff.svg)](https://component-model.bytecodealliance.org/)
[![i18n](https://img.shields.io/badge/i18n-fluent-1b6ac9.svg)](https://projectfluent.org/)
[![GitHub stars](https://img.shields.io/github/stars/HyperSynapseNetwork/Phira-mp-plus?style=social)](https://github.com/HyperSynapseNetwork/Phira-mp-plus/stargazers)
[![Last commit](https://img.shields.io/github/last-commit/HyperSynapseNetwork/Phira-mp-plus)](https://github.com/HyperSynapseNetwork/Phira-mp-plus/commits/main)
[![Gitee](https://img.shields.io/badge/Gitee-镜像仓库-c71d23?logo=gitee&logoColor=white)](https://gitee.com/HyperSynapse-Network/Phira-mp-plus)

</div>

> GitHub 主仓库：<https://github.com/HyperSynapseNetwork/Phira-mp-plus> · Gitee 镜像仓库：<https://gitee.com/HyperSynapse-Network/Phira-mp-plus>（分支/tag 自动同步）

> [!TIP]
> 第一次来？直接看[一键安装](#一键安装)。

## 简介

**Phira-mp+（PMP）** 是 [phira-mp](https://github.com/HyperSynapseNetwork/phira-mp) 的增强版多人游戏服务端，支持 WASM 插件系统。

> [!WARNING]
> 本项目使用了**AI**进行开发；根目录 `AGENTS.md` 提供项目结构、真实命令与关键不变量，供编码代理参考。

### 核心特性

- **PostgreSQL 事务权威**：权威事件在 PostgreSQL 事务内提交成功后才确认（commit-then-ack）；崩溃一致性交给 PostgreSQL；非权威审计/统计事件 best-effort 写入并计数丢弃；Touch/Judge 用户数据经 PostgreSQL 批量通道持久化
- **Actor 模型**：每房间独立 mailbox 串行化状态 + 快照缓存
- **WASM 插件系统**：WIT component 动态加载，插件可注册 HTTP/SSE、订阅事件、调 host API，运行时热加载
- **更多功能**：见[功能总览](docs/features.md)与[CLI 手册](docs/cli.md)

> [!NOTE]
> 想深入看实现？见[架构文档](docs/development/architecture.md)。

## 文档

| 分类 | 文档 |
|------|------|
| **功能总览** | [PMP 相对 Phira-mp 新增功能](docs/features.md) |
| **部署与运维** | [部署/配置/运维](docs/deployment.md) · [配置 JSON Schema](docs/operations/config-schema.json) |
| **对外 API** | [HTTP/SSE/WS · 插件 API · 能力表 · OpenUDS](docs/api.md) |
| **CLI 手册** | [CLI 命令参考](docs/cli.md)（含[基准测试](docs/cli.md#基准测试)） |
| **插件开发** | [插件开发指南](docs/plugin-dev.md)（含 WIT ABI、示例） |
| **开发** | [架构](docs/development/architecture.md) · [测试指南](docs/development/testing.md) · [CLI 错误码 (EN)](docs/development/error-codes.en.md) |

## 技术栈

| 技术 | 用途 |
|------|------|
| [Rust](https://www.rust-lang.org/) | 主开发语言（2021 Edition） |
| [Tokio](https://tokio.rs/) | 异步运行时 |
| [ratatui](https://ratatui.rs/) + [crossterm](https://github.com/crossterm-rs/crossterm) | TUI 终端界面 |
| [Clap](https://clap.rs/) | CLI 参数解析 |
| [Axum](https://github.com/tokio-rs/axum) | HTTP/SSE 服务器 |
| [wasmtime](https://wasmtime.dev/) | WASM 运行时（可选） |
| [fluent](https://projectfluent.org/) | 本地化 (i18n) |
| [reqwest](https://docs.rs/reqwest/) | HTTP 客户端 |
| [tracing](https://docs.rs/tracing/) | 日志与诊断 |
| [serde_yaml](https://docs.rs/serde_yaml/) | YAML 配置解析 |

## 一键安装

```sh
curl -fsSL https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.sh -o install.sh
sudo sh install.sh
```

下载通过 HTTPS 完成，并使用 Release 的 `SHA256SUMS` 校验每个二进制；校验失败以 `4` 退出。国内网络可直接使用 [Gitee 镜像仓库](https://gitee.com/HyperSynapse-Network/Phira-mp-plus)：GitHub 版本查询或下载失败时会自动回退到 Gitee 镜像；也可用 `PMP_BASE_URL=https://gitee.com/HyperSynapse-Network/Phira-mp-plus/releases/download` 显式指定，或用 `PMP_BASE_URL` 指向自建 HTTPS 镜像。

脚本会自动安装缺失的 `curl`、`ca-certificates` 与本机 PostgreSQL，创建 `pmp` 角色和 `phira_mp_plus` 数据库（随机密码写入 `/etc/pmpd/database_url`，`0600`）。使用外部数据库传 `--db-url`/`--db-url-file`，跳过自动依赖传 `--no-deps`。

用户级安装（无需 root，不创建 systemd，需自备 PostgreSQL）：

```sh
sh install.sh --user --db-url 'postgres://user:password@host:5432/phira_mp_plus'
```

默认安装到 `~/.local/bin`，配置/数据/日志/备份位于 `~/.config/pmpd`、`~/.local/share/pmpd`、`~/.local/state/pmpd`；脚本会把该目录幂等写入当前 shell 的 rc（`--no-modify-path` 可关闭），GitHub Actions 写入 `$GITHUB_PATH`。

### Windows（PowerShell）

Windows x86_64 使用 `install.ps1`（PowerShell 5.1+；需要可访问的 PostgreSQL；注册 Windows 服务需要管理员 PowerShell）：

```powershell
Invoke-WebRequest https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.ps1 -OutFile install.ps1
.\install.ps1 install -Version v2.1.0 -DbUrl 'postgres://pmp:password@127.0.0.1:5432/phira_mp_plus'
```

安装到 `%ProgramFiles%\pmpd\bin`（`pmpd.exe` / `pmp.exe` / `pmp-admin.exe`）与 `%ProgramData%\pmpd`（配置/数据/日志/备份）；注册自动启动的 Windows 服务 `pmpd`（`pmpd.exe --service ...`，默认 LocalSystem），把机器级 `PMP_SOCKET` 指向 `\\.\pipe\pmp-<sid>-<hash>`，并等待 `/health/live` 与 `/health/ready`。`upgrade`/`rollback`/`uninstall`/`doctor`/`version`、`-UserMode`/`-NoService`/`-DryRun`/`-ForceConfig` 等见[部署文档](docs/deployment.md#windows-安装与-windows-服务)。

发布二进制为静态 musl，x86_64 使用通用 baseline（不要求 AVX2）；支持 Linux x86_64/aarch64 与 Windows x86_64（`pmpd`/`pmp`/`pmp-admin`；OpenUDS 在 Windows 走命名管道），不支持 macOS 服务端。下载受限可设 `HTTPS_PROXY`；默认基址在 GitHub 不可达时会自动回退到 Gitee 镜像，也可用 `PMP_BASE_URL=https://mirror.example/pmp` 指向自建镜像（必须 https，配合 `--version vX.Y.Z`）。Windows 上 OpenUDS 端点与 Windows 服务模式见[部署文档](docs/deployment.md)与 [API 文档](docs/api.md)。

升级、回滚、卸载与完整选项见[部署文档](docs/deployment.md)。

## 其他部署方式

优先使用上面的一键安装。二进制、Docker Compose、源码编译与手动配置见[部署文档](docs/deployment.md)。

## 项目结构

```
Phira-mp-plus/
├── Cargo.toml / Cargo.lock          # 工作区根
├── server_config.yml                # 默认配置示例
├── install.sh                       # Linux 一键安装/升级/回滚/卸载
├── install.ps1                      # Windows 安装器（服务注册/升级/回滚/卸载/doctor）
├── versioning.json                  # 六轴版本
├── wit/phira-plugin.wit             # Plugin ABI v3（16 接口）
├── scripts/                         # check-*.py、update-readme-benchmark.py、docgen.sh、ci-monitor.sh
├── docs/                            # 部署、CLI、API、插件开发与开发文档
├── phira-mp-plus-server/
│   ├── locales/                     # Fluent（en-US/zh-CN/zh-TW）
│   ├── migrations/                  # 追加式 SQL 迁移
│   ├── tests/                       # 集成与契约测试
│   └── src/
│       ├── main.rs                  # 进程入口与生命周期
│       ├── server/                  # accept/config/init/rooms/query/state…
│       ├── room_actor/              # 每房间 mailbox、命令与 handler
│       ├── session*.rs              # 会话认证/分发/重连
│       ├── cli/                     # CLI 命令与 specs
│       ├── persistence/             # PostgreSQL 持久化、高频批写、worker、查询
│       ├── plugin*.rs / wit_host/   # WASM 插件宿主与 WIT host
│       ├── openuds/                 # 本地控制面（Unix UDS / Windows Named Pipe）
│       ├── benchmark/               # 进程内沙箱压测
│       └── db.rs / extensions.rs / ban.rs / logging.rs / l10n.rs
├── phira-mp-plus-server-api/        # 公共类型 crate
├── phira-plugin-sdk/                # 插件 SDK（wit_bindgen! 宏）
└── phira-mp/                        # 上游协议层（phira-mp-common/macros）
```

## 性能参考（CI 沙箱）

以下为 CI 沙箱 benchmark 的 ramp 负载观测，仅用于版本间趋势：虚拟会话与房间在独立沙箱内生成，不含真实网络、数据库或插件负载，**不是服务器容量承诺或 SLO**。

<!-- BENCHMARK:START -->
<!-- Generated by scripts/update-readme-benchmark.py from benchmark.json. Do not edit by hand. -->
**版本**：2.2.1 · **日期**：2026-12-20

| 指标 | 数值 |
|------|------|
| 沙箱虚拟会话（最大） | 10000 |
| 沙箱游玩房间（最大） | 5000 |
| 平均 RSS | 174.5 MiB |
| 峰值 RSS | 207.6 MiB |
| 平均 CPU | 4.5% |
| 峰值 CPU | 21.0% |
| 平均命令速率 | 41978.8 cmd/s |
| 峰值命令速率（1s 窗口） | 47949.4 cmd/s |
| 运行时长 | 1m0s |

**Runner 环境**：Linux Ubuntu 26.04.1 LTS · 4 vCPU · : Intel(R) Xeon(R) 6975P-C · 15.33 GiB RAM · kernel Linux 7.0.0-1021-aws · 1.96.0 (x86_64-linux)

> CI 沙箱 ramp 负载观测（进程内虚拟会话/房间）：会话与房间数为沙箱配额内的最大值，不是服务器容量承诺或 SLO。
<!-- BENCHMARK:END -->

## 终端兼容性

`pmpd` 是无控制台的守护进程（headless），OpenUDS 是唯一本地控制面；管理 TUI/CLI 由独立客户端 `pmp` 提供（经 OpenUDS 连接）。`pmp attach` 默认是只读 viewer（观众模式），`--write` 才允许命令输入；`Ctrl-P` 命令面板与 `Tab` 补全来自 daemon 控制台命令目录（经 OpenUDS `commands` RPC），`PgUp/PgDn` 滚动、`Ctrl-B d` detach；attach 先回放当前快照与 daemon 日志环最近 200 条，再跟随实时日志/事件。`--plain`/非 TTY 自动降级为行式；`pmp` 启动时检测 stdin/stdout、`TERM`、`STY` 与 `TMUX`：GNU Screen、Linux console、`ansi`/`cons25` 等环境使用保守布局（修正 Ctrl+H Backspace），项目遵循 `NO_COLOR`。多客户端可同时 attach（受 `openuds.max_connections` 限制）；一个客户端断开或崩溃不影响 `pmpd` 与其他客户端。另含 `status`/`events`/`exec`/`capabilities` 子命令（`capabilities` 经 OpenUDS `capabilities` RPC 查询 daemon 宿主能力目录）。

`http_port` 默认 `12347`（PMP 的 HTTP/SSE/WebSocket 端口）。

## 许可证

Phira-mp+ 整体采用 **Apache License, Version 2.0** — 详见 [LICENSE](LICENSE)。

协议层（`phira-mp-common`、`phira-mp-macros`）基于 [phira-mp](https://github.com/TeamFlos/phira-mp) 衍生，同样为 Apache-2.0。

完整的版权归属和第三方依赖许可证声明见 [THIRDPARTY_LICENSES](THIRDPARTY_LICENSES)。

## 贡献指南

欢迎通过 Issues 或 PR 反馈问题、参与改进。

## 致谢

感谢 [TeamFlos](https://github.com/TeamFlos) 开发和维护 Phira、phira-mp 项目，以及 [tphira-mp](https://github.com/Pimeng/tphira-mp) 与 [jphira-mp](https://github.com/lRENyaaa/jphira-mp) 提供的实现思路，还有所有支持本项目的用户。版权归属与第三方依赖许可证见 [THIRDPARTY_LICENSES](THIRDPARTY_LICENSES)。



![:name](https://count.getloli.com/@:phira-mp-plus-md)
