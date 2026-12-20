# 插件 API 参考（WIT 逐接口）

> 接口概览与能力表见 [API 总览](../api.md)；WIT 文件 `wit/phira-plugin.wit` 为权威。
>
> 本页为参考拆分，内容为手写接口参考，并非自动生成；WIT 共定义 16 个接口，方法数以 `wit/phira-plugin.wit` 为准。

## phira-types

Core data types shared between host and guest.

本接口仅定义类型，不包含可调用方法。

### record `touch-event-point`

### record `judge-event-item`

### record `plugin-info`

### record `http-response`

### record `game-end-record`

### variant `json-value`

### variant `api-result`

---
## phira-host

Host functions available to WASM plugins.

### `log`

Log a message from the plugin.

**参数**:
- `level`: `string`
- `message`: `string`

**返回值**: `（无）`

**所需 Capability**: （无 — 公开 API）

### `generate-uuid`

Generate a UUID v4 string.

**参数**:
（无）

**返回值**: `string`

**所需 Capability**: （无 — 公开 API）

### `current-time-ms`

Get current timestamp in milliseconds.

**参数**:
（无）

**返回值**: `u64`

**所需 Capability**: （无 — 公开 API）

### `api-call`

Call a server API method. Matches the host's ServerStateQuery interface.

**参数**:
- `method`: `string`
- `args`: `list<json-value>`

**返回值**: `api-result`

**所需 Capability**: （无 — 公开 API）

### `send-chat`

Send a chat message as system (user-id 0) or as a specific user.

**参数**:
- `user-id`: `u32`
- `message`: `string`

**返回值**: `（无）`

**所需 Capability**: `send`

### `http-request`

Make an outbound HTTP request (sandboxed by WasmRuntimeConfig).

**参数**:
- `url`: `string`
- `method`: `string`
- `headers`: `list<tuple<string, string>>`
- `body`: `list<u8>`

**返回值**: `result<http-response, string>`

**所需 Capability**: `http`

---
## phira-events

Events the host sends to plugins.

本接口仅定义类型，不包含可调用方法。

### record `user-connect-info`

### record `user-disconnect-info`

### record `room-user-event`

### record `room-modify-info`

### record `game-end-info`

### record `player-touches-info`

### record `player-judges-info`

### record `round-complete-info`

### record `room-join-info`

### variant `plugin-event`

---
## phira-query

User and room data query APIs available to plugins.

### `get-user`

Get user basic info (id, name, language, monitor status).

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `get-user-extra`

Get user's extra extension data by key.

**参数**:
- `user-id`: `u32`
- `key`: `string`

**返回值**: `api-result`

**所需 Capability**: `ext`

### `set-user-extra`

Set user's extra extension data.

**参数**:
- `user-id`: `u32`
- `key`: `string`
- `value`: `string`

**返回值**: `api-result`

**所需 Capability**: `ext`

### `get-room`

Get room basic info (id, host, players, state, endpoint).

**参数**:
- `room-id`: `string`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `get-room-extra`

Get room's extra extension data by key.

**参数**:
- `room-id`: `string`
- `key`: `string`

**返回值**: `api-result`

**所需 Capability**: `ext`

### `list-rooms`

List all active room IDs.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `list-online-users`

List online user IDs.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `is-user-online`

Check if a user is currently online.

**参数**:
- `user-id`: `u32`

**返回值**: `bool`

**所需 Capability**: `state.read`

---
## phira-room-mgmt

Room management operations.

### `create-empty-room`

Create an empty persistent room with optional endpoint override.

**参数**:
- `room-id`: `string`
- `endpoint`: `option<string>`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `kick-from-room`

Kick a user from a room.

**参数**:
- `room-id`: `string`
- `target-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `transfer-host`

Transfer host to another user in the room.

**参数**:
- `room-id`: `string`
- `target-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `set-host`

Set room host (none = system ? host).

