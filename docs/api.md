# Phira-mp+ 对外 API

本文档汇总 PMP 对外暴露的接口：

- **HTTP / SSE / WebSocket** — 内部 HTTP/SSE/WS 端口（默认 12347）
- **插件 API** — WASM 插件的 WIT host API 参考（对应 `wit/phira-plugin.wit`）
- **Capability 映射表** — 插件能力声明与 WIT 方法的映射（单一源 `phira-mp-plus-server/src/capabilities/mod.rs`，`scripts/check-docs.py` 做 drift 校验）
- **OpenUDS** — 本地控制 API（Unix Domain Socket / Windows Named Pipe）

---

## 一、HTTP / SSE / WebSocket

> 这些端点只供可信反向代理或受控运维网络使用；生产部署不得直接把该端口开放给不可信客户端。

HTTP API 由 `plugin_http` 提供。

### SSE 事件流

#### `GET /api/events`

SSE（Server-Sent Events）实时事件流。连接后推送 `ready` 事件，随后转发所有广播事件。心跳每 15 秒。

### WebSocket

#### `GET /api/ws`

WebSocket 实时事件流。与 SSE 相同的事件内容，通过二进制 WebSocket 连接传输。

### 插件 SSE 端点

插件通过 `sse.register_stream` 注册 SSE 事件流后，宿主自动创建对应路由。
连接后推送 `ready` 事件，事件通过对应插件的 `on_api("sse:translate", ...)` 翻译后推送。
插件返回 `null` 的事件会被跳过。`event_types` 为空时接收全部事件，否则宿主会先按事件类型过滤。内置房间事件名为 `create_room`、`update_room`、`join_room`、`leave_room`、`start_round`。插件启用或重载后新增的 SSE 端点即时生效。心跳每 15 秒。

插件被卸载（从插件注册表移除）时，其注册的 SSE 端点会一并注销，之后的请求返回 404。

历史兼容示例（非通用契约）：HSNPhira 插件注册了 `/api/rooms/listen`。

### 插件路由

WASM 插件可在运行时通过 `http.register_route` 动态注册路由。路径缺少前导 `/` 时自动补全；可选的 `method` 字段把路由限定为单个 HTTP 方法（如 `"GET"`、`"POST"`），省略时匹配所有方法。同一路径可按方法注册多个处理器，方法限定路由优先于未限定路由；重复注册同一 `(路径, 方法)` 会替换旧处理器。插件重载后无需重启 HTTP 服务。插件被卸载时，其注册的所有 HTTP 路由会一并注销，之后的请求返回 404。插件注册的路由通过 `/{*path}` 通配符派发。

### 健康探针与可观测端点

- **`GET /health/live`**：存活探针；不访问 PostgreSQL 或持久化 worker，进程存活即返回 200。
- **`GET /health/ready`**：就绪探针；以下任一条件不满足返回 503：supervisor degraded、正在优雅停机、持久化 worker 降级或已关闭、PostgreSQL 探针失败（探针结果缓存 1s）。就绪返回 `{"status":"ready"}`，否则返回 `{"status":"not ready","issues":[...]}`。
- **`GET /api/version`**：六轴版本信息（JSON，对应 `versioning.json`），无需鉴权。
- **`GET /metrics`**：Prometheus 文本格式（`pmp_users_online`、`pmp_rooms_active`、`pmp_sessions_active`、`pmp_shutting_down`）；**仅当 `http_bind_address` 为 loopback（`127.0.0.1` / `::1` / `localhost`）时可用**，绑定对外地址（如 `0.0.0.0`）时返回 404，避免内部指标被意外公开。

---

## 插件状态查询补充

通过 `api-call`（Rust 绑定名 `api_call`）可调用以下认证统计方法（需要 `state.read`）：

| 方法 | 返回 |
|---|---|
| `auth.unique_visitor_count` | 唯一访客数（`mp_users` 行数，整数） |
| `auth.total_visit_count` | 总访问人次（`mp_user_visits` 行数，整数） |

插件 HTTP 路由返回错误时，可返回对象 `{"http_status": 4xx|5xx, "error": "..."}`；
宿主会把 `http_status` 映射为真实 HTTP 状态码，其余 JSON 仍按 200 返回。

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

### phira-types

Core data types shared between host and guest.

本接口仅定义类型，不包含可调用方法。

#### record `touch-event-point`

#### record `judge-event-item`

#### record `plugin-info`

#### record `http-response`

#### record `game-end-record`

#### variant `json-value`

#### variant `api-result`

---
### phira-host

Host functions available to WASM plugins.

#### `log`

Log a message from the plugin.

**参数**:
- `level`: `string`
- `message`: `string`

**返回值**: `（无）`

**所需 Capability**: （无 — 公开 API）

