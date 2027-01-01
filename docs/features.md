# PMP 功能总览

> 以下内容梳理 PMP（Phira-mp-plus）在官方 [Phira-mp](https://github.com/TeamFlos/phira-mp) 基础上的主要新增功能与行为。
> 官方 Phira-mp 是基础多人游戏服务器（TCP 协议 + 房间 + 游玩轮次）。

---

## 一、协议命令

`phira-mp-common` 的 ClientCommand / ServerCommand / Message / RoomState / RoomEvent 枚举与语义见 [reference/protocol.md](reference/protocol.md)（源码：`phira-mp/phira-mp-common/src/command.rs`）。

---

## 二、房间 / 游玩语义

- **建房**：`max_rooms` 上限、`room_creation_enabled` 动态开关、ID 占用校验；房间 UUID；建房后异步扩展工作（事件、历史、插件）
- **加入**：会话类别区分（Normal/Console/Monitor，防绕过）；锁定/黑名单/满员/游戏状态校验
- **Playing 状态下加入**：首次提示「进行中加入确认」，确认后 `late_join` 加入进行中对局（异步 abort 旧对局）
- **游玩进度通知**：加入游玩中房间后立即推送一次 `[进度] 游玩进程:[进度条]XX%    还剩X.X分钟`（en-US 为 `[Progress] ...`、zh-TW 为 `[進度] ...`；进度条 20 格 + 百分比 + 剩余分钟，按谱面时长 + 游玩开始时间计算），之后每 30 秒推送一次，直到轮次结束或用户离开房间。谱面时长未就绪时：`Pending` 只提示一次 `[进度] 谱面时长解析中，稍后更新进度`，`Unavailable` 只提示一次 `[进度] 谱面时长解析失败，进度暂不可用（仍可正常游玩）`，之后不再重复；进入 `Ready` 后恢复 30 秒进度推送
- **加入后**：广播 OnJoinRoom + JoinRoom → JoinRoom(Ok)（完整快照+live）→ 回放聊天历史 → ChangeHost 补偿
- **离开**：房主离开随机转移；广播 LeaveRoom
- **锁定/循环**：仅房主，全员广播
- **选谱**：仅房主；从 Phira API 拉谱面元数据（谱面名/谱师/曲师/难度/评分/更新日期，失败回退 `#id`）；HTTP Range 下载 zip 内音频文件，按内容魔数分派解析谱面时长（MP3/OGG/Opus/FLAC/WAV；OGG/Opus 经前导 ID3/垃圾、多页、链式流、Opus pre_skip、首包跨页扫描，并与 lofty 交叉校验；zip 音频条目优先非 `preview`/`demo`，仅当无非 preview 条目时才回退 preview/demo；异常值经 5s–1h 合理性闸门拒绝并标记 `Unavailable` 回落 10000s 兜底；M4A 仅尝试 lofty 回落、未做真实样本验证；AAC/ADTS 不参与探测、`.aac` 条目不入选择，仅 `.aac` 音频的谱面回落 `Unavailable` + 10000s 兜底）——**谱面随时可能更新，不长期缓存**：每次选谱解析、写入 `RoomActorState` 的 `chart_duration`/`chart_duration_state`（房间级运行状态，非持久化配置），结算后释放，下轮重新解析；该时长用于**对局超时**计算（见下），未解析/解析中/失败时回退 10000s（≈2.8h，避免误导）；`room.info`/`room.list` 暴露只读运行时字段 `chart_duration_secs` 与 `chart_duration_state`（`pending`/`ready`/`unavailable`），CLI `room info` 与 TUI Rooms 行会显示（不进入持久化快照，见 [OpenUDS 参考](reference/openuds.md)）；**选谱后广播谱面信息**（`谱师:... 曲师:... 难度:AT Lv.15 评分:0.918 谱面更新:...`）
- **开赛**：`RequestStart`（房主）、管理员强开、`CancelStart`；全员 Ready / 强开 → Playing
- **准备倒计时**（默认 60s）：超时自动开赛，未 Ready 标记 aborted
- **对局超时**（默认 `playing_timeout_offset_secs`=60）：基础 deadline = **谱面时长 + offset**（时长来自选谱解析，未解析/解析中/失败时回退 10000s，避免提前强制放弃）；开赛后首个完成者将 deadline **顺延一个 offset**（给其余玩家追赶）；无论是否有人完成，到达 deadline 即 `force_end_playing`：**所有未完成且未 abort 的玩家标记 aborted → 结算**——即无人完成时到点全体 aborted 结算；该 deadline 由正常开赛（`set_playing_deadline`）与倒计时强开（`force_start_playing`）两条路径各自计算一次（双冗余）
- **结算**：全员完成/abort → PostgreSQL 单事务持久化 RoundCompleted（提交成功后确认）→ 广播 StartRound + **本地化结算排行**（成绩/准确率/std/FC/判定/弃权）→ GameEnd → 回 SelectChart。结算聊天合并为 `[结算]` 多行消息（标题 + 每位玩家两行；每条 ≤20 行且 ≤1500 字符，超长拆为最多 2 条并在第二条带 `[结算]` 续行前缀；再放不下时附“另有 N 名玩家未显示”说明；赛事模式仍抑制结算广播）
- **循环模式**：整局结束房主按用户列表轮转
- **房主管理**：`SetHost`、首个非 monitor 加入者成为房主、系统房主（host=-1）
- **消息显示去重（房主/开局）**：真实用户房主变更（`SetHost`、房主踢出、离开、`RemoveUser` 自动转移）只广播官方 `NewHost`，不再追加 `user-became-host`/`host-transferred-to` 系统聊天；管理员 `StartRoom` 只广播官方 `GameStart { user: 0 }`，不再追加 `admin-started-game` 聊天。**系统房主**（`NewHost { user: -1 }`）保留一条 `host-set-to-system` 说明聊天（官方 `NewHost` 无真实用户名可渲染）。官方客户端本地渲染对应的本地化提示；插件 `send_chat` 行为不变
- **系统消息显示契约**：系统聊天统一带短前缀（`[欢迎]`/`[谱面]`/`[进度]`/`[结算]`/`[系统]`/`[CLI]` 与广播 `[系统广播]`/`[房间广播]`/`[管理员消息]`，三语本地化、纯文本无 ANSI/控制字符）；详细触发/范围/历史回放/频率/长度与去重规则见[消息显示契约](message-display.md)
- **监视者**：房间 monitor（接收 RoomEvent/UserVisit）、游戏 monitor（实时 Touches/Judges）；绕过锁定/人数/状态门槛
- **隐藏房间**：`-` 前缀默认隐藏、`SetHidden` 动态切换；不出现在公开列表
- **持久空房间**：`create_empty_room`、`set_persistent_empty`；快照 debounce 500ms 持久化；启动恢复
- **赛事模式**（房间级配置 `tournament`，非全局）：开启后禁用 PMP 默认交互行为——准备倒计时自动开赛、全员 Ready 自动开赛、每轮结算广播、房主自动转移（离房/踢人均交还系统房主）、cycle 自动轮换、Playing 期 late-join 确认、聊天，全部交由外部编排（如 PPB，经 OpenUDS `room.set_tournament` 设置）。显式管理员/房主开始命令仍然可用，下一任房主由编排方通过 `SetHost` 指定
- **force-move**：绕过限制强移用户（RemoveUser→AddUser→广播→JoinRoom(Ok) critical flush→房主指派），失败回滚
- **踢人/关房**：`KickUser`、`CloseRoom`
- **degraded 标志**：Join 补偿失败置 true，阻塞新加入，CLI 清空
- **显示名**：后台从 Phira `/me` 刷新（并发闸门 8）
- **聊天历史**：内存保留最近 50 条，新成员回放
- **Ghost member 防护**：Join 中断派发补偿 remove_user；原子 BindAndSnapshot + room_seq cutover

---

## 三、会话 / 认证

- **认证状态机**：Authenticating → Auth(Ok) flush → ResponseFlushed → Gate 激活 → Active；`UserAuthenticated` 在 Active 之后异步提交 PostgreSQL（不阻塞握手）；每步失败回滚（清绑定/移除用户/补发补偿/关传输）
- **认证预算**（默认 5000ms）：覆盖 API + 重试 + 退避 + 最低响应时延 + flush
- **token 认证缓存**：SHA256(token) 缓存（上限 4096，LRU，重启恢复）；缓存命中跳过 `/me`
- **IP 封禁检查**：认证路径发 `Authenticate(Err(reason))`（不静默断连）
- **重连**：旧 Session + 代际捕获，新会话 Active 后才关旧连接（两阶段交接）；失败原子恢复旧绑定
- **代际**：`SessionBinding{generation, session}` 原子；`CommandOrigin` 绑定所有响应到发起会话，重连后旧命令不投递
- **断线**：`dangle_grace_secs` 宽限恢复；Playing 独立 `playing_reconnect_grace_secs`；代际守卫防竞态
- **每会话出站队列 + 认证屏障**：认证帧 flush 前缓冲（有界 256 事件/1MiB/8s）；cutover 剔除快照已含事件但不丢 Chat/语义
- **每会话业务命令邮箱**：`run_or_deadline` 区分 commit/response deadline；不确定结果 close_uncertain
- **命令权限**：Normal/Console/Monitor 权限区分，拒绝映射官方错误响应
- **速率限制**：Chat 10 突发、3/s；RoomOp 20 突发、6/s；Api 12 突发、3/s
- **会话容量**：`max_sessions`（4096）+ `max_pending_auth`（256）
- **欢迎语**：本地化欢迎消息（en-US/zh-CN/zh-TW **三语键集一致**，按用户语言渲染；**单文件配置** = `server_config.yml` 的 `welcome` 段，缺省回落内置国际化且随版本更新）。占位符含 `[user_name]`、`[user_id]`、`[server_name]`（未配置时回退 `Phira-mp+`）、`[player-count]`/`[players]`、`[playtime]`、`[playtime <id>]`、`[top_playtime]`（Top 10）、`[active_rooms]`（最多 10 个）、`[time]`（本地时间，`show_time=true` 时按 `welcome.time_format` 渲染）、`[greeting]`（按本地时段的内置问候：早/午/下午/晚/深夜，三语）、`[random]`（每次连接随机一句；优先 `welcome.random_messages[lang]`，缺省内置三语）。**人文化**：`welcome.humanize` 默认 `true`——某用户语言未配置 `messages`（回落内置默认欢迎语）时自动前置 `[greeting]`、末尾追加 `[random]`；该语言的自定义 `messages` 不自动装饰但可显式使用新占位符；`humanize: false` 恢复旧输出（按字面保留 `[greeting]`/`[random]`）。首条非空欢迎消息带本地化 `[欢迎]` 前缀（其余行保持原有独立消息）；欢迎语/聊天为纯文本、无 ANSI/动画；完整清单与规则见[配置参考](reference/config.md)的「欢迎语」与[消息显示契约](message-display.md)
- **登录统计**：`mp_user_visits`（幂等）、playtime 累计、login_count 对账

---

## 四、游戏内 CLI 命令

- **`_` 房间名快捷方式**：管理员在房间名输入框创建名为 `_<command>` 的房间执行 CLI：`_`→空格（`_room_info`→`room info`）、`__` 转义字面量；结果以本地化 `[CLI]` 前缀 Chat 回显：首条 `[CLI] > 命令`，输出聚合/截断为一条（最多 20 行且 ≤1500 字符，超出附本地化截断说明含总行数；完整输出仍见控制台/日志；`pmp exec`/OpenUDS `cli.execute` 的 512 行 API 上限不变）
- **多行续行**：命令 `--` 结尾暂存，下一条 `--` 开头续接
- 支持全部管理 CLI 命令

---

## 五、管理 CLI（`cli/`）

**核心/生命周期**：`exit`、`help`、`check-config`（含活跃会话/房间数）、`config reload`
**用户**：`users`、`kick`、`admin-id list/add/remove/set`
**封禁**：`ban [ip] <user_id|IP> [reason]`、`unban [ip]`、`banlist [ip]`、`ip-history`
**广播**：`broadcast all|room|user`（发送到客户端的 Chat 使用本地化前缀 `[系统广播]`/`[房间广播]`/`[管理员消息]`；房间广播写入 `chat_history` 的内容与发送内容一致；CLI 与 OpenUDS 共用同一构造）
**房间**：`rooms`、`room create-empty`、`room info`、`room start/ready/cancel/kick`、`room force-move`、`room close`、`room set <field>`（lock/cycle/hidden/persistent/degraded/host/chart-id/phira_api_endpoint/tournament/live）、`room history/rounds/round/uuid`、`room ban/unban/banlist`、`room whitelist add/remove/list/clear`
**插件**：`plugin list/enable/disable/remove/reload/info/call`（WASM 插件可动态注册 CLI 命令）
**宿主确认（`confirmation.*`）**：daemon 内存维护宿主待确认（当前内置 `host_action`；配对 `uds_pair` 与插件更新 `plugin_update` 的 provider 预留给后续功能，本次不创建），只读 `confirmation.list` 与变更 `confirmation.respond` 仅对已认证宿主会话开放；仅 host 内部代码可创建（无 OpenUDS/WIT create、插件不可创建/应答），进入 capabilities/WIT 的列表不变。确认含 `id/kind/origin/title/body_lines/choices(allowlist approve/reject/later/confirm/cancel)/created_at_ms/expires_at_ms/danger`；text 经纯文本清洗与限长，TTL 到期在下次清扫时自动拒绝并记审计（默认 60s，范围 10ms–1h）；`later` 保留 pending，未知/已处理/过期应答分别返回明确错误码；审计只记 id/kind/origin/action/choice，不记 title/body（避免未来配对码写入日志）。TUI attach 先拉一次并约 1s 轮询，badge `[! 待确认 N]` + 通用 modal 排队应答（`↑/↓`/`Enter`/`y/n`/`Esc=later`），旧 daemon 无该命令时忽略；`--plain`/非 TTY 仅在 attach 时打印待确认摘要与 `pmp confirm` 提示；`pmp confirm list|approve|reject [--json]` 非交互处理。
**危险命令确认（TUI）**：`CommandSpec.dangerous` 标记 `exit`、`room close`、`kick`、`room kick`、`room force-move`、`ban`（含 `ban ip`）、`broadcast all`/`broadcast room`、`update apply/force/schedule`、`plugin remove/update/rollback`，经 `commands` RPC 的 additive `dangerous` 字段下发；`pmp` TUI 写模式执行前弹出确认 modal（命令与影响摘要、默认取消、`↑/↓` 选择、`Enter` 确认、`Esc` 取消不执行、`y/n` 快捷，取消后焦点回到输入并保留命令；完整 TUI 居中 overlay，保守终端内联 panel，`[danger]` 标记在命令面板），确认后才 `cli.execute`；只读模式不弹不执行；`pmp exec` 与 `--plain` 行式保持显式调用不二次确认（非交互绝不读 stdin）；`config reload`/`room set`/`room ready/start`/`admin-id`/`unban`/`broadcast user`/`detach`/`logout` 不标记；插件命令语义与 `-y` 行为不变。
**扩展**：`extension list/get`
**杂项**：`roomcreation on|off`
> `roomcreation` / `connections` 是**运行时开关**（config reload 不重置，YAML 对应项仅启动时生效）——语义统一：运行时开关 = reload 免疫。`update auto` 不是 reload 免疫：它同时写 `live_config.auto_update.enabled`，`config reload` 会按 YAML 重新应用。
**基准**：`benchmark run <fixed|ramp>`（进程内沙箱压测：独立内存 users/rooms/插件/事件总线/round store 与配额，生产用户、房间、PostgreSQL、插件零污染；详见 cli.md）
**运行时**：`runtime`（一次打印 registry/phira/events/schema/persistence/latency 全部分区）

---

## 六、HTTP / SSE / WebSocket（`plugin_http.rs`）

监听 `http_port`（默认 12347）；可选 `trusted_forwarded_http_port`
- **GET /health/live**：进程存活探针；不访问 PostgreSQL 或持久化 worker
- **GET /health/ready**：就绪探针；supervisor degraded、优雅停机、持久化 worker 降级（权威事件写入失败尚未恢复）/已关闭、PostgreSQL 不可用 → 503；PostgreSQL 探针结果缓存 1s
- **GET /api/events**：SSE 主事件流（15s keep-alive；ready + 房间事件）
- **GET /api/ws**：WebSocket（二进制帧承载 SseEvent）
- **ANY /{path} catch-all**：插件动态注册路由（路径参数、JSON body 转发）
- **插件 SSE 流**：`sse.register_stream` + `sse:translate` 回调

---

## 七、插件 / WASM

- **PluginEvent（11 种）**：UserConnect/UserDisconnect/RoomCreate/RoomJoin/RoomLeave/RoomModify/GameStart/GameEnd/PlayerTouches/PlayerJudges/RoundComplete（可靠投递有界队列）
- **WIT 世界 `phira-plugin-v3`**：导出 `init`/`get-info`/`cleanup`/`on-event`/`on-api`（WIT 标识符统一 kebab-case）
- **宿主 API（按能力门控）**：
  - `phira-host`：`log`、`generate-uuid`、`current-time-ms`、`api-call`、`send-chat`、`http-request`（SSRF 防护）
  - `phira-query`：`get-user`、`get-user-extra`、`set-user-extra`、`get-room`、`get-room-extra`、`list-rooms`、`list-online-users`、`is-user-online`
  - `phira-room-mgmt`：`create-empty-room`、`kick-from-room`、`transfer-host`、`set-host`、`set-room-lock`、`set-room-hidden`、`set-room-tournament`、`set-room-live`、`close-room`、`set-room-phira-api-endpoint`
  - `phira-user-mgmt`：`kick-user`、`ban-user`、`unban-user`、`get-ban-list`、`is-banned`
  - `phira-messaging`：`send-to-user`、`send-to-room`、`send-to-all`
  - `phira-persistence`：`query-events`、`query-room-snapshots`、`query-touches`、`query-judges`、`get-playtime`、`top-playtime`
  - `phira-admin`、`phira-config`、`phira-crypto`（对称节点 MAC，见[插件 API 参考](reference/plugin-api.md)）、`phira-timer`、`phira-tcp`（连接/监听/收发）、`phira-room-state`、`phira-handler`、`phira-runtime`
- **通用 `api-call`（Rust 绑定 `api_call`）/ `ServerStateQuery`**：约 60+ 方法名（http.register_route、sse.register_stream、rooms.history、rooms.chat_history 等）
- **能力清单**：（16 个可声明能力）单一源为 `phira-mp-plus-server/src/capabilities/mod.rs`；能力声明解析顺序：wasm 内嵌 `pmp-manifest` custom section → 同级 manifest v2（`<stem>.manifest.json`）内联 `capabilities` → 旧 `.capabilities.json` sidecar → 默认授予；未知能力拒绝加载
- **插件更新与审批**：`plugin update --file <wasm> --sha256 <hex>` 本地安装并校验；新增敏感能力进入待审批（旧版继续服务），`plugin approve` / `plugin reject`；保留最近 3 个备份版本，`plugin rollback` / `plugin versions`；能力审批与回滚命令已登记进命令注册表
- **WasmRuntimeConfig**：内存 64MB、fuel、栈 2MB、HTTP 超时、并发 8、队列 2048、调用超时 2s、init 超时 10s
- **插件状态**：Loaded/Enabled/Disabled/Error(quarantined)

---

## 八、持久化（`persistence/`）

- **PostgreSQL 事务权威**：权威事件（认证/离线/断连/轮次结算/房间快照）在单个 PostgreSQL 事务提交成功后才 ACK 调用方；失败返回错误并使就绪探针降级；非权威审计/统计事件 best-effort，队列满/失败时丢弃并计数。无本地 WAL/DLQ（遗留工件 fail-closed，除非 `--ignore-legacy-wal`）。
- **内嵌 PostgreSQL（默认）**：未配置外部 `database_url`/`PM_DATABASE_URL` 时，由 `pmpd` 通过系统 PostgreSQL 服务端二进制（`initdb`/`pg_ctl`/`createdb`）管理仅监听 `127.0.0.1` 的本地集群（默认 `data/postgres`、Unix `0700`、非 root、首次自动 initdb/createdb、停机 `pg_ctl stop -m fast`）；显式外部 URL 优先并兼容已有外部部署；`embedded_postgres.enabled: false` + 无外部 URL 时 fail-closed。不新增 Rust 依赖。
- **Touch/Judge 用户数据**：`HighFrequencyWriter` 批量写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`（保留、不停写；停机 flush 并核对 accepted/committed/dropped/pending）。
- **保留与恢复**：`table_retention` 按表白名单清理；启动恢复依次做 Schema 校验、遗留工件检查、未完成轮次 abort、持久房间恢复、playtime 清理。
- 写入顺序/确认语义、默认内嵌 PostgreSQL 与启动恢复步骤、22 张表清单见[持久化与数据一致性](development/persistence.md)与[数据存储总览](development/data-model.md)；内嵌 PG 的默认行为、外部 PostgreSQL 可选方案与升级步骤见[部署与运维](deployment.md)。

---

## 九、网络（PROXY 协议等）

- **PROXY 协议 v1/v2**：v1 文本、v2 二进制（12 字节签名）；`TcpStream::peek` 非消费读取（非 PROXY 直连零消耗）；超时 3s
- **可信 CIDR（proxy_allow_cidr）**：可信代理解析真实 IP；真实 IP 独立限流 + 用于认证/封禁
- **转发头 HTTP 监听**：`trusted_forwarded_http_port` 信任 `X-Forwarded-For`
- **TCP accept**：零协议读（慢/恶意连接不阻塞）；session_gate(4096) + pre_auth_gate(256)；Active 发布屏障
- **断连处理**：banned 用户先发本地化封禁原因再断连；管理员踢人串行化 + 补偿

---

## 十、配置项

全部字段、默认值、示例与分组说明见[配置参考](reference/config.md)（机器可读定义：[operations/config-schema.json](operations/config-schema.json)；模板：根 `server_config.yml`）。覆盖顺序：YAML < 环境变量（`PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）< CLI 参数。

---

## 十一、可观测性

- **ProtocolTrace 全局计数器**：请求/响应时序、认证屏障、慢路径；**生产目标为 0**：silent_response_paths/late_commit/commit_without_response/compat_queue_drop/stale_commit_prevented/gate_control_overflow/critical_compat_drop
- **延迟直方图**：9 桶（1/5/10/50/100/500/1000/5000ms）
- **`runtime` CLI**：一次输出全部诊断分区，其中 latency 分区包含响应延迟（命令收到→响应）与**握手延迟**（收到认证→AuthOK 发出）两个直方图
- **EventBus / RoomCommandGateway / PersistenceWorker 统计**：队列/延迟/计数
- **日志**：每小时滚动 + stdout + OpenUDS（`pmp` 客户端/TUI 订阅）；JSON 结构化；脱敏（token/password）
- **supervisor actor**：后台任务健康检查；critical 任务退出 → degraded；有序关机

---

## 十二、本地化（`l10n.rs`、`locales/`）

- **语言**：en-US / zh-CN / zh-TW（三语键集一致）
- Fluent `.ftl`，`set_use_isolating(false)` 去双向隔离字符
- **key 分类**：房间管理/会话认证/CLI/服务器/系统广播
- **语言来源**：Phira `/me` 的 language 字段；task-local `LANGUAGE` 作用域

---

## 十三、性能 / 其它

- **高频遥测**：Touch/Judge 独立通道批量写 PG；慢 monitor 有界 broadcast 不阻塞热路径
- **基准测试**：进程内沙箱压测（两模式：fixed 维持会话/游玩房间上限、ramp 加压直到 CPU/RAM 触顶）；独立 `PlusServerState`（负数虚拟用户 + `__pmp_bench_` 房间、独立 mailbox/配额/round store/EventBus/SSE、空插件管理器、no-op 持久化），生产 `state.users` / `state.rooms` / PostgreSQL / 插件零污染，结束或取消后沙箱清空；一次性入口为无界面 JSON 输出（`pmpd benchmark run ... --output json --headless`）；报告指标（会话/房间/CPU/RSS/速率）
- **OpenUDS（本地控制面：Unix UDS / Windows Named Pipe）**：唯一本地控制面，默认启用；Unix 路径 `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock`（0700/0600 + 同 UID `SO_PEERCRED`）；Windows 命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`（默认管道 ACL + `PIPE_REJECT_REMOTE_CLIENTS` + 客户端进程 token 校验：同用户或 Administrators）；命令（room/player/server/broadcast/plugin/runtime）+ 事件流（user.online/offline、room.*、round.*、touches/judges/logs）；`pmpd` 为 headless 守护进程，`pmp` 客户端（TUI/CLI）经 OpenUDS 连接；只读 `commands` 目录每项含 `name`/`group`/`description`/`usage`/`audience` 与 additive 的 `dangerous: bool`（TUI 写模式据此确认危险命令）；只读 `confirmation.list` + 变更 `confirmation.respond` 供已认证宿主处理待确认（插件不可达、不进入 capabilities/WIT）；Windows 服务模式由 `pmpd --service` 托管（SCM）
- **备份/恢复**（pmp-admin）：backup create/verify/restore（config、extensions、plugins、PostgreSQL dump、SHA-256 manifest）；restore 默认拒绝覆盖与运行中恢复
- **ServerStats / Web 快照**：房间/用户富快照（状态、ready/finished/aborted、当前轮、历史）

---

## 十四、自动更新

自动更新默认关闭；`update check/apply/force/schedule/cancel/auto` 命令与 systemd/容器限制见[CLI 手册](cli.md)与[部署与运维](deployment.md)的「自动更新（`auto_update`）」一节。替换后进程以退出码 10 退出、不自行拉起；容器/systemd/只读目录 fail-closed 拒绝自替换。

---

## 十五、数据存储总览

房间/用户内存数据、22 张 PostgreSQL 表与保留/隐私边界见[数据存储总览](development/data-model.md)。

---

## 部署差异（相对官方）

| 项 | 官方 | PMP |
|---|---|---|
| 数据库 | 无 | PostgreSQL（默认内嵌 `embedded_postgres` 子进程；外部 `database_url`/`PM_DATABASE_URL` 可选且优先） |
| 持久化文件 | 无 | `data/`（扩展数据、管理员/更新/插件辅助文件；权威数据在 PostgreSQL） |
| 插件 | 无 | `plugins/`（WASM） |
| 端口 | 游戏端口 | 游戏 + HTTP 双端口 + OpenUDS |
| 依赖 | 仅 Rust | PostgreSQL（默认内嵌模式使用系统 PostgreSQL 服务端二进制，无需单独建库） |
