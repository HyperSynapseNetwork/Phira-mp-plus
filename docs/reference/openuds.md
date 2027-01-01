# OpenUDS 本地控制 API

> 本页从 [docs/api.md](../api.md) 的总览拆分而来；总览与能力表见 [API 总览](../api.md)。方法集合以源码为准。

> 版本: 0.1 | Unix（UDS）与 Windows（Named Pipe） | 帧协议与命令集跨平台一致

## 概述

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

## 传输

| 平台 | 端点 | 默认解析 | 信任边界 |
|---|---|---|---|
| Unix | Unix domain socket 路径 | `openuds.socket_path` → `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock` | 目录 `0700`、socket `0600`、`SO_PEERCRED` 同 UID；stale socket 安全清理 |
| Windows | 命名管道（可写完整 `\\.\pipe\...` 或裸名字，自动加前缀） | `openuds.socket_path` → `$PMP_SOCKET` → `\\.\pipe\pmp-<current-user-sid>-<hash>` | 默认命名管道 ACL（当前用户 / SYSTEM / Administrators）+ `PIPE_REJECT_REMOTE_CLIENTS` + 客户端进程 token 校验（同用户或 Administrators）；管道随句柄关闭自动消失 |

Windows 客户端（`pmp`）与服务端（`pmpd`）使用同一解析规则。前台运行按当前用户 SID 生成管道名；以 Windows 服务运行（`--service`，默认 LocalSystem）时管道名由服务账户 SID 生成，管理员客户端可设置 `PMP_SOCKET` 指向该管道（安装器会自动设置机器级 `PMP_SOCKET`）。

## 架构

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

## 传输协议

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

## 认证

### Token 模式（自动）

```
外部工具                          PMP
  │                           │
  ├─ Authenticate ───────────►│ { token: "xxx" }
  │◄─ Authenticated ─────────┤ { session_id, server_version }
```

### 直接模式（无 token）

```
外部工具                          PMP
  │                           │
  ├─ Authenticate ───────────►│ { }  (socket 文件权限隔离)
  │◄─ Authenticated ─────────┤ { session_id, server_version }
```

## 命令（外部工具 → PMP）

以下按功能列出当前 OpenUDS 方法；只读命令（`capabilities`、`commands`、`room.list`、`server.status` 等）经 `core_service` 只读注册表（`core_service/openuds.rs` 的 `READONLY_METHODS`）分发，修改状态的命令直接走 `openuds/dispatch.rs`；完整/最新集合以源码为准。

### 房间管理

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
| `room.info` | `{room_id}` | 房间详情；含只读运行时字段 `chart_duration_secs`（仅 `ready` 时为数字，否则 `null`）与 `chart_duration_state`（`pending`/`ready`/`unavailable`）；不进入持久化快照 |
| `room.list` | `{filters?}` | 房间列表；每项含 `room_id/uuid/host_id/chart_id/chart_name/chart_duration_secs/chart_duration_state/state/max_users/player_count` 及控制状态 |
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

### 玩家管理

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

### 服务器管理

| 命令 | 参数 | 说明 |
|------|------|------|
| `server.stats` | — | 运行时统计 |
| `server.status` | — | 服务器状态 |
| `server.config_reload` | — | 重载配置 |
| `server.shutdown` | — | 关闭服务器 |
| `server.roomcreation` | `{enabled}` | 建房开关 |
| `cli.execute` | `{command}` | 执行任意管理 CLI 命令（`rooms` / `room set ...` / `config reload` 等），返回输出行 |

### 广播

| 命令 | 参数 | 说明 |
|------|------|------|
| `broadcast.all` | `{message}` | 全服广播（按每个接收者语言加 `[系统广播]` 前缀，与 CLI 共用同一构造） |
| `broadcast.room` | `{room_id, message}` | 房间广播（按房间首位接收成员语言加 `[房间广播]` 前缀；发送内容与写入 `chat_history` 的内容一致） |
| `broadcast.user` | `{user_id, message}` | 私信（按目标用户语言加 `[管理员消息]` 前缀） |

### 插件

| 命令 | 参数 | 说明 |
|------|------|------|
| `plugin.list` | — | 插件列表 |
| `plugin.enable` | `{name}` | 启用插件 |
| `plugin.disable` | `{name}` | 禁用插件 |
| `plugin.reload` | — | 重载全部 |
| `plugin.info` | `{name}` | 插件详情 |
| `plugin.remove` | `{name}` | 删除插件 |
| `plugin.call` | `{name, method, args}` | 调用插件 API |

### 宿主确认

