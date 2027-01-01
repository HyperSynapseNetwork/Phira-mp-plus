
# ── 房间管理 ──

create-id-occupied = 房间 ID 已被占用
join-game-ongoing = 游戏正在进行中
join-room-full = 房间已满
join-room-locked = 房间已锁定
start-no-chart-selected = 还没有选择谱面
only-host-can-do = 只有房主才能执行此操作
already-in-room = 你已经在房间中了
room-not-found = 房间不存在
already-ready = 你已准备
not-ready = 你还没准备
already-uploaded = 你已经上传过成绩了
aborted = 你已中止游戏
invalid-record = 无效的成绩记录
repeated-authenticate = 重复的认证请求

# ── 会话/认证 ──

auth-invalid-token = 无效的认证令牌
auth-server-unreachable = 认证服务器不可达，请稍后重试
auth-banned = 你已被此服务器封禁。原因：{ $reason }

auth-not-accepting = 服务器暂不接受新用户连接，请稍后再试（已在线用户重连不受影响）
auth-banned-default-reason = 违反服务器规则
auth-banned-ip-reason = IP 地址被封禁
auth-cache-hit = 认证缓存命中，用户 { $user_id }
reconnect = 重新连接中...
no-room = 不在房间中
invalid-state = 无效的房间状态

# ── CLI 消息 ──

cli-plugin-not-found = 插件 '{ $name }' 未找到
cli-room-not-found = 房间 '{ $name }' 未找到
cli-user-not-found = 用户 #{ $id } 未找到
cli-invalid-args = 无效参数。用法：{ $usage }
cli-command-not-found = 未知命令：{ $name }
cli-plugin-enabled = 插件 '{ $name }' 已启用
cli-plugin-disabled = 插件 '{ $name }' 已禁用
cli-plugin-reloaded = 所有插件已重新加载（已加载 { $count } 个）
cli-prefix = [CLI]
cli-chat-truncated = （输出过长，共 { $total } 行；完整输出见控制台/日志）
cli-continuation-pending = 已暂存续行；下一条命令需以 -- 开头
cli-continuation-error = 上一条命令以 -- 结尾，下一条必须以 -- 开头；已取消续行
cli-empty-command = 空命令

# ── 服务器消息 ──

server-shutting-down = 服务器正在关闭...
server-started = 服务器已在端口 { $port } 启动（HTTP 端口 { $http_port }）
server-stats = 用户：{ $users } | 房间：{ $rooms } | 会话：{ $sessions } | 插件：{ $plugins }
join-room-banned = 你已被此房间封禁

join-room-not-whitelisted = 该房间已开启白名单，你不在允许列表中

join-game-ongoing-warning = 该房间游戏进行中，请再次确认以加入
server-room-limit-reached = 服务器房间数已达上限（最多 { $limit }）
room-creation-disabled = 暂不允许玩家建房
admin-start-in-progress = 管理员发起游戏正在进行中
chat-disabled = 聊天功能已禁用
already-authenticated = 已经认证过了

# ── 系统消息（广播给客户端） ──

user-became-host = { $name } 成为了房主
host-transferred-to = 房主已转移给 { $name }
host-set-to-system = 房主已设为系统
admin-started-game = 服务器已发起游戏，请加载谱面并点击准备
game-start-failed-retry = 游戏启动失败，请重新点击准备重试
result-summary = 完成率：{ $passed }/{ $total } 已完成
result-prefix = [结算]
result-ranking-title = ▸ { $chart_name } 排行
result-player-line = #{ $rank }. { $name }  { $score }分  准确率 { $accuracy }%  ±{ $std }ms{ $fc }{ $status }
result-detail-line =     Perfect:{ $perfect }  Good:{ $good }  Bad:{ $bad }  Miss:{ $miss }  MaxCombo:{ $max_combo }
result-aborted = 放弃
result-fc = FC
result-continuation = 排行（续）
result-overflow = ……另有 { $count } 名玩家未显示（完整结果见控制台/日志）
kicked-by-admin = 你已被管理员踢出服务器：{ $reason }
room-closed-by-admin = 房间已被管理员关闭
user-kicked-from-room = 用户 { $name } 已被管理员踢出房间
user-moved-to-room = 用户 { $name } 已被管理员强制转移到本房间
system-broadcast-prefix = [系统广播]
room-broadcast-prefix = [房间广播]
admin-message-prefix = [管理员消息]
system-prefix = [系统]

# ── 欢迎语 ──

welcome-message =
    欢迎 [user_name] 来到 [server_name]！当前在线 [player-count] 人。以 - 开头的房间会被隐藏，游戏中的房间也可以直接加入。
    你在这里已经游玩了 [playtime]。谱面加载中，少女祈祷中…
    --------------------------------------------------
    游玩时间排行榜：[top_playtime]
    --------------------------------------------------
    活跃房间：[active_rooms]
