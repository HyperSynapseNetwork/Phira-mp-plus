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
[![wasmtime](https://img.shields.io/badge/wasmtime-WASM%20插件-2E3B4E.svg?logo=wasmtime&logoColor=white)](https://wasmtime.dev/)
[![WIT](https://img.shields.io/badge/插件%20ABI-WIT%20component-7f52ff.svg)](https://component-model.bytecodealliance.org/)
[![Gitee](https://img.shields.io/badge/Gitee-镜像仓库-c71d23.svg?logo=gitee&logoColor=white)](https://gitee.com/HyperSynapse-Network/Phira-mp-plus)

</div>

> GitHub 主仓库：<https://github.com/HyperSynapseNetwork/Phira-mp-plus> · Gitee 镜像仓库：<https://gitee.com/HyperSynapse-Network/Phira-mp-plus>（分支/tag 自动同步）

> [!TIP]
> 第一次来？直接看[一键安装](#一键安装)（默认使用内嵌 PostgreSQL，无需建库/建角色）；想手动部署（含外部 PostgreSQL）看[其他部署方式](#其他部署方式)与[部署文档](docs/deployment.md)；想先了解文档全貌看[文档地图](docs/README.md)。

## 简介

**Phira-mp+（PMP）** 是 [phira-mp](https://github.com/HyperSynapseNetwork/phira-mp) 的增强版多人游戏服务端，支持 WASM 插件系统。

> [!WARNING]
> 本项目使用了**AI**进行开发；根目录 `AGENTS.md` 提供项目结构、真实命令与关键不变量，供编码代理参考。

### 核心特性

- **PostgreSQL 事务权威**：权威事件在 PostgreSQL 事务内提交成功后才确认（commit-then-ack）；崩溃一致性交给 PostgreSQL；非权威审计/统计事件 best-effort 写入并计数丢弃；Touch/Judge 用户数据经 PostgreSQL 批量通道持久化
- **内嵌 PostgreSQL（默认）**：未配置外部数据库时，`pmpd` 通过系统 PostgreSQL 服务端二进制（`initdb`/`pg_ctl`/`createdb`）自动管理仅监听 `127.0.0.1` 的本地集群（默认 `data/postgres`，需非 root 运行）；显式 `database_url`/`PM_DATABASE_URL` 仍优先并兼容既有外部 PostgreSQL 部署
- **Actor 模型**：每房间独立 mailbox 串行化状态 + 快照缓存
- **WASM 插件系统**：WIT component 动态加载（插件 ABI v3：16 接口 / 72 宿主函数），插件可注册 HTTP/SSE、订阅事件、调用 host API，支持运行时热加载
- **更多能力**：见[功能总览](docs/features.md)（赛事模式、OpenUDS 本地控制面、多语言与自动更新等）

> [!NOTE]
> 想深入看实现？见[架构文档](docs/development/architecture.md)。

## 文档

完整索引、按角色阅读路径与文档维护约定见 **[docs/README.md](docs/README.md)**。常用入口：

| 我想… | 从这里开始 |
|------|------|
| 安装、升级、回滚、备份恢复、排障 | [部署与运维](docs/deployment.md) · [配置参考](docs/reference/config.md) · [排障](docs/operations/troubleshooting.md) · [配置 Schema](docs/operations/config-schema.json) |
| 了解功能与相对官方 phira-mp 的差异 | [功能总览](docs/features.md) |
| 写插件 / 查插件 API 与能力 | [插件开发指南](docs/plugin-dev.md) · [对外 API 与能力表](docs/api.md) · [逐接口参考](docs/reference/plugin-api.md) |
| 集成 HTTP/SSE/WS、OpenUDS 或外部工具 | [对外 API](docs/api.md) · [HTTP/SSE/WS](docs/reference/http-api.md) · [OpenUDS](docs/reference/openuds.md) · [CLI 手册](docs/cli.md) |
| 读懂实现、参与开发 | [架构](docs/development/architecture.md) · [测试指南](docs/development/testing.md) · [贡献指南](CONTRIBUTING.md) · [文档贡献](docs/development/docs-contributing.md) · [AGENTS.md](AGENTS.md) |
| 版本、安全、隐私与变更 | [版本策略](docs/versioning.md) · [SECURITY](SECURITY.md) · [隐私政策](docs/privacy-policy.md) · [更新日志](CHANGELOG.md) |

终端兼容性与 TUI 用法见 [CLI 手册](docs/cli.md)；欢迎语、限流、保留策略等配置见[配置参考](docs/reference/config.md)。

## 一键安装

```sh
curl -fsSL https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/install.sh -o install.sh
sudo sh install.sh
```

脚本通过 HTTPS 下载发布二进制并用 `SHA256SUMS` 校验（缺失或不匹配退出 `4`），自动安装缺失的 `curl`、`ca-certificates` 与 PostgreSQL 服务端包，并注册 systemd 服务。默认使用内嵌 PostgreSQL：探测 `initdb`/`pg_ctl`/`createdb`/`postgres` 并写入内嵌配置，**不启动系统 PostgreSQL 服务、不创建系统角色/数据库、不写 `/etc/pmpd/database_url`**。国内网络在 GitHub 版本查询/下载失败时会自动回退 [Gitee 镜像](https://gitee.com/HyperSynapse-Network/Phira-mp-plus)，也可用 `PMP_BASE_URL` 指向自建 HTTPS 镜像。

Linux 默认系统安装已由 systemd 启动 `pmpd`，不会修改 `PATH`。用 `systemctl status pmpd` 查看服务，不要再启动一个 `pmpd`；连接管理终端请用 `sudo -u pmp /opt/pmpd/pmp --socket /run/pmp/pmp.sock attach`。自定义目录、`--user` 与无 systemd 场景见[安装完成后](docs/deployment.md#安装完成后)。

- **默认数据库**：`pmpd` 本身默认使用内嵌 PostgreSQL（未配置外部 `database_url`/`PM_DATABASE_URL` 时自动管理本机集群）；手动部署或 `pmpd --init-config` 生成的默认模板即内嵌 PG（需非 root + 系统 PostgreSQL 服务端二进制）。外部 PostgreSQL 为可选/大服方案：设置 `database_url`/`PM_DATABASE_URL` 即优先使用，或 `pmpd --init-config --external` 生成外部模板。
- **一键安装脚本**：默认使用内嵌 PostgreSQL（安装 PostgreSQL 服务端包并写入 `embedded_postgres` 配置；systemd unit 不依赖 `postgresql.service`）。显式传 `--db-url`/`--db-url-file`（或环境变量、已有配置/`database_url` 文件中的外部 URL）时走外部 PostgreSQL，配置保留 `database_url` 且 unit 保留 `postgresql.service` 依赖；升级对已有外部配置保持外部模式、对内嵌配置保持内嵌模式。Linux 安装器与内嵌模式的手动步骤见[部署文档](docs/deployment.md)。
- 外部数据库：传 `--db-url` / `--db-url-file`；跳过自动依赖：`--no-deps`（仍须显式传 `--db-url`/`--db-url-file`）；用户级安装（无需 root、不创建 systemd、不自动安装依赖；默认内嵌需本机已有 PostgreSQL 服务端二进制，否则退出 5 并提示自备外部 URL）：`sh install.sh --user` 或 `sh install.sh --user --db-url 'postgres://user:password@host:5432/phira_mp_plus'`。
- 升级、回滚、卸载、`doctor`、离线校验与完整选项见[部署文档](docs/deployment.md)；Windows 使用 `install.ps1`（当前仍要求外部 `-DbUrl`，默认内嵌为后续独立 PR），见[部署文档](docs/deployment.md)的 Windows 安装与服务一节。

## 其他部署方式

优先使用上面的一键安装（或按下方内嵌模式手动部署）。二进制、Docker Compose（经 `PM_DATABASE_URL` 走外部 PostgreSQL，见部署文档）、源码编译与手动配置见[部署文档](docs/deployment.md)。

手动内嵌模式（默认推荐，需非 root 与系统 PostgreSQL 服务端二进制；以下假设已获取发布二进制 `pmpd-linux-musl`）：

```sh
./pmpd-linux-musl --init-config server_config.yml     # 默认生成内嵌 PostgreSQL 模板
./pmpd-linux-musl --check-config --config server_config.yml
./pmpd-linux-musl --config server_config.yml
```

外部 PostgreSQL（可选/大服方案）：设置 `database_url`（或 `PM_DATABASE_URL`）即可；也可用 `pmpd --init-config server_config.yml --external` 生成带占位连接串的外部模板。

## 性能参考（CI 沙箱）

以下为 CI 沙箱 benchmark 的 ramp 负载观测，仅用于版本间趋势：虚拟会话与房间在独立沙箱内生成，不含真实网络、数据库或插件负载，**不是服务器容量承诺或 SLO**。用法与边界见 [CLI 手册](docs/cli.md)的基准测试一节。

<!-- BENCHMARK:START -->
<!-- Generated by scripts/update-readme-benchmark.py from benchmark.json. Do not edit by hand. -->
**版本**：2.2.2 · **日期**：2026-12-22

| 指标 | 数值 |
|------|------|
| 沙箱虚拟会话（最大） | 10000 |
| 沙箱游玩房间（最大） | 5000 |
| 平均 RSS | 174.5 MiB |
| 峰值 RSS | 207.1 MiB |
| 平均 CPU | 4.0% |
| 峰值 CPU | 18.9% |
| 平均命令速率 | 42330.6 cmd/s |
| 峰值命令速率（1s 窗口） | 48129.5 cmd/s |
| 运行时长 | 1m0s |

**Runner 环境**：Linux Ubuntu 26.04.1 LTS · 4 vCPU · : AMD EPYC 9V45 96-Core Processor · 15.61 GiB RAM · kernel Linux 7.0.0-1024-azure · 1.96.0 (x86_64-linux)

> CI 沙箱 ramp 负载观测（进程内虚拟会话/房间）：会话与房间数为沙箱配额内的最大值，不是服务器容量承诺或 SLO。
<!-- BENCHMARK:END -->

## 许可证

Phira-mp+ 整体采用 **Apache License, Version 2.0** — 详见 [LICENSE](LICENSE)。

协议层（`phira-mp-common`、`phira-mp-macros`）基于 [phira-mp](https://github.com/TeamFlos/phira-mp) 衍生，同样为 Apache-2.0。

完整的版权归属和第三方依赖许可证声明见 [THIRDPARTY_LICENSES](THIRDPARTY_LICENSES)。

## 贡献

欢迎通过 Issues 或 PR 反馈问题、参与改进；提交前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)、[文档贡献指南](docs/development/docs-contributing.md) 与[文档地图](docs/README.md)，安全漏洞请按 [SECURITY.md](SECURITY.md) 私下报告。

## 致谢

感谢 [TeamFlos](https://github.com/TeamFlos) 开发和维护 Phira、phira-mp 项目，以及 [tphira-mp](https://github.com/Pimeng/tphira-mp) 与 [jphira-mp](https://github.com/lRENyaaa/jphira-mp) 提供的实现思路，还有所有支持本项目的用户。版权归属与第三方依赖许可证见 [THIRDPARTY_LICENSES](THIRDPARTY_LICENSES)。

![:name](https://count.getloli.com/@:phira-mp-plus-md)