#### `generate-uuid`

Generate a UUID v4 string.

**参数**:
（无）

**返回值**: `string`

**所需 Capability**: （无 — 公开 API）

#### `current-time-ms`

Get current timestamp in milliseconds.

**参数**:
（无）

**返回值**: `u64`

**所需 Capability**: （无 — 公开 API）

#### `api-call`

Call a server API method. Matches the host's ServerStateQuery interface.

**参数**:
- `method`: `string`
- `args`: `list<json-value>`

**返回值**: `api-result`

**所需 Capability**: （无 — 公开 API）

#### `send-chat`

Send a chat message as system (user-id 0) or as a specific user.

**参数**:
- `user-id`: `u32`
- `message`: `string`

**返回值**: `（无）`

**所需 Capability**: `send`

#### `http-request`

Make an outbound HTTP request (sandboxed by WasmRuntimeConfig).

**参数**:
- `url`: `string`
- `method`: `string`
- `headers`: `list<tuple<string, string>>`
- `body`: `list<u8>`

**返回值**: `result<http-response, string>`

**所需 Capability**: `http`

---
### phira-events

Events the host sends to plugins.

本接口仅定义类型，不包含可调用方法。

#### record `user-connect-info`

#### record `user-disconnect-info`

#### record `room-user-event`

#### record `room-modify-info`

#### record `game-end-info`

#### record `player-touches-info`

#### record `player-judges-info`

#### record `round-complete-info`

#### record `room-join-info`

#### variant `plugin-event`

---
### phira-query

User and room data query APIs available to plugins.

#### `get-user`

Get user basic info (id, name, language, monitor status).

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `get-user-extra`

Get user's extra extension data by key.

**参数**:
- `user-id`: `u32`
- `key`: `string`

**返回值**: `api-result`

**所需 Capability**: `ext`

#### `set-user-extra`

Set user's extra extension data.

**参数**:
- `user-id`: `u32`
- `key`: `string`
- `value`: `string`

**返回值**: `api-result`

**所需 Capability**: `ext`

#### `get-room`

Get room basic info (id, host, players, state, endpoint).

**参数**:
- `room-id`: `string`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `get-room-extra`

Get room's extra extension data by key.

**参数**:
- `room-id`: `string`
- `key`: `string`

**返回值**: `api-result`

**所需 Capability**: `ext`

#### `list-rooms`

List all active room IDs.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `list-online-users`

List online user IDs.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `is-user-online`

Check if a user is currently online.

**参数**:
- `user-id`: `u32`

**返回值**: `bool`

**所需 Capability**: `state.read`

---
### phira-room-mgmt

Room management operations.

#### `create-empty-room`

Create an empty persistent room with optional endpoint override.

**参数**:
- `room-id`: `string`
- `endpoint`: `option<string>`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `kick-from-room`

Kick a user from a room.

**参数**:
- `room-id`: `string`
- `target-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `transfer-host`

Transfer host to another user in the room.

**参数**:
- `room-id`: `string`
- `target-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `set-host`

Set room host (none = system ? host).

