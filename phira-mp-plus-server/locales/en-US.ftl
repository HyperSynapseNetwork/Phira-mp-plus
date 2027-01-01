
# ── Room Management ──

create-id-occupied = Room ID is occupied
join-game-ongoing = Game is ongoing
join-room-full = Room is full
join-room-locked = Room is locked
start-no-chart-selected = No chart selected
only-host-can-do = Only the host can do this
already-in-room = You're already in a room
room-not-found = Room not found
already-ready = You're already ready
not-ready = You're not ready yet
already-uploaded = You've already submitted your record
aborted = You've aborted the game
invalid-record = Invalid record record
repeated-authenticate = Repeated authentication request

# ── Session / Auth ──

auth-invalid-token = Invalid authentication token
auth-server-unreachable = Authentication server unreachable, please try again later
auth-banned = You have been banned from this server. Reason: { $reason }
auth-not-accepting = The server is temporarily not accepting new connections. Please try again later (existing users can still reconnect)
auth-banned-default-reason = Violation of server rules
auth-banned-ip-reason = IP address is banned
auth-cache-hit = Authentication cache hit for user { $user_id }
reconnect = Reconnecting...
no-room = Not in a room
invalid-state = Invalid room state

# ── CLI Messages ──

cli-plugin-not-found = Plugin '{ $name }' not found
cli-room-not-found = Room '{ $name }' not found
cli-user-not-found = User #{ $id } not found
cli-invalid-args = Invalid arguments. Usage: { $usage }
cli-command-not-found = Unknown command: { $name }
cli-plugin-enabled = Plugin '{ $name }' enabled
cli-plugin-disabled = Plugin '{ $name }' disabled
cli-plugin-reloaded = All plugins reloaded ({ $count } loaded)
cli-prefix = [CLI]
cli-chat-truncated = (Output truncated: { $total } lines total; see console/logs for full output)
cli-continuation-pending = Command deferred; the next command must start with --
cli-continuation-error = The previous command ended with --; the next command must start with --. Continuation cancelled.
cli-empty-command = Empty command

# ── Server Messages ──

server-shutting-down = Server is shutting down...
server-started = Server started on port { $port } (HTTP port { $http_port })
server-stats = Users: { $users } | Rooms: { $rooms } | Sessions: { $sessions } | Plugins: { $plugins }
join-room-banned = You are banned from this room

join-room-not-whitelisted = This room has a whitelist enabled and you are not on it

join-game-ongoing-warning = This room is in-game. Confirm again to join.
server-room-limit-reached = Server room limit reached (max { $limit })
room-creation-disabled = Room creation is currently disabled
admin-start-in-progress = Administrative start is already in progress
chat-disabled = Chat is disabled
already-authenticated = Already authenticated

# ── System messages (broadcast to clients) ──

user-became-host = { $name } became the host
host-transferred-to = Host transferred to { $name }
host-set-to-system = Host has been set to system
admin-started-game = The server has started the game. Please load the chart and ready up
game-start-failed-retry = Failed to start the game. Please ready up again to retry
result-summary = Results: { $passed }/{ $total } completed
result-prefix = [Results]
result-ranking-title = ▸ { $chart_name }
result-player-line = #{ $rank }. { $name }  { $score }pts  Acc { $accuracy }%  ±{ $std }ms{ $fc }{ $status }
result-detail-line =     Perfect:{ $perfect }  Good:{ $good }  Bad:{ $bad }  Miss:{ $miss }  MaxCombo:{ $max_combo }
result-aborted = DNF
result-fc = FC
result-continuation = Continued
result-overflow = … { $count } more player(s) not shown (see console/logs for full results)
kicked-by-admin = You have been kicked by the admin: { $reason }
room-closed-by-admin = Room has been closed by admin
user-kicked-from-room = User { $name } has been kicked from the room
user-moved-to-room = User { $name } has been moved to this room by admin
system-broadcast-prefix = [Broadcast]
room-broadcast-prefix = [Room Broadcast]
admin-message-prefix = [Admin Message]
system-prefix = [System]

# ── Welcome message ──

welcome-message =
    Welcome [user_name] to [server_name]! [player-count] player(s) online right now. Rooms starting with - are hidden; in-progress rooms can still be joined.
    You have played [playtime] here. Charts are loading, fingers crossed...
    --------------------------------------------------
    Playtime leaderboard: [top_playtime]
    --------------------------------------------------
    Active rooms: [active_rooms]
