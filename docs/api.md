# Phira-mp+ 对外 API

本文档汇总 PMP 对外暴露的接口，并作为各参考页的总览入口：

- **HTTP / SSE / WebSocket** — 内部 HTTP/SSE/WS 端口（默认 12347）；参考 [HTTP / SSE / WebSocket API 参考](reference/http-api.md)
- **插件 API** — WASM 插件的 WIT host API 参考（对应 `wit/phira-plugin.wit`）；接口概览与能力表见下文，逐接口参考见 [插件 API 参考](reference/plugin-api.md)
- **Capability 映射表** — 插件能力声明与 WIT 方法的映射（单一源 `phira-mp-plus-server/src/capabilities/mod.rs`，`scripts/check-docs.py` 做 drift 校验）
- **OpenUDS** — 本地控制 API（Unix Domain Socket / Windows Named Pipe）；参考 [OpenUDS 本地控制 API 参考](reference/openuds.md)

---

## 一、HTTP / SSE / WebSocket

> 这些端点只供可信反向代理或受控运维网络使用；生产部署不得直接把该端口开放给不可信客户端。

HTTP API 由 `plugin_http` 提供：SSE 事件流（`GET /api/events`）、WebSocket（`GET /api/ws`）、插件 SSE 端点与动态路由、健康探针（`/health/live`、`/health/ready`）、可观测端点（`/api/version`、仅 loopback 可用的 `/metrics`）以及插件状态查询补充。

端点细节、就绪条件、插件路由与 SSE 行为、错误状态码映射见 [HTTP / SSE / WebSocket API 参考](reference/http-api.md)；接口以源码为准。

---

## 二、插件 API

> 本节是手写概览，WIT 共定义 16 个接口；方法数以 `wit/phira-plugin.wit` 为准。

### 接口概览

| 接口 | 方法数 | 描述 |
|---|---|---|
| phira-types | 0 | 核心数据类型 |
| phira-host | 6 | 核心主机 API |
| phira-events | 0 | 事件类型定义 |
| phira-query | 8 | 用户/房间数据查询 |
| phira-room-mgmt | 10 | 房间管理操作 |
| phira-user-mgmt | 5 | 用户管理与封禁 |
| phira-messaging | 3 | 消息发送与广播 |
| phira-persistence | 6 | 持久化数据查询 |
| phira-admin | 5 | 管理员 ID 配置 |
| phira-config | 5 | 插件配置管理 |
| phira-crypto | 4 | 密码学操作 |
| phira-timer | 2 | 非实时定时器 |
| phira-tcp | 7 | TCP 网络连接 |
| phira-room-state | 4 | 结构化房间状态查询 |
| phira-handler | 4 | 动态 handler 注册 |
| phira-runtime | 8 | 运行时诊断（3 个方法 + 5 个插件导出） |

### 接口参考

逐接口的方法签名、参数、返回值与所需 Capability 见 [插件 API 参考](reference/plugin-api.md)；该页从本页拆分而来，为手写参考，WIT 文件 `wit/phira-plugin.wit` 为权威。

接口概览与下文 Capability 映射表保留在本页，供插件能力声明与快速查阅；本页不重复逐接口明细。

---

## 三、Capability 映射表

> 每项 Capability 对应一组 WIT 方法，主机根据插件的 manifest 授予。

