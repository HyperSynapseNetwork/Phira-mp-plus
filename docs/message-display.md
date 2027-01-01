# 消息显示契约

本页说明 PMP 发给 Phira 客户端的系统聊天（`Message::Chat { user: 0, content }`）显示契约：前缀、触发点、范围、聊天历史回放、频率、长度、本地化键与去重策略。实现集中在 `phira-mp-plus-server/src/message_display.rs`；功能概览见[功能总览](features.md)，命令入口见[CLI 手册](cli.md)，协议消息定义见[协议参考](reference/protocol.md)。

## 1. 传输事实与客户端行为

- PMP 的系统消息统一使用 `Message::Chat { user: 0, content }`；玩家聊天使用真实用户 ID（`user: <uid>`）；协议系统事件使用各自的 `Message` 变体（`NewHost`、`GameStart`、`SelectChart`、`JoinRoom`、`LeaveRoom` 等）。
- 官方客户端把 `user: 0` 的 Chat 渲染为 `?：<content>` 的白色纯文本（`user_name(0)` 查不到真实用户名）；PMP 无法从服务端改变颜色、气泡或折叠。因此每条系统消息由内容自身的短前缀标识类型，且不使用真实用户 ID 冒充系统。
- 协议系统事件由客户端按本地化模板渲染为灰色行；PMP 不为真实用户房主变更、管理员开局追加重复 Chat（见 §3 的“系统消息”）。
- Chat 内容为纯文本：不携带 ANSI 转义/控制字符（统一清洗），不依赖客户端区分系统/用户。
- 真实用户房主变更（`NewHost` 指向真实用户）与管理员开局（`GameStart { user: 0 }`）由官方协议事件表达；只有系统房主（`NewHost { user: -1 }`）额外发一条 `[系统]` 说明聊天。
- 插件通过 `send_chat` 发送的内容按原样投递，PMP 不加前缀（插件应在内容中自标识，例如 `[插件名] ...`）。

## 2. 前缀表

前缀均由 Fluent 本地化键渲染（`zh-CN` / `en-US` / `zh-TW` 键集一致）；正文在统一 builder 中清洗并追加前缀。正文已经以同一前缀开头时不重复添加。

| 类别 | 前缀（zh-CN / en-US / zh-TW） | 本地化键 |
|---|---|---|
| 系统广播（`broadcast all`） | `[系统广播]` / `[Broadcast]` / `[系統廣播]` | `system-broadcast-prefix` |
| 房间广播（`broadcast room`） | `[房间广播]` / `[Room Broadcast]` / `[房間廣播]` | `room-broadcast-prefix` |
| 管理员消息（`broadcast user`） | `[管理员消息]` / `[Admin Message]` / `[管理員訊息]` | `admin-message-prefix` |
| 欢迎语 | `[欢迎]` / `[Welcome]` / `[歡迎]` | `welcome-prefix` |
| 谱面信息 | `[谱面]` / `[Chart]` / `[譜面]` | `chart-info-prefix` |
| 游玩进度 | `[进度]` / `[Progress]` / `[進度]` | 已包含在 `room-progress-*` 文案中 |
| 结算排行 | `[结算]` / `[Results]` / `[結算]` | `result-prefix`（续条同前缀） |
| 系统消息 | `[系统]` / `[System]` / `[系統]` | `system-prefix` |
| 管理 CLI 回显 | `[CLI]` | `cli-prefix` |

## 3. 各类消息契约