**参数**:
- `room-id`: `string`
- `target-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `set-room-lock`

Lock or unlock a room.

**参数**:
- `room-id`: `string`
- `locked`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `set-room-hidden`

Hide or unhide a room (hidden rooms excluded from Web API).

**参数**:
- `room-id`: `string`
- `hidden`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `set-room-tournament`

Enable or disable tournament mode for a room.

**参数**:
- `room-id`: `string`
- `tournament`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `set-room-live`

Set the room live flag.

**参数**:
- `room-id`: `string`
- `live`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `close-room`

Close / disband a room.

**参数**:
- `room-id`: `string`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

#### `set-room-phira-api-endpoint`

Set room-level phira_api_endpoint override.

**参数**:
- `room-id`: `string`
- `endpoint`: `option<string>`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

---
### phira-user-mgmt

User management and moderation.

#### `kick-user`

Kick a user from the server.

**参数**:
- `user-id`: `u32`
- `reason`: `string`

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `ban-user`

Ban a user.

**参数**:
- `user-id`: `u32`
- `reason`: `string`

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `unban-user`

Unban a user.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `get-ban-list`

List banned users.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `is-banned`

Check if a user is banned.

**参数**:
- `user-id`: `u32`

**返回值**: `bool`

**所需 Capability**: `admin`

---
### phira-messaging

Messaging — send messages and broadcast.

#### `send-to-user`

Send a direct message to a specific user.

**参数**:
- `user-id`: `u32`
- `message`: `string`

**返回值**: `api-result`

**所需 Capability**: `send`

#### `send-to-room`

Broadcast a message to all users in a room.

**参数**:
- `room-id`: `string`
- `message`: `string`

**返回值**: `api-result`

**所需 Capability**: `send`

#### `send-to-all`

Broadcast a message to all connected users.

**参数**:
- `message`: `string`

**返回值**: `api-result`

**所需 Capability**: `send`

---
### phira-persistence

Persistence read API — incremental event/snapshot queries.

#### `query-events`

Query sequential events since a sequence number.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`
- `kind`: `option<string>`
- `room-id`: `option<string>`
- `user-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `query-room-snapshots`

Query room snapshots since a sequence number.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `query-touches`

Query touch batches.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`
- `round-uuid`: `option<string>`
- `player-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `query-judges`

Query judge batches.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`
- `round-uuid`: `option<string>`
- `player-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `get-playtime`

Get playtime for a user.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `top-playtime`

Get top playtime ranking.

**参数**:
- `limit`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

---
### phira-admin

Admin Phira ID configuration.

#### `list-admin-ids`

List admin Phira IDs.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `is-admin`

Check if a user is an admin.

**参数**:
- `user-id`: `u32`

**返回值**: `bool`

**所需 Capability**: `admin`

#### `add-admin-id`

Add an admin Phira ID.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `remove-admin-id`

Remove an admin Phira ID.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `admin`

#### `set-admin-ids`

Set the full admin ID list.

**参数**:
- `ids`: `list<u32>`

**返回值**: `api-result`

**所需 Capability**: `admin`

---
### phira-config

Plugin configuration (key-value, JSON, per-plugin config.json on disk).

#### `get-config`

Returns null if the key does not exist.

**参数**:
- `key-path`: `string`

**返回值**: `api-result`

**所需 Capability**: `config`

#### `set-config`

Persisted to data/plugins/`<name>`/config.json.

**参数**:
- `key-path`: `string`
- `value`: `string`

**返回值**: `api-result`

**所需 Capability**: `config`

#### `list-config`

List all keys at the given prefix.

**参数**:
- `prefix`: `string`

**返回值**: `api-result`

**所需 Capability**: `config`

#### `reload-config`

Reload config.json from disk.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `config`

#### `poll-config-changes`

Poll for config changes since a version counter.

**参数**:
- `since-version`: `u64`

**返回值**: `api-result`

**所需 Capability**: `config`

---
### phira-crypto

Cryptographic operations (host-side node key management for plugin-to-plugin/node authentication).

> **注意**：`sign`/`verify` 是**对称节点 MAC**（HMAC-SHA256，`NodeKey`），**不是非对称公钥签名**。节点密钥由 `HSN_SECRET_KEY` 派生，永不离开宿主进程；`get-node-public-key` 返回的是 MAC 密钥的 SHA-256 指纹（用于标识“哪个节点签的”），持有指纹不能伪造或验证标签。需要验签的调用方必须持有同一对称密钥（见 `src/crypto.rs` 的模块注释）。

#### `sign`

Produce the node's HMAC-SHA256 tag for the payload. The node MAC key never leaves the host process.

**参数**:
- `payload`: `list<u8>`

**返回值**: `result<list<u8>, string>`

**所需 Capability**: `crypto`

#### `verify`

Verify an HMAC-SHA256 tag against a **symmetric key** (not a fingerprint). Only a holder of the same MAC key can verify; use `verify_node_mac` semantics for tags produced by this node.

**参数**:
- `pubkey`: `list<u8>`
- `payload`: `list<u8>`
- `signature`: `list<u8>`

**返回值**: `result<bool, string>`

**所需 Capability**: `crypto`

#### `sha256`

SHA-256 hash of arbitrary data.

**参数**:
- `data`: `list<u8>`

**返回值**: `result<list<u8>, string>`

**所需 Capability**: `crypto`

#### `get-node-public-key`

Get the server's node key fingerprint (SHA-256 fingerprint of the node MAC key; used to identify which node produced a tag, not as a verification key).

**参数**:
（无）

**返回值**: `result<list<u8>, string>`

**所需 Capability**: （无 — 公开 API）

---
### phira-timer

#### `set-timer`

Set a one-shot timer. When fired, host calls on-api("timer:fired", [timer-id]).

**参数**:
- `delay-ms`: `u64`
- `timer-id`: `string`

**返回值**: `result<_, string>`

**所需 Capability**: （无 — 公开 API）

#### `clear-timer`

Cancel a pending timer. No-op if timer already fired or unknown.

**参数**:
- `timer-id`: `string`

**返回值**: `result<_, string>`

**所需 Capability**: （无 — 公开 API）

---
### phira-tcp

Plain TCP networking — connect/listen/send/accept/recv/close/peer-addr for WASM plugins.

#### `connect`

Connect to a remote TCP endpoint. Returns a connection handle.

**参数**:
- `addr`: `string`

**返回值**: `result<u64, string>`

**所需 Capability**: `tcp`

#### `listen`

Start a TCP listener. Returns a listener handle.

**参数**:
- `addr`: `string`

**返回值**: `result<u64, string>`

**所需 Capability**: `tcp`

#### `send`

Send raw bytes on an established connection.

**参数**:
- `handle`: `u64`
- `bytes`: `list<u8>`

**返回值**: `result<_, string>`

**所需 Capability**: `tcp`

#### `accept`

Accept a pending inbound connection from a listener (non-blocking; `null` when none).

**参数**:
- `handle`: `u64`

**返回值**: `result<option<u64>, string>`

**所需 Capability**: `tcp`

#### `recv`

Receive buffered data from a connection (non-blocking; `null` when none).

**参数**:
- `handle`: `u64`
- `max-bytes`: `u32`

**返回值**: `result<option<list<u8>>, string>`

**所需 Capability**: `tcp`

#### `close`

Close a connection or stop a listener by handle.

**参数**:
- `handle`: `u64`

**返回值**: `result<_, string>`

**所需 Capability**: `tcp`

#### `peer-addr`

Get the remote address of a connection.

**参数**:
- `handle`: `u64`

**返回值**: `result<string, string>`

**所需 Capability**: `tcp`

#### TCP 事件

宿主通过 `on_api("tcp:event", [event_type, payload])` 派发连接事件，`event_type` 为 `tcp:accept`、`tcp:receive`、`tcp:error` 或 `tcp:disconnect`。

`tcp:receive` 的 `payload` 字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `handle` | `u64` | 连接句柄 |
| `plugin_id` | `string` | 所属插件 ID |
| `bytes_hex` | `string` | 小写十六进制编码的负载（每字节 2 个字符） |
| `raw_len` | `usize` | 解码后的原始字节数 |

插件需先对 `bytes_hex` 做十六进制解码；`recv` 拉取接口仍直接返回 `list<u8>`。

---
### phira-room-state

Structured room state query.

#### `get-room-state`

Get structured room state by room ID.

**参数**:
- `room-id`: `string`

**返回值**: `result<room-state, string>`

**所需 Capability**: `room-state`

#### `get-room-players`

Get all players in a room.

**参数**:
- `room-id`: `string`

**返回值**: `result<list<room-player>, string>`

**所需 Capability**: `room-state`

#### `get-player-status`

Check a player's membership and status in a room.

**参数**:
- `room-id`: `string`
- `user-id`: `u32`

**返回值**: `result<option<room-player>, string>`

**所需 Capability**: `room-state`

#### `list-rooms`

List all active room IDs.

**参数**:
（无）

**返回值**: `result<list<string>, string>`

**所需 Capability**: `room-state`

---
### phira-handler

Dynamic handler registration.

#### `register-handler`

Register a custom API method handled through `on-api`.

**参数**:
- `desc`: `handler-descriptor`

**返回值**: `result<_, string>`

**所需 Capability**: `handler`

#### `unregister-handler`

Unregister a previously registered handler.

**参数**:
- `method`: `string`

**返回值**: `result<_, string>`

**所需 Capability**: `handler`

#### `list-handlers`

List handlers currently registered by this plugin.

**参数**:
（无）

**返回值**: `result<list<handler-descriptor>, string>`

**所需 Capability**: `handler`

#### `request-capability`

Request a runtime capability update (host policy may reject).

**参数**:
- `capability`: `string`

**返回值**: `result<bool, string>`

**所需 Capability**: `handler`

---
### phira-runtime

Runtime diagnostics. 本接口 3 个方法；另有 5 个插件导出，合计 8。

#### `status`

Get runtime status summary (event bus, worker, registry).

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `events`

Get EventBus stats.

**参数**:
- `limit`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

#### `commands`

Get registered command stats.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

---

### exports（插件导出）

插件必须实现的导出函数（由主机调用）。

#### `init`

**参数**:
（无）

**返回值**: `result<_, string>`

**所需 Capability**: （无 — 插件自身实现）

#### `get-info`

**参数**:
（无）

**返回值**: `plugin-info`

**所需 Capability**: （无 — 插件自身实现）

#### `cleanup`

**参数**:
（无）

**返回值**: `（无）`

**所需 Capability**: （无 — 插件自身实现）

#### `on-event`

**参数**:
- `event`: `plugin-event`

**返回值**: `result<bool, string>`

**所需 Capability**: （无 — 插件自身实现）

#### `on-api`

**参数**:
- `method`: `string`
- `args`: `list<json-value>`

**返回值**: `api-result`

**所需 Capability**: （无 — 插件自身实现）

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

### 概述

PMP 通过本地控制通道向外部工具（`pmp` 客户端、PPB、Web 后端、运维脚本等）暴露管理能力。同一套帧协议与命令集运行在两个平台上：

- **Unix**：Unix domain socket，目录 `0700`、socket `0600`，`SO_PEERCRED` 同 UID 校验。
- **Windows**：byte-mode 命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`（`<hash>` = SID 的 SHA-256 前 12 位十六进制）；默认命名管道安全描述符（当前用户 / SYSTEM / Administrators）+ `PIPE_REJECT_REMOTE_CLIENTS`，并在接受连接后校验客户端进程 token：同用户或 Administrators 成员。Windows Service 模式由 `pmpd --service` 提供（由 SCM 启动，默认 LocalSystem 账户；服务账户的 SID 决定管道名）。