| Capability | 覆盖方法 | 默认可用 |
|---|---|---|
| `state.read` | phira-query.`get-user`, phira-query.`get-room`, phira-query.`list-rooms`, phira-query.`list-online-users`, phira-query.`is-user-online`, phira-persistence.`query-events`, phira-persistence.`query-room-snapshots`, phira-persistence.`query-touches`, phira-persistence.`query-judges`, phira-persistence.`get-playtime`, phira-persistence.`top-playtime`, phira-runtime.`status`, phira-runtime.`events`, phira-runtime.`commands` | ✅ |
| `send` | phira-host.`send-chat`, phira-messaging.`send-to-user`, phira-messaging.`send-to-room`, phira-messaging.`send-to-all` | ✅ |
| `ext` | phira-query.`get-user-extra`, phira-query.`set-user-extra`, phira-query.`get-room-extra` | ✅ |
| `config` | phira-config.`get-config`, phira-config.`set-config`, phira-config.`list-config`, phira-config.`reload-config`, phira-config.`poll-config-changes` | ✅ |
| `file.read` | （无） | ❌ 需 manifest |
| `file.write` | （无） | ❌ 需 manifest |
| `plugin.call` | （无） | ❌ 需 manifest |
| `plugin.register` | （无） | ❌ 需 manifest |
| `http` | phira-host.`http-request` | ❌ 需 manifest |
| `room.manage` | phira-room-mgmt.`create-empty-room`, phira-room-mgmt.`kick-from-room`, phira-room-mgmt.`transfer-host`, phira-room-mgmt.`set-host`, phira-room-mgmt.`set-room-lock`, phira-room-mgmt.`set-room-hidden`, phira-room-mgmt.`set-room-tournament`, phira-room-mgmt.`set-room-live`, phira-room-mgmt.`close-room`, phira-room-mgmt.`set-room-phira-api-endpoint` | ❌ 需 manifest |
| `admin` | phira-user-mgmt.`kick-user`, phira-user-mgmt.`ban-user`, phira-user-mgmt.`unban-user`, phira-user-mgmt.`get-ban-list`, phira-user-mgmt.`is-banned`, phira-admin.`list-admin-ids`, phira-admin.`is-admin`, phira-admin.`add-admin-id`, phira-admin.`remove-admin-id`, phira-admin.`set-admin-ids` | ❌ 需 manifest |
| `crypto` | phira-crypto.`sign`, phira-crypto.`verify`, phira-crypto.`sha256` | ❌ 需 manifest |
| `timer` | phira-timer.`set-timer`, phira-timer.`clear-timer` | ✅ |
| `tcp` | phira-tcp.`connect`, phira-tcp.`listen`, phira-tcp.`send`, phira-tcp.`accept`, phira-tcp.`recv`, phira-tcp.`close`, phira-tcp.`peer-addr` | ❌ 需 manifest |
| `room-state` | phira-room-state.`get-room-state`, phira-room-state.`get-room-players`, phira-room-state.`get-player-status`, phira-room-state.`list-rooms` | ✅ |
| `handler` | phira-handler.`register-handler`, phira-handler.`unregister-handler`, phira-handler.`list-handlers`, phira-handler.`request-capability` | ❌ 需 manifest |

---

## 四、OpenUDS（本地控制 API：Unix Domain Socket / Windows Named Pipe）

> 版本: 0.1 | Unix（UDS）与 Windows（Named Pipe） | 帧协议与命令集跨平台一致

OpenUDS 是 PMP 唯一的本地控制面 RPC，供 `pmp` 客户端与外部工具（PPB、Web 后端、运维脚本等）调用；默认启用。

- **传输**：Unix 为 Unix domain socket（目录 `0700`、socket `0600`、`SO_PEERCRED` 同 UID 校验）；Windows 为命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`（默认 ACL + `PIPE_REJECT_REMOTE_CLIENTS` + 客户端进程 token 校验）；帧格式为长度前缀（u32 LE）+ JSON，单帧上限 16 MiB。
- **认证**：`auth_token` 非空时为 Token 模式，否则为直接模式（依赖本地传输信任）。
- **方法**：涵盖房间管理、玩家管理、服务器管理、广播、插件、运行时诊断、只读目录查询（`capabilities`/`commands`/`confirmation.list`）、宿主确认应答（`confirmation.respond`）、事件订阅与高频数据流；`commands` 每项在 `name`/`group`/`description`/`usage`/`audience` 外返回 additive 的 `dangerous: bool`（`exit`/`room close`/`kick`/`ban`/`broadcast all|room`/`update apply|force|schedule`/`plugin remove|update|rollback` 等为 `true`，供 `pmp` TUI 写模式确认，旧消费者忽略即可）；`confirmation.*` 仅对已认证宿主会话开放、不进入插件 capabilities/WIT；完整命令表、错误码与配置以参考页和源码为准。

完整传输协议、认证、命令表、错误码、跨层命名对照、事件与订阅模型、实现模块与配置见 [OpenUDS 本地控制 API 参考](reference/openuds.md)；完整/最新方法集合以源码为准。
