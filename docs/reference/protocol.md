# 协议命令（wire protocol）

> 本页列出 `phira-mp-common` 的 wire 协议枚举与语义（从[功能总览](../features.md)拆分；源码：`phira-mp/phira-mp-common/src/command.rs`，`PROTOCOL_VERSION` 见 `phira-mp/phira-mp-common/src/lib.rs` 与[版本策略](../versioning.md)）。

### 1.1 ClientCommand（客户端 → 服务器）
- **Ping**：心跳，服务器回 `Pong`
- **Authenticate { token: Varchar<32> }**：Phira 认证 token 登录（`/me` 校验 + PostgreSQL 持久化 + 认证屏障）
- **Chat { message: Varchar<200> }**：房间聊天，200 字符上限
- **Touches { frames }**：高频触控帧（fire-and-forget，不回复），坐标 f16 压缩
- **Judges { judges }**：判定事件流（Perfect/Good/Bad/Miss/HoldPerfect/HoldGood）
- **CreateRoom { id: RoomId }**：建房（20 字符，字母数字 + `-` `_`）
- **JoinRoom { id, monitor }**：加入房间；`monitor=true` 需专属 monitor 认证
- **LeaveRoom / LockRoom / CycleRoom**：离开 / 锁定 / 循环（后两者仅房主）
- **SelectChart { id }**：选谱（仅房主，需 SelectChart 状态）
- **RequestStart**：房主请求开赛（进入 WaitForReady）
- **Ready / CancelReady**：准备 / 取消准备
- **Played { id }**：提交游玩成绩（服务器按 record id 从 Phira API 拉取真实成绩并校验 player）
- **Abort**：对局弃权
- **ConsoleAuthenticate**：控制台客户端认证（权限受限）
- **RoomMonitorAuthenticate { key }**：房间 monitor 认证（派生密钥）
- **QueryRoomInfo**：查询全服房间列表（monitor/console 专用）
- **GameMonitorAuthenticate**：游戏 monitor 认证（负 user id 标识，可旁观看）

### 1.2 ServerCommand（服务器 → 客户端）
- `Pong`、`Authenticate`、`Chat`、`Touches`、`Judges`、`Message`、`ChangeState`、`ChangeHost`
- `CreateRoom/JoinRoom/OnJoinRoom/LeaveRoom/LockRoom/CycleRoom/SelectChart/RequestStart/Ready/CancelReady/Played/Abort`
- `RoomResponse`（房间 monitor 快照）、`RoomEvent`、`UserVisit`（通知 monitor 新用户上线）

### 1.3 Message（房间广播语义事件）
- `Chat`、`CreateRoom`、`JoinRoom`、`LeaveRoom`、`NewHost`、`SelectChart`、`GameStart`、`Ready`、`CancelReady`、`CancelGame`、`StartPlaying`、`Played`、`GameEnd`、`Abort`、`LockRoom`、`CycleRoom`

### 1.4 RoomState / RoomEvent
- `RoomState`：SelectingChart / WaitingForReady / Playing
- `RoomEvent`：CreateRoom / UpdateRoom / JoinRoom / LeaveRoom / **PlayerScore / StartRound**（对应 SSE 事件名）

---