**设计原则：**
- PMP 不依赖任何消费者——没有连接时 PMP 正常运行
- **OpenUDS 是唯一的本地控制面 RPC**：`pmp` TUI/CLI 客户端与外部工具都走它；不再存在第二套本地控制通道
- **客户端目录也经 OpenUDS**：`pmp capabilities [--json]` 调用只读 RPC `capabilities` 查询 daemon 宿主能力目录；`pmp` TUI 的 `Ctrl-P` 命令面板与 `Tab` 补全调用只读 RPC `commands` 读取 daemon 控制台命令目录；客户端不内置能力或命令列表
- 默认启用（`openuds.enabled: true`）；`socket_path` 留空时按平台解析：Unix 为 `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock`；Windows 为 `$PMP_SOCKET` → `\\.\pipe\pmp-<current-user-sid>-<hash>`
- 本地信任：Unix 用 `SO_PEERCRED` 同 UID；Windows 用管道 ACL + 客户端进程 token（同用户或 Administrators）；`auth_token` 非空时额外要求 token
- `pmpd` 是 headless 守护进程；`pmp` 是独立客户端（TUI/CLI），不内嵌于服务端
- 接口能力 = CLI 能做的事 + 事件订阅 + 数据流
- 消费者无关——接口不绑定 外部工具，任何外部工具都可以接入

