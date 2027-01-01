
# ── 房間管理 ──

create-id-occupied = 房間 ID 已被佔用
join-game-ongoing = 遊戲正在進行中
join-room-full = 房間已滿
join-room-locked = 房間已鎖定
start-no-chart-selected = 還沒有選擇譜面
only-host-can-do = 只有房主才能執行此操作
already-in-room = 你已經在房間中了
room-not-found = 房間不存在
already-ready = 你已準備
not-ready = 你還沒準備
already-uploaded = 你已經上傳過成績了
aborted = 你已中止遊戲
invalid-record = 無效的成績記錄
repeated-authenticate = 重複的認證請求

# ── 工作階段/驗證 ──

auth-invalid-token = 無效的認證令牌
auth-server-unreachable = 認證伺服器不可達，請稍後重試
auth-banned = 你已被此伺服器封禁。原因：{ $reason }

auth-not-accepting = 伺服器暫不接受新用戶連線，請稍後再試（已線上用戶重連不受影響）
auth-banned-default-reason = 違反伺服器規則
auth-banned-ip-reason = IP 位址已被封禁
auth-cache-hit = 認證快取命中，用戶 { $user_id }
reconnect = 重新連線中...
no-room = 不在房間中
invalid-state = 無效的房間狀態

# ── CLI 訊息 ──

cli-plugin-not-found = 插件 '{ $name }' 未找到
cli-room-not-found = 房間 '{ $name }' 未找到
cli-user-not-found = 用戶 #{ $id } 未找到
cli-invalid-args = 無效參數。用法：{ $usage }
cli-command-not-found = 未知命令：{ $name }
cli-plugin-enabled = 插件 '{ $name }' 已啟用
cli-plugin-disabled = 插件 '{ $name }' 已停用
cli-plugin-reloaded = 所有插件已重新載入（已載入 { $count } 個）
cli-prefix = [CLI]
cli-chat-truncated = （輸出過長，共 { $total } 行；完整輸出見控制台/日誌）
cli-continuation-pending = 已暫存續行；下一條命令需以 -- 開頭
cli-continuation-error = 上一條命令以 -- 結尾，下一條必須以 -- 開頭；已取消續行
cli-empty-command = 空指令

# ── 伺服器訊息 ──

server-shutting-down = 伺服器正在關閉...
server-started = 伺服器已在連接埠 { $port } 啟動（HTTP 連接埠 { $http_port }）
server-stats = 用戶：{ $users } | 房間：{ $rooms } | 會話：{ $sessions } | 插件：{ $plugins }
join-room-banned = 你已被此房間封禁

join-room-not-whitelisted = 此房間已開啟白名單，你不在允許列表中

join-game-ongoing-warning = 該房間遊戲進行中，請再次確認以加入
server-room-limit-reached = 伺服器房間數已達上限（最多 { $limit }）
room-creation-disabled = 暫不允許玩家建房
admin-start-in-progress = 管理員發起遊戲正在進行中
chat-disabled = 聊天功能已停用
already-authenticated = 已經認證過了

# ── 系統訊息（廣播給客戶端） ──

user-became-host = { $name } 成為了房主
host-transferred-to = 房主已轉移給 { $name }
host-set-to-system = 房主已設為系統
admin-started-game = 伺服器已發起遊戲，請加載譜面並點擊準備
game-start-failed-retry = 遊戲啟動失敗，請重新點擊準備重試
result-summary = 完成率：{ $passed }/{ $total } 已完成
result-prefix = [結算]
result-ranking-title = ▸ { $chart_name } 排行
result-player-line = #{ $rank }. { $name }  { $score }分  準確率 { $accuracy }%  ±{ $std }ms{ $fc }{ $status }
result-detail-line =     Perfect:{ $perfect }  Good:{ $good }  Bad:{ $bad }  Miss:{ $miss }  MaxCombo:{ $max_combo }
result-aborted = 放棄
result-fc = FC
result-continuation = 排行（續）
result-overflow = ……另有 { $count } 名玩家未顯示（完整結果見控制台/日誌）
kicked-by-admin = 你已被管理員踢出伺服器：{ $reason }
room-closed-by-admin = 房間已被管理員關閉
user-kicked-from-room = 用戶 { $name } 已被管理員踢出房間
user-moved-to-room = 用戶 { $name } 已被管理員強制轉移到本房間
system-broadcast-prefix = [系統廣播]
room-broadcast-prefix = [房間廣播]
admin-message-prefix = [管理員訊息]
system-prefix = [系統]

# ── 歡迎語 ──

welcome-message =
    歡迎 [user_name] 來到 [server_name]！目前線上 [player-count] 人。以 - 開頭的房間會被隱藏，遊戲中的房間也可以直接加入。
    你在這裡已經遊玩了 [playtime]。譜面載入中，少女祈禱中…
    --------------------------------------------------
    遊玩時間排行榜：[top_playtime]
    --------------------------------------------------
    活躍房間：[active_rooms]