| 类别 | 触发 | 发送范围 | 进 `chat_history` / 回放 | 频率与上限 | 说明 |
|---|---|---|---|---|---|
| 欢迎语 | 认证成功后 | 单用户 | 否 | 每个连接一次（按配置的模板条数） | 首条非空消息带 `[欢迎] `；其余保持原样；`welcome.humanize` 与占位符规则见[配置参考](reference/config.md)。 |
| 谱面信息 | 选谱成功 | 房间内玩家与 monitor | 否 | 每用户每条选谱 1 条 | 前缀 + 谱师/曲师/难度/评分/更新日期；按用户语言渲染。 |
| 游玩进度 | 迟加入立即；之后每 30 秒 | 房间内订阅者 | 否 | 30 秒一次，直到轮次结束或离开 | 已含 `[进度]` 前缀。谱面时长 `Pending`/`Unavailable` 时每个用户对同一状态只提示一次，`Ready` 后恢复 30 秒进度。 |
| 结算排行 | 一轮结算且非赛事模式 | 房间内玩家与 monitor | 否 | 每用户最多 2 条多行 Chat | 标题 + 每位玩家两行（排行/分数/准确率/偏差/FC/状态 + Perfect/Good/Bad/Miss/MaxCombo）合并；每条 ≤20 行且 ≤1500 字符；超出拆为第二条（`[结算] 排行（续）` / `[Results] Continued` / `[結算] 排行（續）`），仍放不下时追加“另有 N 名玩家未显示”说明。赛事模式（`tournament`）抑制结算广播。 |
| 系统消息 | 房主设为系统、踢出房间、强制转移房间、管理员关房、服务器踢出/封禁、迟加入确认、开赛失败重试、Phira 重试通知、服务器关闭 | 对应房间/用户 | 否 | 事件触发 | 统一带 `[系统] `；官方 `NewHost`/`GameStart` 仍单独广播，不重复追加聊天。 |
| 管理 CLI 回显 | 管理员在房间名输入 `_<command>`，或在聊天输入 `/命令` | 发起管理员本人 | 否 | 每次命令最多 2 条 Chat | 首条为 `[CLI] > 命令`；输出聚合为一条（最多 20 行且 ≤1500 字符），超出追加本地化截断说明（含总行数，完整输出见控制台/日志）。`cli.execute`/`pmp exec` 的 512 行 API 上限保持不变。 |
| 系统广播 `broadcast all` | 管理 CLI 或 OpenUDS `broadcast.all` | 所有已连接用户 | 否 | 事件触发 | 按每个接收者语言渲染前缀；CLI 与 OpenUDS 使用同一 builder。 |
| 房间广播 `broadcast room` | 管理 CLI 或 OpenUDS `broadcast.room` | 房间内玩家与 monitor | 是（与发送内容一致，加入时回放） | 事件触发 | 前缀按房间首位接收成员的语言选择；发送给全房间的内容与写入 `chat_history` 的内容完全一致。 |
| 管理员消息 `broadcast user` | 管理 CLI 或 OpenUDS `broadcast.user` | 单个用户 | 否 | 事件触发 | 按目标用户语言渲染前缀；CLI 与 OpenUDS 使用同一 builder。 |
| 玩家聊天 | 客户端 `Chat`（`chat_enabled`） | 房间内成员 | 是（保留最近 50 条，加入时回放） | 每消息最多 200 字符；限速 10 突发、3/s | 客户端显示真实用户名 `name：content`。 |
| 插件 `send_chat` | 插件调用宿主 API | 指定用户或全体 | 否 | 由插件决定 | 内容原样投递，不添加 PMP 前缀；PMP 不强制改写。 |

## 4. 通用规则与去重策略

- 单条系统 Chat 目标上限约 1500 字符 / 20 行；结算按玩家块拆分且最多 2 条；CLI 输出聚合/截断。
- 所有系统内容先经统一清洗：去除 ANSI 转义与其他控制字符，保留换行/制表符用于多行布局。
- 未知谱面时长不重复刷屏：`Pending`/`Unavailable` 每个用户只提示一次；重复 30 秒 tick 不重发同一状态。
- 房主/开局去重：真实用户成为/转任房主只依赖官方 `NewHost`；管理员开局只依赖官方 `GameStart { user: 0 }`；系统房主保留一条 `[系统] 房主已设为系统`。
- Phira 重试通知统一使用 `phira-retry-notice` 本地化文案（默认语言为 en-US 的 `PHIRA_RETRY_NOTICE` 常量与此一致），并带 `[系统] ` 前缀。
- 聊天历史语义保持不变：只有玩家聊天与房间广播（`broadcast room`）进入 `chat_history` 并在加入时回放；欢迎/谱面/进度/结算/系统/CLI/全服广播/私信不进入历史。
- 不修改官方协议消息、`Message::Chat` 线格式或插件 `send_chat` 行为；`?：` 显示是官方客户端现状，本契约只优化内容、条数与频率。

## 5. 本地化键与验证

- 前缀键：`welcome-prefix`、`chart-info-prefix`、`result-prefix`、`system-prefix`、`cli-prefix`、`system-broadcast-prefix`、`room-broadcast-prefix`、`admin-message-prefix`。
- 相关键：`result-continuation`、`result-overflow`、`cli-chat-truncated`、`cli-continuation-pending`、`cli-continuation-error`、`cli-empty-command`、`room-progress-*`、`phira-retry-notice`。
- 三语（`zh-CN.ftl` / `en-US.ftl` / `zh-TW.ftl`）键集必须一致；`message_display` 纯函数测试与 `tests/message_display_tests.rs` 覆盖前缀/长度/拆分/清洗、结算合并与赛事抑制、广播历史一致性、CLI 摘要与历史 API 上限。
- 真实客户端手工冒烟建议在发布前按本页逐类核对 `?：` 下的可读性、换行与滚动；服务端契约测试不依赖官方客户端或网络。