### 传输

| 平台 | 端点 | 默认解析 | 信任边界 |
|---|---|---|---|
| Unix | Unix domain socket 路径 | `openuds.socket_path` → `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock` | 目录 `0700`、socket `0600`、`SO_PEERCRED` 同 UID；stale socket 安全清理 |
| Windows | 命名管道（可写完整 `\\.\pipe\...` 或裸名字，自动加前缀） | `openuds.socket_path` → `$PMP_SOCKET` → `\\.\pipe\pmp-<current-user-sid>-<hash>` | 默认命名管道 ACL（当前用户 / SYSTEM / Administrators）+ `PIPE_REJECT_REMOTE_CLIENTS` + 客户端进程 token 校验（同用户或 Administrators）；管道随句柄关闭自动消失 |

Windows 客户端（`pmp`）与服务端（`pmpd`）使用同一解析规则。前台运行按当前用户 SID 生成管道名；以 Windows 服务运行（`--service`，默认 LocalSystem）时管道名由服务账户 SID 生成，管理员客户端可设置 `PMP_SOCKET` 指向该管道（安装器会自动设置机器级 `PMP_SOCKET`）。

### 架构

```
┌─────────────────────────────────────────┐
│              PMP 现有模块                  │
│  room_commands / ban_manager / CLI / ... │
└──────────┬──────────────────────┬────────┘
           │ dispatch             │ events
┌──────────▼──────────────────────▼────────┐
│              OpenUDS API 模块                 │
│  ┌─────────┐  ┌──────────┐  ┌─────────┐  │
│  │dispatch  │  │  events  │  │streams  │  │
│  │ 命令路由 │  │ 事件推送  │  │高频数据流│  │
│  └────┬────┘  └────┬─────┘  └────┬────┘  │
│       │            │             │       │
│  ┌────▼────────────▼─────────────▼────┐  │
│  │           Session                  │  │
│  │  认证 / 帧编码 / 流控 / 订阅       │  │
│  └────────────────┬──────────────────┘  │
└───────────────────┼─────────────────────┘
                    │ UDS
┌───────────────────▼─────────────────────┐
│              客户端                   │
└─────────────────────────────────────────┘
```

### 传输协议

- **传输**: Unix Domain Socket (`tokio::net::UnixStream`)
- **帧格式**: 长度前缀 (u32 LE) + JSON (UTF-8)

```
┌───────────────┬──────────────────────────────┐
│  payload_len  │        payload (JSON)          │
│   (4 bytes)   │     (payload_len bytes)        │
└───────────────┴──────────────────────────────┘
```

- 单帧上限: 16 MiB
- 控制流和高频数据流建议使用不同连接

### 认证

#### Token 模式（自动）