**参数**:
- `room-id`: `string`
- `target-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `set-room-lock`

Lock or unlock a room.

**参数**:
- `room-id`: `string`
- `locked`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `set-room-hidden`

Hide or unhide a room (hidden rooms excluded from Web API).

**参数**:
- `room-id`: `string`
- `hidden`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `set-room-tournament`

Enable or disable tournament mode for a room.

**参数**:
- `room-id`: `string`
- `tournament`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `set-room-live`

Set the room live flag.

**参数**:
- `room-id`: `string`
- `live`: `bool`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `close-room`

Close / disband a room.

**参数**:
- `room-id`: `string`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

### `set-room-phira-api-endpoint`

Set room-level phira_api_endpoint override.

**参数**:
- `room-id`: `string`
- `endpoint`: `option<string>`

**返回值**: `api-result`

**所需 Capability**: `room.manage`

---
## phira-user-mgmt

User management and moderation.

### `kick-user`

Kick a user from the server.

**参数**:
- `user-id`: `u32`
- `reason`: `string`

**返回值**: `api-result`

**所需 Capability**: `admin`

### `ban-user`

Ban a user.

**参数**:
- `user-id`: `u32`
- `reason`: `string`

**返回值**: `api-result`

**所需 Capability**: `admin`

### `unban-user`

Unban a user.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `admin`

### `get-ban-list`

List banned users.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `admin`

### `is-banned`

Check if a user is banned.

**参数**:
- `user-id`: `u32`

**返回值**: `bool`

**所需 Capability**: `admin`

---
## phira-messaging

Messaging — send messages and broadcast.

### `send-to-user`

Send a direct message to a specific user.

**参数**:
- `user-id`: `u32`
- `message`: `string`

**返回值**: `api-result`

**所需 Capability**: `send`

### `send-to-room`

Broadcast a message to all users in a room.

**参数**:
- `room-id`: `string`
- `message`: `string`

**返回值**: `api-result`

**所需 Capability**: `send`

### `send-to-all`

Broadcast a message to all connected users.

**参数**:
- `message`: `string`

**返回值**: `api-result`

**所需 Capability**: `send`

---
## phira-persistence

Persistence read API — incremental event/snapshot queries.

### `query-events`

Query sequential events since a sequence number.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`
- `kind`: `option<string>`
- `room-id`: `option<string>`
- `user-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `query-room-snapshots`

Query room snapshots since a sequence number.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `query-touches`

Query touch batches.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`
- `round-uuid`: `option<string>`
- `player-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `query-judges`

Query judge batches.

**参数**:
- `since-sequence`: `u64`
- `limit`: `u32`
- `round-uuid`: `option<string>`
- `player-id`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `get-playtime`

Get playtime for a user.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `top-playtime`

Get top playtime ranking.

**参数**:
- `limit`: `u32`

**返回值**: `api-result`

**所需 Capability**: `state.read`

---
## phira-admin

Admin Phira ID configuration.

### `list-admin-ids`

List admin Phira IDs.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `admin`

### `is-admin`

Check if a user is an admin.

**参数**:
- `user-id`: `u32`

**返回值**: `bool`

**所需 Capability**: `admin`

### `add-admin-id`

Add an admin Phira ID.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `admin`

### `remove-admin-id`

Remove an admin Phira ID.

**参数**:
- `user-id`: `u32`

**返回值**: `api-result`

**所需 Capability**: `admin`

### `set-admin-ids`

Set the full admin ID list.

**参数**:
- `ids`: `list<u32>`

**返回值**: `api-result`

**所需 Capability**: `admin`

---
## phira-config

Plugin configuration (key-value, JSON, per-plugin config.json on disk).

### `get-config`

Returns null if the key does not exist.

**参数**:
- `key-path`: `string`

**返回值**: `api-result`

**所需 Capability**: `config`

### `set-config`

Persisted to data/plugins/`<name>`/config.json.

**参数**:
- `key-path`: `string`
- `value`: `string`

**返回值**: `api-result`

**所需 Capability**: `config`

### `list-config`

List all keys at the given prefix.

**参数**:
- `prefix`: `string`

**返回值**: `api-result`

**所需 Capability**: `config`

### `reload-config`

Reload config.json from disk.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `config`

### `poll-config-changes`

Poll for config changes since a version counter.

**参数**:
- `since-version`: `u64`

**返回值**: `api-result`

**所需 Capability**: `config`

---
## phira-crypto

Cryptographic operations (host-side node key management for plugin-to-plugin/node authentication).

> **注意**：`sign`/`verify` 是**对称节点 MAC**（HMAC-SHA256，`NodeKey`），**不是非对称公钥签名**。节点密钥由 `HSN_SECRET_KEY` 派生，永不离开宿主进程；`get-node-public-key` 返回的是 MAC 密钥的 SHA-256 指纹（用于标识“哪个节点签的”），持有指纹不能伪造或验证标签。需要验签的调用方必须持有同一对称密钥（见 `src/crypto.rs` 的模块注释）。

### `sign`

Produce the node's HMAC-SHA256 tag for the payload. The node MAC key never leaves the host process.

**参数**:
- `payload`: `list<u8>`

**返回值**: `result<list<u8>, string>`

**所需 Capability**: `crypto`

### `verify`

Verify an HMAC-SHA256 tag against a **symmetric key** (not a fingerprint). Only a holder of the same MAC key can verify; use `verify_node_mac` semantics for tags produced by this node.

**参数**:
- `pubkey`: `list<u8>`
- `payload`: `list<u8>`
- `signature`: `list<u8>`

**返回值**: `result<bool, string>`

**所需 Capability**: `crypto`

### `sha256`

SHA-256 hash of arbitrary data.

**参数**:
- `data`: `list<u8>`

**返回值**: `result<list<u8>, string>`

**所需 Capability**: `crypto`

### `get-node-public-key`

Get the server's node key fingerprint (SHA-256 fingerprint of the node MAC key; used to identify which node produced a tag, not as a verification key).

**参数**:
（无）

**返回值**: `result<list<u8>, string>`

**所需 Capability**: （无 — 公开 API）

---
## phira-timer

### `set-timer`

Set a one-shot timer. When fired, host calls on-api("timer:fired", [timer-id]).

**参数**:
- `delay-ms`: `u64`
- `timer-id`: `string`

**返回值**: `result<_, string>`

**所需 Capability**: （无 — 公开 API）

### `clear-timer`

Cancel a pending timer. No-op if timer already fired or unknown.

**参数**:
- `timer-id`: `string`

**返回值**: `result<_, string>`

**所需 Capability**: （无 — 公开 API）

---
## phira-tcp

Plain TCP networking — connect/listen/send/accept/recv/close/peer-addr for WASM plugins.

### `connect`

Connect to a remote TCP endpoint. Returns a connection handle.

**参数**:
- `addr`: `string`

**返回值**: `result<u64, string>`

**所需 Capability**: `tcp`

### `listen`

Start a TCP listener. Returns a listener handle.

**参数**:
- `addr`: `string`

**返回值**: `result<u64, string>`

**所需 Capability**: `tcp`

### `send`

Send raw bytes on an established connection.

**参数**:
- `handle`: `u64`
- `bytes`: `list<u8>`

**返回值**: `result<_, string>`

**所需 Capability**: `tcp`

### `accept`

Accept a pending inbound connection from a listener (non-blocking; `null` when none).

**参数**:
- `handle`: `u64`

**返回值**: `result<option<u64>, string>`

**所需 Capability**: `tcp`

### `recv`

Receive buffered data from a connection (non-blocking; `null` when none).

**参数**:
- `handle`: `u64`
- `max-bytes`: `u32`

**返回值**: `result<option<list<u8>>, string>`

**所需 Capability**: `tcp`

### `close`

Close a connection or stop a listener by handle.

**参数**:
- `handle`: `u64`

**返回值**: `result<_, string>`

**所需 Capability**: `tcp`

### `peer-addr`

Get the remote address of a connection.

**参数**:
- `handle`: `u64`

**返回值**: `result<string, string>`

**所需 Capability**: `tcp`

### TCP 事件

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
## phira-room-state

Structured room state query.

### `get-room-state`

Get structured room state by room ID.

**参数**:
- `room-id`: `string`

**返回值**: `result<room-state, string>`

**所需 Capability**: `room-state`

### `get-room-players`

Get all players in a room.

**参数**:
- `room-id`: `string`

**返回值**: `result<list<room-player>, string>`

**所需 Capability**: `room-state`

### `get-player-status`

Check a player's membership and status in a room.

**参数**:
- `room-id`: `string`
- `user-id`: `u32`

**返回值**: `result<option<room-player>, string>`

**所需 Capability**: `room-state`

### `list-rooms`

List all active room IDs.

**参数**:
（无）

**返回值**: `result<list<string>, string>`

**所需 Capability**: `room-state`

---
## phira-handler

Dynamic handler registration.

### `register-handler`

Register a custom API method handled through `on-api`.

**参数**:
- `desc`: `handler-descriptor`

**返回值**: `result<_, string>`

**所需 Capability**: `handler`

### `unregister-handler`

Unregister a previously registered handler.

**参数**:
- `method`: `string`

**返回值**: `result<_, string>`

**所需 Capability**: `handler`

### `list-handlers`

List handlers currently registered by this plugin.

**参数**:
（无）

**返回值**: `result<list<handler-descriptor>, string>`

**所需 Capability**: `handler`

### `request-capability`

Request a runtime capability update (host policy may reject).

**参数**:
- `capability`: `string`

**返回值**: `result<bool, string>`

**所需 Capability**: `handler`

---
## phira-runtime

Runtime diagnostics. 本接口 3 个方法；另有 5 个插件导出，合计 8。

### `status`

Get runtime status summary (event bus, worker, registry).

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `events`

Get EventBus stats.

**参数**:
- `limit`: `option<u32>`

**返回值**: `api-result`

**所需 Capability**: `state.read`

### `commands`

Get registered command stats.

**参数**:
（无）

**返回值**: `api-result`

**所需 Capability**: `state.read`

---

## exports（插件导出）

插件必须实现的导出函数（由主机调用）。

### `init`

**参数**:
（无）

**返回值**: `result<_, string>`

**所需 Capability**: （无 — 插件自身实现）

### `get-info`

**参数**:
（无）

**返回值**: `plugin-info`

**所需 Capability**: （无 — 插件自身实现）

### `cleanup`

**参数**:
（无）

**返回值**: `（无）`

**所需 Capability**: （无 — 插件自身实现）

### `on-event`

**参数**:
- `event`: `plugin-event`

**返回值**: `result<bool, string>`

**所需 Capability**: （无 — 插件自身实现）

### `on-api`

**参数**:
- `method`: `string`
- `args`: `list<json-value>`

**返回值**: `api-result`

**所需 Capability**: （无 — 插件自身实现）
