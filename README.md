<div align="center">

# Phira-mp+

<img src="docs/logo/phira-mp-banner.svg" width="60%" alt="Phira-mp+ banner" />

**Phira-mp+（PMP）** — 基于 [phira-mp](https://github.com/HyperSynapseNetwork/phira-mp) 的 Phira 多人游戏服务端 · Rust / WASM 插件 / WAL / Actor 模型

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

</div>

> [!TIP]
> 第一次来？直接看[快速开始](#快速开始)。

## 简介

**Phira-mp+（PMP）** 是 [phira-mp](https://github.com/HyperSynapseNetwork/phira-mp) 的增强版多人游戏服务端，支持 WASM 插件系统。

> [!WARNING]
> 本项目使用了**AI**进行开发

### 核心特性

- **WAL 先行**：权威事件先写 WAL 再回包；崩溃后重放未确认事件，未写入 WAL 的内存队列事件仍可能丢失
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

升级、回滚、卸载与完整选项见[部署文档](docs/deployment.md)。

## 快速开始

### 下载发行版（推荐）

从 [Releases](https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases) 下载对应平台的二进制：
- Linux（静态 musl）：`phira-mp-plus-server-linux-musl` / `-arm64-musl`
- Windows：`phira-mp-plus-server-windows-x86_64`

> [!NOTE]
> **平台说明**：Windows 版本**不编译、不支持 OpenUDS**（Unix Domain Socket 是 Unix 特性，模块已 `#[cfg(unix)]` 排除）；其余功能与 Linux 版一致。

**环境配置：**

```bash
# 1. 安装 PostgreSQL（Ubuntu/Debian）
sudo apt update && sudo apt install -y postgresql
sudo systemctl start postgresql

# 2. 配置数据库（database_url 必填，不能留空）
sudo -u postgres psql -c "ALTER USER postgres PASSWORD 'your_password';"
sudo -u postgres createdb phira_mp_plus

# 3. 下载 phira-mp-plus-server-linux-musl 并赋予执行权限
chmod +x phira-mp-plus-server-linux-musl

# 4. 启动（默认配置 + PM_DATABASE_URL 指定数据库即可）
PM_DATABASE_URL="postgres://postgres:your_password@localhost:5432/phira_mp_plus" ./phira-mp-plus-server-linux-musl
# （如需自定义其它配置，可用 --config 指定 server_config.yml）
```

> [!IMPORTANT]
> `database_url` **必填**（留空会启动失败）：PMP 需要 PostgreSQL 连接。
> 数据库需先创建（`createdb`），PMP 启动后自动 sqlx 迁移建表。
> 以非 postgres 用户运行时，`localhost` 走密码认证，需先设置 postgres 密码（`ALTER USER`）。

### Docker 部署（推荐）

需要 Docker 和 Docker Compose：

```bash
# 克隆仓库
git clone https://github.com/HyperSynapseNetwork/Phira-mp-plus.git
cd Phira-mp-plus

# Docker Compose 会自动配置 database_url，默认配置即可
# 一键启动（PostgreSQL + PMP）
docker compose up -d

# 查看日志
docker compose logs -f phira-mp-plus

# 停止
docker compose down
```

Docker Compose 会自动创建 PostgreSQL 容器并初始化数据库。配置文件通过 `server_config.yml` 挂载，数据持久化在 Docker volumes 中。

### 手动部署（从源码编译）

**1. 安装依赖**

```bash
# 安装 Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup update stable

# 安装 PostgreSQL（Ubuntu/Debian）
sudo apt update && sudo apt install -y postgresql
sudo systemctl start postgresql

# 对于二进制部署，安装 musl 目标并构建（可选）
rustup target add x86_64-unknown-linux-musl
sudo apt install -y musl-tools
```

**2. 构建**

```bash
git clone https://github.com/HyperSynapseNetwork/Phira-mp-plus.git
cd Phira-mp-plus
cargo build --release --target x86_64-unknown-linux-musl
```

**3. 配置**

创建 `server_config.yml`：

```yaml
port: 12346
http_port: 12347
monitors:
  - 12345
  - 67890
phira_api_endpoint: "https://phira.5wyxi.com"
plugins_dir: plugins
connection_rate_limit: 60
connection_rate_window: 10
table_retention:
  mp_events: { days: 30 }
server_name: "My Phira Server"
chat_enabled: true
cli_enabled: true
```

**4. 启动**

```bash
# database_url 必填；未设置或为空串会启动失败
# 需要预先创建数据库（PMP 不会自动建库）
./target/x86_64-unknown-linux-musl/release/phira-mp-plus-server

# 指定自定义配置启动
./target/x86_64-unknown-linux-musl/release/phira-mp-plus-server --config my_config.yml

# 指定数据库连接串（覆盖配置文件）
PM_DATABASE_URL="postgres://user:pass@host:5432/phira_mp_plus" ./phira-mp-plus-server
```

> [!NOTE]
> **PostgreSQL 设置**：请先创建 `phira_mp_plus` 数据库；PMP 启动后只执行迁移建表。
>
> ```bash
> sudo -u postgres psql -c "CREATE DATABASE phira_mp_plus;"
> ```

配置加载规则：默认读取 `server_config.yml`，也可通过 `--config <FILE>` 指定；配置文件缺失时使用内置默认值，存在但格式或取值无效时拒绝启动，未知字段会被忽略。只有用户显式提供的命令行参数才覆盖 YAML，避免 CLI 默认值意外覆盖配置文件。完整说明见 [docs/deployment.md](docs/deployment.md)。

### 命令行参数

```
phira-mp-plus-server [OPTIONS]

  -p, --port <PORT>          覆盖 TCP 监听端口（内置默认 12346）
  -d, --plugins-dir <DIR>    覆盖插件目录（内置默认 "plugins"）
  -e, --ext-file <FILE>      覆盖扩展数据文件（内置默认 "data/extensions.json"）
  -l, --log-file <NAME>      日志文件基础名称 [默认: "phira-mp-plus"]
  -m, --monitor <IDS>...     覆盖允许旁观的用户 ID
      --http-port <PORT>     覆盖 HTTP/SSE 端口（内置默认 12347）
      --forwarded-http-port <PORT>  可信 X-Forwarded-For 兼容监听端口（内置默认 0）
      --no-cli               禁用交互式管理控制台
  -c, --config <FILE>        YAML 配置文件路径 [默认: "server_config.yml"]
  -h, --help                 显示帮助
  -V, --version              显示版本
```

更多配置项见 [docs/deployment.md](docs/deployment.md)。

## 项目结构

```
Phira-mp-plus/
├── Cargo.toml / Cargo.lock          # 工作区根
├── server_config.yml                # 默认配置示例
├── install.sh                       # 一键安装/升级/回滚/卸载
├── versioning.json                  # 六轴版本
├── wit/phira-plugin.wit             # Plugin ABI v3（16 接口）
├── scripts/                         # check-*.py、docgen.sh、ci-monitor.sh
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
│       ├── persistence/             # WAL、高频写入、worker、查询
│       ├── plugin*.rs / wit_host/   # WASM 插件宿主与 WIT host
│       ├── openuds/                 # Unix Domain Socket 管理 API（仅 Unix）
│       ├── benchmark/               # 进程内沙箱压测
│       └── db.rs / extensions.rs / ban.rs / logging.rs / l10n.rs
├── phira-mp-plus-server-api/        # 公共类型 crate
├── phira-plugin-sdk/                # 插件 SDK（wit_bindgen! 宏）
└── phira-mp/                        # 上游协议层（phira-mp-common/macros）
```

## 终端兼容性

启动时会检测 stdin/stdout、`TERM`、`STY` 与 `TMUX`。GNU Screen、Linux console、`ansi`/`cons25` 等环境使用保守 TUI：禁用备用屏幕、鼠标捕获和 Bracketed Paste，并修正 Ctrl+H Backspace；如果 TUI 初始化失败，会自动降级到逐行兼容控制台。tmux、xterm、WezTerm、iTerm、Kitty 等普通终端继续使用完整 TUI。项目遵循 `NO_COLOR`，逐行输出会再次过滤残留控制序列；非交互环境同样使用逐行控制台。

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