```
外部工具                          PMP
  │                           │
  ├─ Authenticate ───────────►│ { token: "xxx" }
  │◄─ Authenticated ─────────┤ { session_id, server_version }
```

#### 直接模式（无 token）

```
外部工具                          PMP
  │                           │
  ├─ Authenticate ───────────►│ { }  (socket 文件权限隔离)
  │◄─ Authenticated ─────────┤ { session_id, server_version }
```

### 命令（外部工具 → PMP）

以下按功能列出当前 OpenUDS 方法；只读命令（`capabilities`、`commands`、`room.list`、`server.status` 等）经 `core_service` 只读注册表（`core_service/openuds.rs` 的 `READONLY_METHODS`）分发，修改状态的命令直接走 `openuds/dispatch.rs`；完整/最新集合以源码为准。

#### 房间管理

| 命令 | 参数 | 说明 |
|------|------|------|
| `room.create` | `{room_id, endpoint?, persistent_empty?}` | 创建空房间 |
| `room.close` | `{room_id}` | 解散房间 |
| `room.start` | `{room_id}` | 强制开始 |
| `room.cancel_start` | `{room_id}` | 取消开始 |
| `room.ready` | `{room_id, user_id}` | 强制准备 |
| `room.lock` | `{room_id, locked}` | 锁定/解锁 |
| `room.cycle` | `{room_id, cycle}` | 轮换开关 |
| `room.set_host` | `{room_id, host_id}` | 设置房主 |
| `room.set_tournament` | `{room_id, tournament}` | 赛事模式房间（禁用默认交互，供 PPB 等外部编排集成使用） |
| `room.set_live` | `{room_id, live}` | 设置房间 live 状态（供 Panel/PPB 等外部集成使用） |
| `room.set_chart` | `{room_id, chart_id, chart_name?}` | 程序化选谱（chart_name 缺省时从 Phira API 拉取） |
| `room.kick` | `{room_id, user_id, reason?}` | 踢人 |
| `room.force_move` | `{room_id, user_id, monitor?}` | 强制移入 |
| `room.set_hidden` | `{room_id, hidden}` | 隐藏/公开房间（隐藏只影响公开展示，不等于权限隔离） |
| `room.set_persistent` | `{room_id, persistent}` | 持久空房间开关（最后一名玩家离开后保留房间） |
| `room.set_degraded` | `{room_id, degraded}` | 设置/清除房间持久化降级标志 |
| `room.set_api_endpoint` | `{room_id, endpoint?}` | 设置房间级 Phira API 端点；`endpoint` 缺省/空清除覆盖 |
| `room.ban` | `{room_id, user_id, reason?}` | 房间黑名单封禁（立即把用户移出房间） |
| `room.unban` | `{room_id, user_id}` | 房间黑名单解封 |
| `room.banlist` | `{room_id}` | 房间黑名单列表 |
| `room.whitelist` | `{room_id}` | 房间白名单列表 |
| `room.whitelist_add` | `{room_id, user_id}` | 房间白名单添加用户 |
| `room.whitelist_remove` | `{room_id, user_id}` | 房间白名单移除用户 |
| `room.rounds` | `{room_id}` | 房间轮次列表（`round_id`/`chart_id`/`chart_name`） |
| `room.round` | `{room_id, round_id}` | 按轮次 UUID 查单轮详情（含结算结果列表） |
| `room.uuid` | `{room_id}` | 房间 UUID（`room_id` 为房间名） |
| `room.info` | `{room_id}` | 房间详情 |
| `room.list` | `{filters?}` | 房间列表；每项含 `room_id/uuid/host_id/chart_id/chart_name/state/max_users/player_count` 及控制状态 |
| `room.history` | `{room_id}` | 房间游玩历史（rounds + 完整记录，上限 `play_history_cache_size`） |
| `room.chat_history` | `{room_id}` | 房间聊天历史（最近 `chat_history_limit` 条 Chat 消息） |
| `room.chat_send` | `{room_id, user_id, content}` | 以房间内**真实在线玩家**身份发送聊天（复用 `Room::send_as`）；`user_id` 必须是该房间当前在线玩家，禁止跨房/离线伪造 |
| `logs.history` | `{limit?}` | 本进程运行以来的最近日志行（默认 100，上限 2000） |
| `logs.input` | `{limit?}` | 本进程运行以来的最近管理输入（CLI/OpenUDS/管理员，默认 100） |
| `persist.touches` | `{since?, limit?, round_uuid?, player_id?}` | 触控批次持久化历史（对齐 WIT `query-touches`；按 seq 递增，limit 上限 500） |
| `persist.judges` | `{since?, limit?, round_uuid?, player_id?}` | 判定批次持久化历史（对齐 WIT `query-judges`；按 seq 递增，limit 上限 500） |
| `persist.rounds` | `{limit?, round_uuid?, player_id?}` | 持久化轮次元数据（谱面、房间、玩家、起止时间）；供 Replay 索引与 Viewer 使用，limit 上限 1000 |
| `admin.id_list` | `{}` | 管理员 ID 列表 |
| `admin.id_add` | `{user_id}` | 添加管理员 |
| `admin.id_remove` | `{user_id}` | 移除管理员 |
| `admin.id_set` | `{user_ids}` | 整体设置管理员列表 |
| `users.list` | `{}` | 在线用户列表 |