welcome-no-rooms = No active rooms
welcome-locked = locked
welcome-cycling = cycling
welcome-room-line = { $room }{ $flags }(Host:{ $host } [{ $players }/{ $max }])
welcome-playtime-value = { $hours }h
welcome-rank-line = #{ $rank } { $name }  { $hours }h
welcome-prefix = [Welcome]
welcome-greeting-night = It's late — take care and get some rest soon~
welcome-greeting-morning = Good morning! Hope today treats you well~
welcome-greeting-noon = Good day — don't forget to have lunch~
welcome-greeting-afternoon = Good afternoon! Time to relax with a few charts~
welcome-greeting-evening = Good evening, welcome back~
welcome-random-1 = Have a lovely chart today~
welcome-random-2 = Charts are loading, fingers crossed...
welcome-random-3 = Wishing you a great run every round~

# ── Chart info ──

chart-info-line = Charter:{ $charter }    Composer:{ $composer }    Difficulty: { $level }{ $rating }{ $updated }
chart-info-prefix = [Chart]
chart-rating =     Rating: { $rating }
chart-updated =     Chart updated: { $date }

# ── Room ban notice ──

room-ban-notice = You have been banned from this room
room-ban-notice-reason = You have been banned from this room: { $reason }
room-progress-notice = [Progress] [{ $bar }] { $percent }%    { $remaining } min left
room-progress-pending = [Progress] Chart duration is still loading; progress will update shortly
room-progress-unavailable = [Progress] Chart duration unavailable; progress is temporarily unavailable (you can still play)


# ── Phira retry notice ──

phira-retry-notice = Phira server connection is unstable, retrying for a smooth experience

# ── Error popups ──

error-permission-denied = Permission denied
error-command-rate-limited = Too many requests, try again later
already-aborted = Already aborted
invalid-room-id = Invalid room ID
user-not-in-room = You are not in this room
user-not-found-in-room = User not in room
round-start-failed = Round start failed
room-degraded = Room is recovering, try again later

# ── TUI confirmation modal ──

tui-confirm-title = Confirm command
tui-confirm-command = Command: { $command }
tui-confirm-impact-generic = This operation may be irreversible or affect many users.
tui-confirm-impact-exit = This will gracefully shut down the server and disconnect all players.
tui-confirm-impact-room-close = This dissolves the room and removes every player from it.
tui-confirm-impact-kick = This kicks the target user out immediately.
tui-confirm-impact-room-kick = This removes the target user from the room.
tui-confirm-impact-room-force-move = This forces the target user into the specified room.
tui-confirm-impact-ban = This bans the target user or IP; they cannot reconnect until unbanned.
tui-confirm-impact-broadcast-all = This broadcasts a message to every online user; it cannot be recalled.
tui-confirm-impact-broadcast-room = This broadcasts a message to everyone in the room; it cannot be recalled.
tui-confirm-impact-update-apply = This replaces the running binary and exits; your service manager or container must restart it.
tui-confirm-impact-update-force = This replaces the running binary immediately, skipping the online-player check, and then exits; your service manager or container must restart it.
tui-confirm-impact-update-schedule = This schedules an update; after players leave it replaces the binary and exits, and your service manager or container must restart it.
tui-confirm-impact-plugin-remove = This removes the plugin files and its data; non-interactive daemon prompts still require -y.
tui-confirm-impact-plugin-update = This installs the staged plugin update; new sensitive capabilities stay pending until approved.
tui-confirm-impact-plugin-rollback = This switches the plugin back to its previous backup version.
tui-confirm-choice-execute = Execute
tui-confirm-choice-cancel = Cancel
tui-confirm-choice-later = Later
tui-confirm-hint = Up/Down select  Enter confirm  Esc cancel  y/n shortcut
tui-confirm-cancelled = Cancelled: `{ $command }` was not executed
tui-palette-danger = [danger]

# ── Host confirmation (confirmation.list / respond) ──

confirm-choice-approve = Approve
confirm-choice-reject = Reject
confirm-choice-confirm = Confirm
tui-confirm-host-title = Pending confirmation
tui-confirm-pending-badge = [! pending { $count }]
tui-confirm-result = Handled: { $choice }
tui-confirm-error = Failed to handle confirmation: { $error }
tui-confirm-deferred = Deferred; confirmation stays pending
pmp-confirm-pending-notice = { $count } pending confirmation(s):
pmp-confirm-pending-item = - { $id } ({ $kind }): { $title }
pmp-confirm-pending-hint = use `pmp confirm list` / `pmp confirm approve <id>` / `pmp confirm reject <id>`