宿主确认由 `pmpd` 内部代码创建（不存在 OpenUDS/WIT 的 create 方法；插件无法创建或应答）；`confirmation.list` 只读、`confirmation.respond` 走变更分发。两者仅对已认证宿主会话开放（OpenUDS 连接先完成认证握手；未认证请求返回错误）。

| 命令 | 参数 | 说明 |
|------|------|------|
| `confirmation.list` | — | 只读，待确认列表见上表「目录查询（只读）」 |
| `confirmation.respond` | `{id, choice}` | 应答待确认。`choice` 必须在该确认的 choices allowlist（全局白名单 `approve`/`reject`/`later`/`confirm`/`cancel`）内；`later` 返回 `resolved:false,status:"deferred"` 并保留 pending；`approve`/`confirm` 返回 `status:"approved"`，`reject`/`cancel` 返回 `status:"rejected"`，并从 pending 移除。响应 `{id, choice, resolved, status, remaining_pending}`。未知 id、已处理 id、已过期分别返回 `CONFIRM_NOT_FOUND`、`CONFIRM_ALREADY_RESOLVED`、`CONFIRM_EXPIRED`；非法 choice 返回 `CONFIRM_INVALID_CHOICE`；参数缺失返回 `CONFIRM_INVALID_INPUT`。审计仅记录 id/kind/origin/action/choice 并写日志，不记录 title/body；不提供 `pmpd` 外部创建方法 |

### 运行时诊断

| 命令 | 参数 | 说明 |
|------|------|------|
| `runtime.status` | — | 运行时诊断 |
| `runtime.actors` | — | Actor 状态 |
| `runtime.persistence` | — | 持久化统计 |
| `runtime.phira` | — | Phira 客户端统计 |

### 目录查询（只读）

以下命令为只读 RPC，经 `core_service` 只读注册表分发（与 `room.list`/`server.status` 同一路径）；`pmp` 客户端与外部工具共用。

| 命令 | 参数 | 说明 |
|------|------|------|
| `capabilities` | — | 宿主能力目录：`capabilities::catalog_json()` 的 JSON 数组（每项含 `name`/`sensitive`/`description`/`wit_functions`，按 `name` 排序）；`pmp capabilities [--json]` 经此 RPC 查询 |
| `commands` | — | 控制台命令目录 `{commands: [{name, group, description, usage, audience, dangerous}]}`；来自 daemon `state.command_registry`，按 `name` 排序，`audience` 取 `primary`/`advanced`/`developer`；`dangerous` 为 additive 布尔字段（`exit`、`room close`、`kick`、`room kick`、`room force-move`、`ban`（含 `ban ip`）、`broadcast all`/`broadcast room`、`update apply`/`force`/`schedule`、`plugin remove`/`update`/`rollback` 为 `true`，只读/配置类命令为 `false`），供 `pmp` TUI 写模式确认危险命令；旧消费者忽略该字段即可；供 `pmp` TUI 命令面板/`Tab` 补全与外部工具使用 |
| `confirmation.list` | — | 待确认宿主确认（daemon 内存，不持久化）：`{confirmations: [{id, kind, origin, title, body_lines, choices: [{id, label, style}], created_at_ms, expires_at_ms, danger}], count}`；按创建时间排序；`title`/`body_lines` 已清洗为纯文本（无 ANSI/控制字符、限长），不包含服务端密钥；TTL 到期条目在列出前被清扫并记为自动拒绝；仅已认证宿主会话可调用（未认证返回错误） |

### 事件订阅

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
| `CONFIRM_INVALID_INPUT` | `confirmation.respond` 缺少/非法参数，或宿主确认创建校验失败 |
| `CONFIRM_INVALID_CHOICE` | choice 不在该确认 allowlist / 白名单内 |
| `CONFIRM_NOT_FOUND` | 未知待确认 id |
| `CONFIRM_EXPIRED` | 待确认已过 TTL（自动拒绝） |
| `CONFIRM_ALREADY_RESOLVED` | 待确认已被处理（响应携带已处理状态） |
| `CONFIRM_PROVIDER_ERROR` | 宿主注册的 provider 处理失败 |
| `CONFIRM_UNAVAILABLE` | 确认 broker 暂不可用（内部锁错误，不应常态出现） |

## 跨层命名对照（OpenUDS ↔ state-query / `api-call` ↔ WIT）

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

## 事件（PMP → 外部工具）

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

## 订阅模型

外部工具 可以精确控制想收的事件类型，避免不必要的数据传输：

```json
// 外部工具 订阅房间和轮次事件
{ "type": "subscribe", "event_types": ["room.*", "round.*"] }
// PMP 确认
{ "type": "subscribed", "active": ["room.*", "round.*"] }
```

通配符：`room.*` = 全部房间事件；`round.started` / `round.completed` 等 = 仅该单类型事件。

## 实现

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

## 配置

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