#### 玩家管理

| 命令 | 参数 | 说明 |
|------|------|------|
| `player.ban` | `{user_id, reason?}` | 封禁用户 |
| `player.unban` | `{user_id}` | 解封 |
| `player.banlist` | — | 封禁列表 |
| `player.ban_ip` | `{target, reason?}` | 封禁 IP（ID 或 IP）|
| `player.unban_ip` | `{ip}` | 解封 IP |
| `player.ip_history` | `{user_id}` | IP 历史 |
| `player.info` | `{user_id}` | 用户信息 |
| `player.kick` | `{user_id}` | 踢出 |

#### 服务器管理

| 命令 | 参数 | 说明 |
|------|------|------|
| `server.stats` | — | 运行时统计 |
| `server.status` | — | 服务器状态 |
| `server.config_reload` | — | 重载配置 |
| `server.shutdown` | — | 关闭服务器 |
| `server.roomcreation` | `{enabled}` | 建房开关 |
| `cli.execute` | `{command}` | 执行任意管理 CLI 命令（`rooms` / `room set ...` / `config reload` 等），返回输出行 |

#### 广播

| 命令 | 参数 | 说明 |
|------|------|------|
| `broadcast.all` | `{message}` | 全服广播 |
| `broadcast.room` | `{room_id, message}` | 房间广播 |
| `broadcast.user` | `{user_id, message}` | 私信 |

#### 插件

| 命令 | 参数 | 说明 |
|------|------|------|
| `plugin.list` | — | 插件列表 |
| `plugin.enable` | `{name}` | 启用插件 |
| `plugin.disable` | `{name}` | 禁用插件 |
| `plugin.reload` | — | 重载全部 |
| `plugin.info` | `{name}` | 插件详情 |
| `plugin.remove` | `{name}` | 删除插件 |
| `plugin.call` | `{name, method, args}` | 调用插件 API |

#### 运行时诊断

| 命令 | 参数 | 说明 |
|------|------|------|
| `runtime.status` | — | 运行时诊断 |
| `runtime.actors` | — | Actor 状态 |
| `runtime.persistence` | — | 持久化统计 |
| `runtime.phira` | — | Phira 客户端统计 |

#### 目录查询（只读）

以下命令为只读 RPC，经 `core_service` 只读注册表分发（与 `room.list`/`server.status` 同一路径）；`pmp` 客户端与外部工具共用。

| 命令 | 参数 | 说明 |
|------|------|------|
| `capabilities` | — | 宿主能力目录：`capabilities::catalog_json()` 的 JSON 数组（每项含 `name`/`sensitive`/`description`/`wit_functions`，按 `name` 排序）；`pmp capabilities [--json]` 经此 RPC 查询 |
| `commands` | — | 控制台命令目录 `{commands: [{name, group, description, usage, audience}]}`；来自 daemon `state.command_registry`，按 `name` 排序，`audience` 取 `primary`/`advanced`/`developer`；供 `pmp` TUI 命令面板/`Tab` 补全与外部工具使用 |

#### 事件订阅

| 命令 | 参数 | 说明 |
|------|------|------|
| `subscribe` | `{event_types: ["room.*"]}` | 订阅事件 |
| `unsubscribe` | `{event_types}` | 取消订阅 |
| `subscribe_stream` | `{stream: "touches"\|"judges"\|"logs", room_id?}` | 订阅高频数据流；touches/judges 为对局实时遥测生产投递 |

所有命令的标准响应格式：

```json
{
    "type": "response",
    "id": "req-uuid",
    "ok": true,
    "data": { ... }
}

{
    "type": "response",
    "id": "req-uuid",
    "ok": false,
    "error": { "code": "COMMAND_ERROR", "message": "..." }
}
```

当前 `error.code` 取值（`UPPER_SNAKE_ASCII`；未来细化只做加法）：

| 错误码 | 含义 |
|---|---|
| `UNKNOWN_COMMAND` | 未知/未注册的方法名 |
| `COMMAND_ERROR` | 命令执行失败（参数缺失/非法、目标不存在、内部错误等） |
| `MISSING_COMMAND` | 请求帧缺少 `command` 字段 |
| `UNKNOWN_TYPE` | 未知帧类型 |
| `RESPONSE_TOO_LARGE` | 响应超过单帧上限（16 MiB） |