welcome-no-rooms = 暫無房間
welcome-locked = 鎖定
welcome-cycling = 循環
welcome-room-line = { $room }{ $flags }(房主:{ $host } [{ $players }/{ $max }])
welcome-playtime-value = { $hours }h
welcome-rank-line = #{ $rank } { $name }  { $hours }h
welcome-prefix = [歡迎]
welcome-greeting-night = 夜深了，記得早點休息喔～
welcome-greeting-morning = 早安，今天也要元氣滿滿～
welcome-greeting-noon = 午安，記得好好吃飯～
welcome-greeting-afternoon = 下午好，來打幾首歌放鬆一下吧～
welcome-greeting-evening = 晚上好，歡迎回來～
welcome-random-1 = 今天也要開心地打歌喔～
welcome-random-2 = 譜面載入中，少女祈禱中…
welcome-random-3 = 願你的每一局都打出好成績～

# ── 譜面資訊 ──

chart-info-line = 譜師:{ $charter }    曲師:{ $composer }    難度: { $level }{ $rating }{ $updated }
chart-info-prefix = [譜面]
chart-rating =     評分: { $rating }
chart-updated =     譜面更新: { $date }

# ── 房間黑名單通知 ──

room-ban-notice = 你已被加入此房間的黑名單
room-ban-notice-reason = 你已被加入此房間的黑名單：{ $reason }
room-progress-notice = [進度] 遊玩進程:[{ $bar }]{ $percent }%    還剩{ $remaining }分鐘
room-progress-pending = [進度] 譜面時長解析中，稍後更新進度
room-progress-unavailable = [進度] 譜面時長解析失敗，進度暫不可用（仍可正常遊玩）


# ── Phira 重試通知 ──

phira-retry-notice = Phira伺服器連線不穩定，正在重試以確保你的流暢體驗

# ── 錯誤彈窗 ──

error-permission-denied = 權限不足，無法執行此操作
error-command-rate-limited = 操作過於頻繁，請稍後再試
already-aborted = 已棄權
invalid-room-id = 無效的房間 ID
user-not-in-room = 你不在這個房間裡
user-not-found-in-room = 該用戶不在房間裡
round-start-failed = 對局開始失敗
room-degraded = 房間正在恢復中，請稍後再試

# ── TUI 確認彈窗 ──

tui-confirm-title = 確認執行命令
tui-confirm-command = 命令：{ $command }
tui-confirm-impact-generic = 該操作可能不可撤銷或影響大量使用者。
tui-confirm-impact-exit = 將優雅關閉伺服器並中斷所有玩家的連線。
tui-confirm-impact-room-close = 將解散該房間並移出其中所有玩家。
tui-confirm-impact-kick = 將立即把目標使用者踢下線。
tui-confirm-impact-room-kick = 將把目標使用者移出該房間。
tui-confirm-impact-room-force-move = 將強制把目標使用者遷移到指定房間。
tui-confirm-impact-ban = 將封禁目標使用者或 IP，解封前無法重新連線。
tui-confirm-impact-broadcast-all = 將向所有線上使用者廣播訊息，發送後無法撤回。
tui-confirm-impact-broadcast-room = 將向該房間內所有使用者廣播訊息，發送後無法撤回。
tui-confirm-impact-update-apply = 將替換正在執行的程式並退出，需要由服務管理員或容器負責重啟。
tui-confirm-impact-update-force = 將略過線上玩家檢查立即替換正在執行的程式並退出，需要由服務管理員或容器負責重啟。
tui-confirm-impact-update-schedule = 將預約更新；玩家離開後替換程式並退出，需要由服務管理員或容器負責重啟。
tui-confirm-impact-plugin-remove = 將刪除外掛檔案及其資料；非互動環境下 daemon 仍要求 -y 才會真正刪除。
tui-confirm-impact-plugin-update = 將安裝暫存的外掛更新；新增敏感能力在批准前保持待審批。
tui-confirm-impact-plugin-rollback = 將把外掛切換到上一個備份版本。
tui-confirm-choice-execute = 執行
tui-confirm-choice-cancel = 取消
tui-confirm-choice-later = 稍後
tui-confirm-hint = ↑/↓ 選擇  Enter 確認  Esc 取消  y/n 快捷
tui-confirm-cancelled = 已取消：未執行 `{ $command }`
tui-palette-danger = [危險]

# ── 宿主待確認（confirmation.list / respond） ──

confirm-choice-approve = 批准
confirm-choice-reject = 拒絕
confirm-choice-confirm = 確認
tui-confirm-host-title = 待確認
tui-confirm-pending-badge = [! 待確認 { $count }]
tui-confirm-result = 已處理：{ $choice }
tui-confirm-error = 處理確認失敗：{ $error }
tui-confirm-deferred = 已稍後處理，待確認仍保留
pmp-confirm-pending-notice = 有 { $count } 條待確認：
pmp-confirm-pending-item = - { $id }（{ $kind }）：{ $title }
pmp-confirm-pending-hint = 用 `pmp confirm list` 查看，`pmp confirm approve <id>` / `pmp confirm reject <id>` 處理