welcome-no-rooms = 暂无房间
welcome-locked = 锁定
welcome-cycling = 循环
welcome-room-line = { $room }{ $flags }(房主:{ $host } [{ $players }/{ $max }])
welcome-playtime-value = { $hours }h
welcome-rank-line = #{ $rank } { $name }  { $hours }h
welcome-prefix = [欢迎]
welcome-greeting-night = 夜深了，注意休息，别熬太晚哦～
welcome-greeting-morning = 早上好，今天也要元气满满～
welcome-greeting-noon = 中午好，记得好好吃饭～
welcome-greeting-afternoon = 下午好，来打几首歌放松一下吧～
welcome-greeting-evening = 晚上好，欢迎回来～
welcome-random-1 = 今天也要开心地打歌哦～
welcome-random-2 = 谱面加载中，少女祈祷中…
welcome-random-3 = 愿你的每一局都打出好成绩～

# ── 谱面信息 ──

chart-info-line = 谱师:{ $charter }    曲师:{ $composer }    难度: { $level }{ $rating }{ $updated }
chart-info-prefix = [谱面]
chart-rating =     评分: { $rating }
chart-updated =     谱面更新: { $date }

# ── 房间黑名单通知 ──

room-ban-notice = 你已被加入该房间的黑名单
room-ban-notice-reason = 你已被加入该房间的黑名单：{ $reason }
room-progress-notice = [进度] 游玩进程:[{ $bar }]{ $percent }%    还剩{ $remaining }分钟
room-progress-pending = [进度] 谱面时长解析中，稍后更新进度
room-progress-unavailable = [进度] 谱面时长解析失败，进度暂不可用（仍可正常游玩）


# ── Phira 重试通知 ──

phira-retry-notice = Phira服务器连接不稳定，正在重试以确保你的流畅体验

# ── 错误弹窗 ──

error-permission-denied = 权限不足，无法执行此操作
error-command-rate-limited = 操作过于频繁，请稍后再试
already-aborted = 已放弃
invalid-room-id = 无效的房间 ID
user-not-in-room = 你不在这个房间里
user-not-found-in-room = 该用户不在房间里
round-start-failed = 对局开始失败
room-degraded = 房间正在恢复中，请稍后再试

# ── TUI 确认弹窗 ──

tui-confirm-title = 确认执行命令
tui-confirm-command = 命令：{ $command }
tui-confirm-impact-generic = 该操作可能不可撤销或影响大量用户。
tui-confirm-impact-exit = 将优雅关闭服务器并断开所有玩家的连接。
tui-confirm-impact-room-close = 将解散该房间并移出其中所有玩家。
tui-confirm-impact-kick = 将立即把目标用户踢下线。
tui-confirm-impact-room-kick = 将把目标用户移出该房间。
tui-confirm-impact-room-force-move = 将强制把目标用户迁移到指定房间。
tui-confirm-impact-ban = 将封禁目标用户或 IP，解封前无法重新连接。
tui-confirm-impact-broadcast-all = 将向所有在线用户广播消息，发送后无法撤回。
tui-confirm-impact-broadcast-room = 将向该房间内所有用户广播消息，发送后无法撤回。
tui-confirm-impact-update-apply = 将替换正在运行的程序并退出，需要由服务管理器或容器负责重启。
tui-confirm-impact-update-force = 将跳过在线玩家检查立即替换正在运行的程序并退出，需要由服务管理器或容器负责重启。
tui-confirm-impact-update-schedule = 将预约更新；玩家离开后替换程序并退出，需要由服务管理器或容器负责重启。
tui-confirm-impact-plugin-remove = 将删除插件文件及其数据；非交互环境下 daemon 仍要求 -y 才会真正删除。
tui-confirm-impact-plugin-update = 将安装暂存的插件更新；新增敏感能力在批准前保持待审批。
tui-confirm-impact-plugin-rollback = 将把插件切换到上一个备份版本。
tui-confirm-choice-execute = 执行
tui-confirm-choice-cancel = 取消
tui-confirm-choice-later = 稍后
tui-confirm-hint = ↑/↓ 选择  Enter 确认  Esc 取消  y/n 快捷
tui-confirm-cancelled = 已取消：未执行 `{ $command }`
tui-palette-danger = [危险]

# ── 宿主待确认（confirmation.list / respond） ──

confirm-choice-approve = 批准
confirm-choice-reject = 拒绝
confirm-choice-confirm = 确认
tui-confirm-host-title = 待确认
tui-confirm-pending-badge = [! 待确认 { $count }]
tui-confirm-result = 已处理：{ $choice }
tui-confirm-error = 处理确认失败：{ $error }
tui-confirm-deferred = 已稍后处理，待确认仍保留
pmp-confirm-pending-notice = 有 { $count } 条待确认：
pmp-confirm-pending-item = - { $id }（{ $kind }）：{ $title }
pmp-confirm-pending-hint = 用 `pmp confirm list` 查看，`pmp confirm approve <id>` / `pmp confirm reject <id>` 处理