### 跨层命名对照（OpenUDS ↔ state-query / `api-call` ↔ WIT）

同名/近名动作在不同层可能使用不同方法名（均保留兼容）；外部工具请按所在层调用，**不要跨层套用**：

| 动作 | OpenUDS | state-query / `api-call` | WIT 宿主函数 |
|---|---|---|---|
| 房间列表 | `room.list` | `rooms.list` | — |
| 房间游玩历史 | `room.history` | `rooms.history` | — |
| 房间聊天历史 | `room.chat_history` | `rooms.chat_history` | — |
| 触控/判定持久化查询 | `persist.touches` / `persist.judges` | `player.touches` / `player.judges` | `query-touches` / `query-judges` |
| 事件查询 | — | `persist.events` | `query-events` |
| 游玩时长排行 | — | `playtime.leaderboard` / `persist.top_playtime` | `top-playtime` |
| 管理员列表 | `admin.id_list` | `admin.list` | `list-admin-ids` |
| 封禁列表 | `player.banlist` | `ban.list` | `get-ban-list` |

说明：state-query 与 `api-call` 方法名由 `core_service/state_query.rs` / `server/query.rs` 定义，WIT host 与 `api-call` 共用其实现；完整列表以源码为准。OpenUDS 的 `room.*` 与 state-query 的 `rooms.*` 是两套独立入口（参数/返回字段以各自实现为准）。

### 事件（PMP → 外部工具）

以下为常用事件；完整集合以 `src/openuds/events.rs` 为准。

| 事件 | 数据 | 说明 |
|------|------|------|
| `room.created` | `{room_id, uuid}` | 房间创建 |
| `room.joined` | `{room_id, user_id}` | 玩家加入 |
| `room.left` | `{room_id, user_id}` | 玩家离开 |
| `room.updated` | `{room_id, ...}` | 配置变化（locked/cycle/state/host_id/chart_id/ready 等） |
| `round.started` | `{room_id, round_id}` | 轮次开始 |
| `round.completed` | `{room_id, round_id}` | 轮次结束 |
| `user.online` | `{user_id, name, ip}` | 玩家上线（IP 已掩码） |
| `user.offline` | `{user_id, name}` | 玩家离线 |
| `server.heartbeat` | `{users, rooms, sessions}` | 定期统计 |

`subscribe_stream` 的高频数据不是事件帧，而是 `{"type":"stream","stream":"touches"|"judges"|"logs",...}`；touches/judges 帧另带 `sequence`、`room`、`round`、`timestamp`。

> 事件名与内部 EventBus 名不完全相同（如 OpenUDS `round.started` 对应内部 `game.started`、`user.online` 对应 `user.connected`）；外部工具请以本节与 `src/openuds/events.rs` 为准。

### 订阅模型

外部工具 可以精确控制想收的事件类型，避免不必要的数据传输：

```json
// 外部工具 订阅房间和轮次事件
{ "type": "subscribe", "event_types": ["room.*", "round.*"] }
// PMP 确认
{ "type": "subscribed", "active": ["room.*", "round.*"] }
```

通配符：`room.*` = 全部房间事件；`round.started` / `round.completed` 等 = 仅该单类型事件。

### 实现

PMP 侧新增 `src/openuds/` 模块：

```
src/openuds/
├── mod.rs           # 模块入口
├── server.rs        # 本地控制 listener + 连接管理（平台无关）
├── session.rs       # 每个客户端连接的会话
├── protocol.rs      # 帧编码/解码
├── socket.rs        # 传输层公开 API：端点解析 / bind / accept / connect
├── socket_unix.rs   # Unix：路径优先级、0700/0600、同 UID SO_PEERCRED
├── socket_windows.rs# Windows：命名管道、管道名/SID、ACL + 进程 token 校验
├── auth.rs          # 认证（token / direct）
├── dispatch.rs      # 命令路由（复用 PMP 现有 handler）
├── events.rs        # 事件订阅 + 推送
└── streams.rs       # 高频数据流（touches/judges）
```

Windows 服务托管（`pmpd --service`，SCM dispatcher/status 回调）在 `src/windows_service.rs`。

### 配置

```yaml
openuds:
  enabled: true          # 默认开启；唯一本地控制面
  socket_path: ""        # 留空：Unix 走 $PMP_SOCKET → $XDG_RUNTIME_DIR/pmp/pmp.sock → /run/pmp/pmp.sock；
                         # Windows 走 $PMP_SOCKET → \\.\pipe\pmp-<user-sid>-<hash>
  auth_token: ""
  max_connections: 4
  event_buffer_size: 1024
  heartbeat_interval_secs: 60
```
