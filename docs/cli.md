---

# Phira-mp+ 守护进程与客户端文档

## 守护进程 `pmpd`

`pmpd` 是无控制台（headless）服务端：OpenUDS 是唯一的本地控制面，TUI/管理控制台由独立客户端 `pmp` 提供。

```
pmpd [OPTIONS]

  -p, --port <PORT>          覆盖 TCP 监听端口（内置默认 12346）
  -d, --plugins-dir <DIR>    覆盖 WASM 插件目录（内置默认 "plugins"）
  -e, --ext-file <FILE>      覆盖扩展数据文件（内置默认 "data/extensions.json"）
  -l, --log-file <NAME>      日志文件基础名称 [默认: "pmpd"]
  -m, --monitor <IDS>...     覆盖允许旁观的用户 ID
      --http-port <PORT>     覆盖 HTTP/SSE 端口（内置默认 12347）
      --forwarded-http-port <PORT>  可信转发头兼容端口（不是 PROXY v1/v2；内置默认 0）
  -c, --config <FILE>        YAML 配置文件路径 [默认: "server_config.yml"]
      --work-dir <DIR>       相对 data/plugins/log 路径的工作目录（在加载配置前切换；适
                              用于 Windows 服务等无 WorkingDirectory 的托管方式）
      --service              Windows only：由 Windows Service Control Manager 启动（服务模式）
      --ignore-legacy-wal    忽略旧版本遗留的未清空 WAL/dead-letter 文件并继续启动（文件不重放、不删除）
      --check-config         离线校验配置：打印脱敏生效摘要（按 necessary/main/side 分组，necessary 段首行含 database_mode 生效模式与来源标注）、警告与错误后退出（0=合法，1=非法）
      --init-config [PATH]   输出（省略 PATH）或写入（PATH）可通过 --check-config 的配置模板；默认内嵌 PostgreSQL 模板，--external 生成外部 PostgreSQL 模板
      --embedded             与 --init-config 连用：生成内嵌 PostgreSQL 模板（已是默认；保留兼容旧脚本；PATH 需紧跟 --init-config）
      --external             与 --init-config 连用：生成外部 PostgreSQL 模板（可选/大服方案；含占位 database_url 且显式关闭 embedded_postgres）
      --force                与 --init-config PATH 连用：覆盖已存在的配置文件
  -h, --help                 显示帮助信息
  -V, --version              显示版本号
```

配置加载规则：默认读取 `server_config.yml`，也可通过 `--config <FILE>` 指定；只有显式提供的命令行参数才覆盖 YAML。配置文件存在但解析或校验失败时服务端拒绝启动；首次启动且配置文件不存在时会生成默认内嵌 PostgreSQL 模板并打印下一步，然后以非零退出（按提示校验/启动后再运行，不会带着空数据库继续启动）。默认数据库为内嵌 PostgreSQL 子进程：未设置外部 `database_url`/`PM_DATABASE_URL` 时自动使用；显式外部 URL 优先并兼容已有外部部署；`embedded_postgres.enabled: false` 且无外部 URL 时 fail-closed。`RUST_LOG`、`NO_COLOR` 等环境变量只影响日志或终端显示。完整配置说明见 [reference/config.md](reference/config.md)。

- `pmpd` 不启动进程内 TUI/控制台；`--no-cli` 已移除，`cli_enabled` 仅为旧配置兼容字段（保留但不再影响启动行为）。
- 配置校验与模板生成：`pmpd --check-config` 离线校验（不启动服务、不连数据库、不写文件），按 `necessary`/`main`/`side` 打印脱敏生效摘要与来源（`[default]`/`[yaml]`/`[env:...]`/`[cli:...]`、`database_mode = embedded|external|none`；`none` 表示未配置数据库，随后校验失败退出 `1`）及警告；退出码 `0`=合法、`1`=非法。`pmpd --init-config [PATH]` 无 `PATH` 打印模板、有 `PATH` 写入并校验（已存在需 `--force`）；默认生成内嵌 PostgreSQL 模板，`--external` 生成外部 PostgreSQL 模板，`--embedded` 保留兼容（内嵌已是默认）。参数顺序：`pmpd --init-config <path> --external`；`pmpd --init-config --external` 会把外部模板打印到 stdout。`--check-config` 与 `--init-config` 互斥，`--embedded` 与 `--external` 互斥（用法错误以退出码 `2` 结束）。详见[配置参考](reference/config.md)的「离线校验与模板生成」。
- `openuds` 默认启用；Unix 上 socket 路径留空按 `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock` 解析，目录 `0700`、socket `0600`，只接受同 UID 对端（`SO_PEERCRED`）；Windows 上走命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`（`$PMP_SOCKET` 优先，完整管道名或裸名字均可），ACL 限当前用户/SYSTEM/Administrators 并校验客户端进程 token（同用户或 Administrators）。
- Windows 服务模式：由 SCM 以 `pmpd --service --config <file> --work-dir <dir>` 启动；服务账户（默认 LocalSystem）的 SID 决定管道名。前台运行不需要 `--service`。
- 子命令 `benchmark run <fixed|ramp> ...`：在进程内沙箱运行压测并输出报告，不启动服务器（见下文 benchmark 章节）。

### 配置校验与模板生成

```bash
# 离线校验（不启动服务/不连 DB/不写文件）：0=合法，1=非法
pmpd --check-config --config server_config.yml
# 校验时套用 CLI 覆盖（例如临时改端口）
pmpd --check-config --config server_config.yml --port 12346

# 打印默认内嵌 PostgreSQL 模板到 stdout（需非 root + 系统 PostgreSQL 服务端二进制）
pmpd --init-config
# 打印外部 PostgreSQL 模板到 stdout（可选/大服方案；含占位 database_url）
pmpd --init-config --external
# 写入默认内嵌模板（已存在需加 --force 覆盖）
pmpd --init-config server_config.yml
# 写入外部 PostgreSQL 模板（PATH 紧跟 --init-config；加 --force 覆盖已有文件）
pmpd --init-config server_config.yml --external
# 显式 --embedded 仍受支持（等同默认内嵌模板）
pmpd --init-config server_config.yml --embedded
```

## 客户端 `pmp`

`pmp` 通过 OpenUDS 连接运行中的 `pmpd`，提供交互式 TUI/行式 CLI、状态查询、日志/事件查看、能力/命令目录查询与命令执行；不存在第二套本地 RPC，客户端不内置能力目录或命令列表。

```
pmp [OPTIONS] [COMMAND]

  --socket <PATH>    OpenUDS 端点：Unix socket 路径，或 Windows 命名管道（`\\.\pipe\...`；裸名字自动加前缀）。
                     默认：$PMP_SOCKET → Unix: $XDG_RUNTIME_DIR/pmp/pmp.sock → /run/pmp/pmp.sock；
                     Windows: \\.\pipe\pmp-<current-user-sid>-<hash>
  --token <TOKEN>    token 模式凭据（默认读 $PMP_OPENUDS_TOKEN；省略为同 UID direct 模式）
  --plain            行式模式（非 TTY 自动使用）
  --readonly         显式只读视图（默认即为只读；与 --write 同时给出时只读优先）
  --write            允许交互式命令输入（attach / --plain 行式）

子命令：
  attach                 连接并进入交互式 TUI（--plain 或非 TTY 自动行式；默认命令）
  capabilities [--json]  经 OpenUDS 查询 daemon 的宿主能力目录（文本或 JSON）
  status                 打印状态快照（服务端/房间/在线用户）
  exec <命令...>         经 cli.execute 执行管理控制台命令
  events [--limit N] [--level WARN|ERROR] [--follow]
                         查看 daemon 最近日志（日志环 logs.history）并跟随 logs 流；
                         --follow 持续跟随；房间/轮次事件在 attach 视图中展示
  confirm list [--json] | approve <id> [--json] | reject <id> [--json]
                         查询/应答宿主待确认（confirmation.list / confirmation.respond）；
                         非交互、绝不读取 stdin 确认；--json 输出脱敏后的待确认载荷
```

- **宿主确认（`pmp confirm` 与 TUI/行式提示）**：daemon 内存中可能有宿主发起的待确认（`confirmation.list`；当前内置 `host_action` 类，配对 `uds_pair` 与插件审批 `plugin_update` provider 预留给后续功能，本次不会创建）。`pmp confirm list` 列出待确认（`--json` 输出 `{confirmations, count}`；仅包含 daemon 已清洗的 title/body_lines/choices 等载荷，不包含服务端密钥，日志/审计也不记录 title/body）。`pmp confirm approve <id>` / `pmp confirm reject <id>` 发送 `confirmation.respond`；也接受确认自身 allowlist 中的 `confirm` / `cancel` 动词（对应 `host_action` 的 `confirm`/`cancel`），不在该确认 allowlist 内的 choice 由 daemon 报 `CONFIRM_INVALID_CHOICE`。未知 id、已处理 id、TTL 已过期分别报 `CONFIRM_NOT_FOUND`、`CONFIRM_ALREADY_RESOLVED`、`CONFIRM_EXPIRED`；`later` 仅通过 TUI 的 `Esc`/`稍后` 选择发送（保留待确认）。`pmp confirm` 不阻塞在交互提问上：缺少/多余参数退出码 `2`，daemon 拒绝（未知 id/过期/choice 不允许等）退出码 `1`；`--json` 失败时 stderr 输出 `{ok:false,id,error}` JSON。`pmp exec` 与其他命令的显式语义不变。
- **宿主确认的 TUI/行式呈现**：TUI attach 先拉一次 `confirmation.list`，之后约每 1 秒轮询；待确认 >0 时顶部状态行显示本地化 `[! 待确认 N]`，同时用通用确认窗 展示待确认（标题、body 多行、choices；`↑/↓` 选择、`Enter`/`y`/`n` 快捷、`Esc`=`later`）；多个待确认排队，`later` 不解决条目（保留 pending 并计入 badge），本次 attach 内不再弹出；过期后从列表移除；`approve`/`reject`/`confirm`/`cancel` 经 `confirmation.respond` 后刷新列表并在状态行显示结果；应答失败显示错误，刷新确认条目仍待处理时才重新弹出。只读 viewer 仍可应答宿主确认（它不执行服务端管理命令；危险命令确认仍只在写模式）；旧 daemon 没有 `confirmation.list` 时优雅忽略（不报错退出、不弹窗）。`--plain`/非 TTY 行式不弹窗，只在 attach 时打印 `N 条待确认`、逐条 id/kind/title 与 `pmp confirm ...` 提示；TTL 到期由 daemon 自动拒绝并记录审计。

- **默认只读**：`attach`（TUI 与行式）默认是只读 viewer，不接受命令输入；需要执行管理命令时显式加 `--write`（`pmp exec <命令...>` 始终执行其显式命令）。
- **跨平台**：Windows 上 `pmp` 同样提供 TUI/行式 attach 与全部子命令，经命名管道连接 `pmpd`；前台 `pmpd` 按当前用户 SID 生成管道名，Windows 服务模式按服务账户 SID 生成（管理员客户端设置 `PMP_SOCKET` 指向服务管道）。
- `pmp` 是 `pmpd` 的视图：断开/关闭/崩溃客户端不影响服务端与其他已连接客户端；重新 attach 重新读取当前快照与日志历史。
- 管理控制台命令由 `pmpd` 经 `cli.execute` 执行；`pmp` 只负责输入/渲染，不直接改状态。
- **目录以 daemon 为准**：`pmp capabilities [--json]` 经 OpenUDS 只读 RPC `capabilities` 查询 daemon 宿主能力目录（daemon 不可达或 RPC 失败时报错并退出非 0，不会回退到本地目录）；TUI 的 `Ctrl-P` 命令面板与 `Tab` 补全经只读 RPC `commands` 读取 daemon 控制台命令目录（来自 `state.command_registry`），客户端不硬编码命令列表。`capabilities` 文本输出与 JSON 排序契约保持不变（JSON 为按 `name` 排序的数组；文本每项为 `name`（敏感项加 `[sensitive]`）、缩进的 `description` 与 `wit:` 列表）。`commands` 每项在既有 `name`/`group`/`description`/`usage`/`audience` 外新增 additive 的 `dangerous: bool`，客户端可忽略。
- **危险命令确认**：`dangerous: true` 覆盖 `exit`、`room close`、`kick`、`room kick`、`room force-move`、`ban`（含 `ban ip`）、`broadcast all`/`broadcast room`、`update apply/force/schedule`、`plugin remove/update/rollback`。TUI 写模式执行这些命令前在客户端本地弹出确认 modal（标题、完整命令与影响摘要，默认选中“取消”；`↑/↓` 选择、`Enter` 确认、`Esc` 取消、`y/n` 快捷），确认后才经 `cli.execute` 执行；取消/`Esc` 不执行且焦点回到输入框。只读模式不弹不执行。`pmp exec <命令...>` 是显式调用，**不二次确认**（显式 exec 即确认，脚本兼容）；`--plain`/非 TTY 行式不弹窗、不读取 stdin 确认（显式 `--write`/`exec` 即确认，非交互模式绝不阻塞在确认提示上）。`plugin remove` 仍按 daemon 既有 `-y` 语义（确认 modal 不改变其行为）；`config reload`、`room set`、`room ready/start`、`admin-id`、`unban`/`room unban`、`broadcast user` 以及 `detach`/`logout` 等视图操作不确认。
- `pmp ui`/`pmp serve` 已移除：`pmpd` 恒为 headless，`pmp` 恒为客户端。
- 多客户端：每个 `pmp` 使用独立 OpenUDS 连接（受 `openuds.max_connections` 限制，默认 4）；广播日志/事件同时送达所有已订阅客户端，一个客户端 detach 不影响其他客户端。
- `--plain`/非 TTY 行式：打印状态快照 + 最近日志（按时间正序），随后同时接收实时日志/事件与 stdin 命令；`detach`/`:detach`/`exit`/`quit`/Ctrl-D 退出。

## 交互式管理控制台

管理控制台由 `pmp` 客户端提供（TUI 或 `--plain` 行式）。TUI 是 `pmpd` 的实时视图：

- **attach 回放**：进入 TUI 前先拉取 `server.status`/`room.list`/`users.list` 当前快照，经 `commands` RPC 获取 daemon 控制台命令目录（用于命令面板与 `Tab` 补全），并回放 daemon 日志环最近 200 条（`logs.history`，含 WARN/ERROR/INFO 等，按时间正序）；随后订阅 `logs` 流与 `user.*`/`room.*`/`round.*` 事件，事件触发房间/用户快照刷新。若 `commands` RPC 失败，attach 在进入终端界面前直接报错退出，不会静默回退到客户端内置列表。
- **布局**：顶部状态行（版本、running、房间/用户数、`[read-only]`/`[write]` 模式、断线标记）；左侧房间面板（room_id/state/玩家数/谱面）；右侧日志/事件面板（ERROR 红、WARN 黄、DEBUG 灰、事件青、命令绿；`NO_COLOR` 或保守终端关闭颜色）；底部命令输入框（只读时显示 viewer 提示）与状态/按键提示行。
- **按键**：`Ctrl-P` 打开/关闭命令面板（条目来自 daemon 控制台命令目录，面板可滚动，危险命令带 `[danger]` 标记；`↑/↓` 选择，`Enter` 填入输入框，`Esc` 关闭）；`Tab` 补全唯一前缀（同样基于 daemon 命令目录）；`Enter` 执行（危险命令先弹确认 modal）；`Backspace` 删除；`Ctrl-U` 清空输入；`Esc` 清空输入；`PgUp/PgDn` 滚动日志（只读模式另有 `↑/↓` 与 `q` 退出）；`Ctrl-B d` detach；`Ctrl-C` 退出；`Ctrl-D`（输入为空时）退出。
- **确认弹窗**：写模式提交目录中标记为 `dangerous` 的命令（输入、命令面板或 `Tab` 补全路径一致）前，先在客户端本地打开通用确认 modal，显示命令与影响摘要，默认选中“取消”；`↑/↓` 选择、`Enter` 确认、`Esc` 取消（不执行）、`y` 执行/`n` 取消快捷。确认后才发送 `cli.execute`；取消后 modal 关闭、焦点回到命令输入框并保留原命令。完整 TUI 为居中 overlay（`Clear` + 边框）；保守终端/Compat 在日志主区内联 ASCII panel（无边框、无颜色，相同键位）。modal 打开时 `Ctrl-B d`/`Ctrl-C` 仍直接 detach 而不执行命令。
- **宿主待确认**：attach 先拉 `confirmation.list` 并在事件循环内约每 1s 刷新；存在待确认时顶部状态行显示 `[! 待确认 N]`（三语本地化），通用 modal 展示标题/body/choices（`approve`/`reject`/`later` 或 `confirm`/`cancel`/`later`，默认快捷键 `y`/`n`，默认选中 `later`，没有该项时选中取消或提供本地稍后选项；`Esc` 不批准、不拒绝）；多条待确认按队列逐条展示，`later` 保留 daemon pending 并在本 attach 内暂缓弹出；过期或被其他客户端处理的条目在刷新时移除，有打开的确认窗也会关闭，处理结果在状态行/日志显示；旧 daemon 无该 RPC 时忽略。
- **断线与崩溃隔离**：已连接的 TUI 断线时显示 `disconnected`，按 1 秒、2 秒、最多 5 秒退避重连；等待或重连中可按 `Esc`、`Ctrl-C` 或 `Ctrl-B d` 退出，不接收管理命令。重新认证并取得新快照、命令目录、订阅和待确认列表后，恢复原只读/写模式。旧弹窗、输入和请求不会重放；未收到应答的写操作结果未知，请先核对服务端。重连只重新读取当前最近日志，断线期间日志可能不完整；行式模式不变；`pmp` 崩溃/被杀不会影响 `pmpd` 或其他客户端。终端被异常终止时，panic hook 会恢复 raw mode 与备用屏幕。
- **终端降级**：普通终端（tmux、xterm、WezTerm、iTerm、Kitty 等）使用完整 TUI；GNU Screen、Linux console、`ansi`/`cons25` 等保守环境不启用备用屏幕/鼠标捕获/Bracketed Paste，并改用无边框布局；`NO_COLOR` 关闭颜色；非 TTY/重定向自动使用行式模式。


## 命令约定

- `<必填参数>` — 尖括号表示必须提供
- `[可选参数]` — 方括号表示可选
- `[默认值]` — 方括号内等号表示默认值
- **插件扩展命令**：启动时由内置功能/插件注册的命令（如 `welcome-config`）不在 `specs/` 命令注册表中：`help` 输出末尾的“插件扩展命令”段会列出它们，直接执行命令名即可（`pmp exec welcome-config` 或在控制台输入 `welcome-config`）；它们不参与 `help <命令>` 的注册表查询，也不在 `commands` RPC/命令面板中。`welcome-config` 输出内置默认欢迎语（zh-CN 示例）与完整占位符清单；占位符语义见[配置参考](reference/config.md)的「欢迎语」。

---

## 通用

### `help [command|all|advanced|dev]`

查看命令帮助。`help` 无参数时显示全部命令清单（含启动时注册的“插件扩展命令”段，如 `welcome-config`）；`help <命令>` 仅查询 `specs/` 注册表命令。

| 参数 | 类型 | 说明 |
|------|------|------|
| `command` | `str` (可选) | 要查看详情的命令名，如 `help room close` |
| `all` | 字面量 | 完整视图（含命令级别统计） |
| `advanced` | 字面量 | 仅显示高级命令 |
| `dev` | 字面量 | 仅显示开发诊断命令 |

**输出:** 命令清单或指定命令的详细说明（用法、参数、别名、示例）

**示例:**
```
help
help room close
help all
help groups
```

### `exit`

关闭服务器。

**输出:** 终止进程（无输出）

---

### `version`

显示服务器版本号。

**输出:** `◆ PMP v<版本>`（`CARGO_PKG_VERSION`）

---

### `check-config`

验证当前加载的配置并显示脱敏摘要（含活跃会话/房间数）。

**输出:** 服务端版本、端口、数据库、插件目录、容量、保留期、活跃会话/房间数等

---

## 房间

### `rooms`

查看活跃房间列表。

**输出:** 每行一个房间，格式：
```
  <room_id>  │ 用户 N │ <InternalRoomState> │ 谱面 <chart_id>
```

| 字段 | 说明 |
|------|------|
| room_id | 房间名称 |
| 用户数 | 房间内玩家数 |
| 状态 | 房间状态 (SelectingChart/WaitingForReady/Playing) |
| 谱面 | 当前谱面 ID |

---

### `room info <room_id>`

查看房间详情。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 房间全部信息：状态、用户列表、房主、封禁列表、配置等；其中 `谱面时长` 行显示 `276.4s`（Ready）、`解析中`（Pending）或 `解析失败（兜底 10000s）`（Unavailable）。该值来自运行时解析，不持久化；`pmp attach` 的 Rooms 面板行尾以 `276.4s`/`…`/`?`/`-` 显示同一状态。

---

### `room create-empty <room_id> [phira_api_endpoint]`

创建无人持久空房间。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `phira_api_endpoint` | `str` (可选) | 可选 Phira API endpoint 覆盖 |

**输出:** `创建成功` 或 `房间 <room_id> 已存在`

---

### `room close <room_id>`

解散房间。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 成功消息或错误

---

### `room set <room_id> <field> <value>`

修改房间设置。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `field` | `str` | 支持字段：`lock` `cycle` `hidden` `persistent` `degraded` `host` `chart-id` `phira_api_endpoint` `tournament` `live` |
| `value` | 因字段而异 | `lock`/`cycle`/`hidden`/`persistent`/`degraded`/`tournament`/`live` 接受 `true`/`false`；`host` 接受用户 ID、`?`/`system`（系统房主） |

**`live true/false`：** 房间 live 状态（建房自动置 true，此处可手动开关，供 Panel/PPB 等外部集成使用）。

**`tournament true`：** 赛事模式房间（房间级配置，非全局）。开启后禁用 PMP 默认交互行为——准备倒计时自动开赛、全员 Ready 自动开赛、每轮结算广播、房主自动转移（离房/踢人均交还系统房主）、cycle 自动轮换、Playing 期 late-join 确认、聊天，全部交由外部编排（如 PPB，经 OpenUDS `room.set_tournament` 设置）。显式管理员/房主开始命令仍然可用，下一任房主由编排方通过 `SetHost` 指定。

**输出:** 执行结果消息

**字段说明:**
- `persistent true`：把房间转为**持久空房间**（房间空置后保留，服务器重启自动恢复）；`persistent false` 取消
- `degraded true`：清除房间持久化降级状态
- `host ?` / `host system`：设为系统房主（host -1）

---

### `room ready <room_id> [user_id]`

让房间进入准备状态，或强制指定玩家准备。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `user_id` | `int` (可选) | 不指定则房间进入准备状态；指定则强制该玩家准备 |

**输出:** 准备状态结果

---

### `room start <room_id>`

服务端强制发起房间游戏；客户端完成谱面加载并准备后正式开始。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 游戏开始状态

---

### `room cancel <room_id>`

取消管理员发起的游戏开始。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 取消结果

---

### `room kick <room_id> <user_id>`

从房间踢出用户。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `user_id` | `int` | 目标用户 ID |

**输出:** 踢出结果。目标客户端会立即收到 `LeaveRoom(Ok)` 并退出本地房间状态，不再等待超时重连。

---

### `room force-move <room_id> <user_id> [monitor]`

强制迁移用户到指定房间。原房间 ID 会被替换，此操作不可逆。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 目标房间名 |
| `user_id` | `int` | 用户 ID |
| `monitor` | `str` (可选) | 指定为 monitor 时用户以旁观者加入 |

**输出:** 迁移结果

---

### `room history <room_id>`

查看房间游玩历史。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 历史轮次列表，含谱面 ID 和各玩家成绩

---

### `room rounds <room_id>`

查看房间轮次列表。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 轮次 UUID 列表

---

### `room round <round_uuid>`

查看指定轮次详情。

| 参数 | 类型 | 说明 |
|------|------|------|
| `round_uuid` | `uuid` | 轮次 UUID |

**输出:** 该轮次的完整数据（谱面、所有玩家提交的成绩）

---

### `room uuid <room_id>`

查看房间 UUID。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 房间唯一标识 UUID

---

### `room ban <room_id> <user_id> [reason]`

将用户加入房间黑名单。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `user_id` | `int` | 用户 ID |
| `reason` | `str` | 可选封禁原因 |

**输出:** 封禁结果。若目标当前仍在房间，服务端先向其显示封禁原因，再立即发送离房响应并移出房间。

---

### `room unban <room_id> <user_id>`

将用户移出房间黑名单。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `user_id` | `int` | 用户 ID |

**输出:** `已解除封禁` 或 `未找到封禁记录`

---

### `room banlist <room_id>`

查看房间黑名单。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |

**输出:** 黑名单用户列表（含用户 ID 和原因）

---

### `room whitelist add <room_id> <user_id>`

将用户加入房间白名单。白名单**非空**时，仅白名单内用户（+ 房主 + 管理员）可加入该房间；为空则开放。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `user_id` | `int` | Phira 用户 ID |

> 若该用户同时在房间黑名单中，提示黑名单优先（黑名单仍然生效）。

### `room whitelist remove <room_id> <user_id>`

将用户移出房间白名单。

### `room whitelist list <room_id>`

查看房间白名单（为空显示"开放加入"）。

### `room whitelist clear <room_id>`

清空房间白名单，恢复开放加入。

---

## 用户

### `users`

查看在线用户列表。

**输出:** 每行一个用户，格式：
```
  <user_id>  │ <user_name>  │ IP <addr>  │ 在线 N  │ 房间 <room_id> │ [host] [monitor]
```

| 字段 | 说明 |
|------|------|
| user_id | 用户数字 ID |
| user_name | 用户名 |
| IP | 连接 IP 地址 |
| 在线时长 | 已连接时间 |
| 房间 | 当前所在房间 |
| host/monitor | 身份标签 |

---

### `kick <user_id>`

踢出在线用户。

| 参数 | 类型 | 说明 |
|------|------|------|
| `user_id` | `int` | 用户 ID |

**输出:** `Kicked user <user_id> from server`

---

### `ban <user_id> [reason]`

全局封禁用户。

| 参数 | 类型 | 说明 |
|------|------|------|
| `user_id` | `int` | 用户 ID |
| `reason` | `str` (可选) | 封禁原因 |

**输出:** 封禁确认消息

---

### `unban <user_id>`

取消全局封禁。

| 参数 | 类型 | 说明 |
|------|------|------|
| `user_id` | `int` | 用户 ID |

**输出:** 解封确认消息

---

### `banlist`

查看全局封禁列表。

**输出:** 被封禁的用户 ID 及其原因列表

---

### `ban ip <IP|user_id> [reason]`

封禁指定 IP，或封禁某用户历史上使用过的全部 IP。

| 参数 | 类型 | 说明 |
|------|------|------|
| `IP\|user_id` | `str` | IP 地址或 Phira 用户 ID |
| `reason` | `str` (可选) | 封禁原因 |

**输出:** 封禁确认消息

---

### `unban ip <ip>`

取消指定 IP 封禁。

| 参数 | 类型 | 说明 |
|------|------|------|
| `ip` | `str` | IP 地址 |

**输出:** 解封确认消息

---

### `banlist ip`

查看被封禁的 IP 列表。

**输出:** 被封禁的 IP 及原因列表

---

### `ip-history <user_id>`

查看用户使用过的 IP 历史。

| 参数 | 类型 | 说明 |
|------|------|------|
| `user_id` | `int` | 用户 ID |

**输出:** 用户使用过的 IP、次数与最近使用日期

---

## 广播

### `broadcast all <message>`

向所有已连接用户发送消息。发送到客户端的 Chat 前缀按每个接收者语言本地化为 `[系统广播]`（en-US `[Broadcast]`、zh-TW `[系統廣播]`）；终端回显保持中文运维提示。

| 参数 | 类型 | 说明 |
|------|------|------|
| `message` | `str` | 消息文本 |

**输出:** `已广播给 N 个用户`

---

### `broadcast room <room_id> <message>`

向指定房间内所有用户发送消息。发送到客户端的 Chat 前缀按房间首位接收成员语言本地化为 `[房间广播]`（en-US `[Room Broadcast]`、zh-TW `[房間廣播]`）；发送内容与写入 `chat_history` 的内容一致，新成员加入时会回放。

| 参数 | 类型 | 说明 |
|------|------|------|
| `room_id` | `str` | 房间名 |
| `message` | `str` | 消息文本 |

**输出:** `已发送房间广播 (N 人)`

---

### `broadcast user <user_id> <message>`

向指定用户发送私信。发送到客户端的 Chat 前缀按目标用户语言本地化为 `[管理员消息]`（en-US `[Admin Message]`、zh-TW `[管理員訊息]`）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `user_id` | `int` | 目标用户 ID |
| `message` | `str` | 消息文本 |

**输出:** `已发送给用户 <user_id>`（用户不存在时为 `未找到用户 <user_id>`）

---

## 管理员 ID

### `admin-id list`

查看管理员 Phira ID 列表。

**输出:** 管理员 ID 列表

---

### `admin-id add <PhiraID>`

添加管理员。

| 参数 | 类型 | 说明 |
|------|------|------|
| `PhiraID` | `int` | Phira 用户 ID |

**输出:** `Added admin <PhiraID>`

---

### `admin-id remove <PhiraID>`

移除管理员。

| 参数 | 类型 | 说明 |
|------|------|------|
| `PhiraID` | `int` | Phira 用户 ID |

**输出:** `Removed admin <PhiraID>`

---

### `admin-id set <PhiraID...>`

替换整个管理员列表。

| 参数 | 类型 | 说明 |
|------|------|------|
| `PhiraID...` | `int...` | 一个或多个 Phira 用户 ID，空格分隔 |

**输出:** `Set admin IDs: [N]`

---

## 插件

### `plugin list`

列出所有已加载插件（含待审批更新提示）。

**输出:** 插件列表，每行格式：
```
  <name>  v<version>  │ <author>  │ <enabled|disabled>
```

---

### `plugin enable <name>`

启用插件。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |

**输出:** `Enabled plugin <name>`

---

### `plugin disable <name>`

禁用插件。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |

**输出:** `Disabled plugin <name>`

---

### `plugin reload`

重新加载所有插件。

**输出:** 重载结果

---

### `plugin info <id_or_name>`

查看插件详情。

| 参数 | 类型 | 说明 |
|------|------|------|
| `id_or_name` | `str` | 插件 ID 或名称 |

**输出:** 插件详细信息（名称、版本、作者、描述、能力集、注册路由）

---

### `plugin call <id_or_name> <method> [JSON_ARRAY]`

调用插件导出 API。

| 参数 | 类型 | 说明 |
|------|------|------|
| `id_or_name` | `str` | 插件 ID 或名称 |
| `method` | `str` | API 方法名 |
| `JSON_ARRAY` | `json` (可选) | JSON 数组格式参数 |

**输出:** API 调用返回的 JSON

---

### `plugin remove <name> [-y]`

卸载插件（删除插件文件、清除扩展与私有数据，不可撤销）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |
| `-y` | flag | 跳过确认直接删除（供 OpenUDS / 非交互调用） |

**输出:** `Removed plugin <name>` 或错误信息

> 交互环境（TTY）删除需输入 `y` 确认；非 TTY 环境自动取消，需用 `-y`（OpenUDS 经 `cli.execute "plugin remove X -y"` 可完成删除）。

---

### `plugin update <name> --file <WASM> --sha256 <HEX> [--manifest <JSON>]`

从本地文件安装插件更新（不联网下载）。先校验 SHA-256，再读取新版本的能力声明（`--manifest` 显式指定，否则使用 wasm 同目录 `<stem>.manifest.json`，缺失时回退旧 `<stem>.capabilities.json`）；新增**敏感能力**时进入待审批（旧版本继续服务），否则直接应用并备份当前版本。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名（稳定 ID） |
| `--file` | path | 新版 `.wasm` 文件路径 |
| `--sha256` | hex | 新版 `.wasm` 的 SHA-256 |
| `--manifest` | path (可选) | manifest v2 JSON 路径；缺省用 wasm 同目录的 `<stem>.manifest.json` |

**输出:** `插件 <name> 已更新: <old> → <new>（当前版本已备份）` 或 `插件 <name> 更新待审批: <old> → <new>；新增敏感能力: …`

---

### `plugin approve <name>`

批准并应用待审批的插件更新（旧版本先备份，再切换到新版本；批准前旧版本继续服务）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |

**输出:** 更新应用结果；无待审批更新时报错。

---

### `plugin reject <name>`

丢弃待审批的插件更新，保留当前运行版本。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |

**输出:** 丢弃结果；无待审批更新时报错。

---

### `plugin rollback <name>`

回滚到上一个备份版本（应用更新/回滚前保留的备份；最多保留最近 3 个版本）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |

**输出:** `插件 <name> 已回滚: <from> → <to>` 或错误信息

---

### `plugin versions <name>`

查看插件的当前版本、待审批版本与保留的备份版本。

| 参数 | 类型 | 说明 |
|------|------|------|
| `name` | `str` | 插件名 |

**输出:** 版本列表

---

## 基准测试

### `benchmark run <fixed|ramp>`

运行基准测试（**进程内沙箱压测版**）。在独立的内存 `PlusServerState` 中调用
服务器内部 API 生成负载：不跑 phira 线协议、不拉起独立子进程、不访问生产
PostgreSQL 数据库。虚拟会话使用负数 id，房间使用 `__pmp_bench_` 前缀；沙箱拥有
独立的 users/rooms 映射、房间 mailbox、配额、round store、EventBus/SSE、
空插件管理器与 no-op 持久化，压测期间不修改生产用户/房间、不向生产插件派发
事件，也不会消耗生产房间/会话配额。结束（完成/超时/服务端停机）后沙箱清空。

`pmpd` 不再内嵌控制台/TUI，因此经 `pmp exec` 执行管理控制台 `benchmark run`
时没有实时状态矩形与 `x` 键取消：命令在完成或 `--duration` 到期后以输出行
返回报告。CI/无人值守请使用下文的一次性 `pmpd benchmark run ... --output
json --headless`。

**两种模式：**

- **`fixed`** —— 维持最大同时在线游玩房间数，持续到时长或取消。
- **`ramp`** —— 自动加压直到 CPU / RAM 触顶后维持，持续到时长或取消。

> 会话数由房间自动推导：每个房间 2 个独立虚拟成员，`sessions = playing_rooms × 2`。
>
> **注意**：本节 `benchmark run` 是管理控制台命令（经 `pmp exec` / TUI 执行）的参数；顶层 `pmpd benchmark run` 的选项见下文「无人值守 / CI 一次性入口」（`--duration <秒>`、`--output json`、`--headless`），两者不是同一入口。

| 参数 | 类型 | 说明 |
|------|------|------|
| `--playing-rooms <M>` | `int` | fixed：最大同时在线游玩房间数 |
| `--cpu <P>` | `float` | ramp：CPU 上限（百分比 0-100） |
| `--ram <S>` | `str` | ramp：RAM 上限（如 4096m / 4g / 字节数） |
| `--duration <D>` | `str` (可选) | 时长：30 / 10m / 2h（缺省 60s） |
| `--forever` | flag | 永久运行（仅旧交互控制台可用 `x` 取消；控制台已移除，建议改用 `--duration`） |
| `--output <fmt>` | `str` (可选) | 输出格式：text（默认）、json、markdown |

**示例:**
```
benchmark run fixed --playing-rooms 50 --duration 10m
benchmark run ramp --cpu 80 --ram 4g --duration 1h
```

**输出:** Benchmark 报告（时长、峰值/平均会话数与游玩房间数、CPU%、RSS、
命令速率、错误数、模式参数、ramp 触顶到达点）。报告以命令输出返回；沙箱
压测本身不写生产 PostgreSQL。

**无人值守 / CI 一次性入口：** 顶层 `benchmark` 子命令不启动服务器、不读取
`server_config.yml`、不渲染 TUI，只把 BenchmarkReport JSON 写到 stdout：

```
pmpd benchmark run ramp --cpu 80 --ram 4g --duration 60 --output json --headless
```

`--headless` 显式声明无界面模式（一次性入口本身也不会渲染 TUI）；`--output`
目前只接受 `json`。`ramp` 至少需要 `--cpu` 或 `--ram` 之一，否则参数校验会
拒绝运行。Release 后由 `.github/workflows/benchmark.yml` 调用该入口并更新
README 的性能参考区块；该区块是 CI 沙箱参考，不是容量承诺。

> **容量结论边界**：这是沙箱进程内压测，覆盖虚拟会话/房间状态机、房间
> mailbox、telemetry 与生命周期负载；不覆盖真实 TCP/WebSocket 并发、真实
> 客户端行为、磁盘/网络 I/O。对外容量结论请以真实外压为准。

---

## 运行时诊断

### `runtime`

一次打印全部运行时诊断分区：command registry / Phira HTTP / events / schema / persistence / latency。

**输出:** 各分区的统计与诊断信息（一次出完）。

---

### `config reload`

重新读取启动时 `--config` 指定的 YAML 文件。热更新 `chat_enabled`、`phira_api_endpoint`、`monitors`（重载后下一次入房即按新白名单判定 monitor 权限）、`connection_rate_limit`/`connection_rate_window` 与 `auto_update`（`enabled`/`check_interval_secs`/`min_idle_minutes`/`github_repo`）。YAML 中显式声明的管理员列表也会同步；YAML 为空时读取 `data/admin-phira-ids.json`，两者都未声明则保留当前运行时管理员。显式 `--monitor` 始终保持高于 YAML 的优先级。端口、目录、数据库和持久化/Runtime 策略仍需重启。

CLI 与 OpenUDS `server.config_reload` 共用同一实现；配置读取、解析或校验失败时保留现有运行配置，不会因为运行时锁被短暂持有而返回“忙”。

**输出:** 实际读取路径、已热更新字段及错误信息。

---

## 扩展字段

### `extension list`

查看已注册扩展字段。

**输出:** 已注册的用户扩展字段列表（名称、默认值、注册者、描述）

---

### `extension get <target> <key>`

获取扩展数据。

| 参数 | 类型 | 说明 |
|------|------|------|
| `target` | `str` | `user:<id>` 或 `room:<id>` 格式 |
| `key` | `str` | 字段键名 |

**输出:** 扩展数据的 JSON 值，或 `Field not found`

扩展字段命令只提供查看能力；写入由服务端内部逻辑、WIT/host API 或插件完成。

---

## 实用工具

### `roomcreation on|off`

开关玩家建房功能。

| 参数 | 类型 | 说明 |
|------|------|------|
| `on`/`enable`/`1` | — | 开启玩家建房 |
| `off`/`disable`/`0` | — | 关闭玩家建房 |

无参数时显示当前开关状态。**输出:** `◆ 玩家建房：已开启/已关闭`

---

### `connections on|off`

开关**新用户连接**（运维工具：维护时防止新玩家进入，等存量玩家下线）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `on`/`enable`/`1` | — | 开启新用户连接 |
| `off`/`disable`/`0` | — | 关闭新用户连接（**已连接用户重连不受影响**） |

无参数时显示当前状态。关闭时新用户 Authenticate 被拒（`auth-not-accepting`），已在 `server.users` 中的用户重连放行。该标志运行时切换，`config reload` 不重置。

---

### 聊天执行命令（管理员）

管理员在**聊天消息**中发送 `/命令` 可直接执行**原生 CLI 语法**（空格分隔，无字符限制，无需 `_` 房间名转换语法）。命令回显给发送者，不广播给房间：首条为 `[CLI] > 命令`，输出聚合/截断为最多 20 行且 1500 字符的一条 Chat，超出时追加本地化截断说明（含总行数，完整输出见控制台/日志）。房间名 `_<command>` 快捷方式使用同一 Chat 摘要规则；`pmp exec` 与 OpenUDS `cli.execute` 的 512 行输出上限不受聊天摘要影响。完整消息契约见[消息显示契约](message-display.md)。

```
/rooms
/connections off
/check-config
```

---

## 自动更新

自动更新默认关闭。启用后服务器启动时与每隔 `check_interval_secs` 检查
GitHub Release；检测到新版本时自动"预约"（写入 `pending_update`，幂等，
不重复预约），下线满 `min_idle_minutes` 分钟后由后台执行器自动下载并替换
可执行文件，随后进程以退出码 10 退出。该流程不 spawn 新进程，需要操作者
或自管 supervisor 重新拉起；容器、systemd 与只读目录会在替换前被拒绝。
手动 `update schedule` 与自动更新统一走该预约流程。
检查失败静默降级（只记 warn），不影响运行。

### `update [check|apply|force|schedule|cancel|auto]`

自动更新命令入口。无子命令时显示全部可用子命令。

**子命令:** `update check`（检查版本）、`update apply`（立即更新，不预约）、`update force`（强制立刻更新）、`update schedule`（预约更新）、`update cancel`（取消预约）、`update auto [on|off]`（开关自动更新）

### `update check`

检查 GitHub 最新 Release 并与当前版本对比。

**输出:** 当前版本、最新版本、是否有更新、发布页链接

**示例:**
```
update check
```

### `update apply`

**立即**启动更新流程（不预约）：检查在线玩家与空闲时长，满足条件则下载并
替换可执行文件，随后进程以退出码 10 退出（不自行重启，容器/systemd/只读
部署直接拒绝）；有玩家在线或最近下线未满 `min_idle_minutes`
时只返回原因、不预约。需要自动执行时可改用 `update schedule` 预约。

**输出:** 更新结果或拒绝原因

### `update force`

强制立即更新，跳过在线玩家与空闲时长检查。

**输出:** 更新结果或失败原因

### `update schedule`

预约更新：检查 GitHub 最新 Release，有新版本则记录为预约目标
（`pending_update`），下线满 `min_idle_minutes` 分钟后由后台执行器自动
执行（与自动更新同一流程）。无新版本时返回"已是最新"。

预约幂等：若已存在相同或更新版本的预约，不覆盖、不重复预约，返回当前
预约版本；仅当新版本高于已预约版本时才更新预约。

**输出:** 预约结果或拒绝原因

**示例:**
```
update schedule
```

### `update cancel`

取消预约更新（清除 `pending_update`）。无预约时提示"当前无预约更新"。

**输出:** 取消结果

**示例:**
```
update cancel
```

### `update auto [on|off]`

开关自动更新（修改运行时 `live_config.auto_update.enabled`，无需重启）。
无参数时显示当前状态。

| 参数 | 类型 | 说明 |
|------|------|------|
| `on`/`off` | 字面量 (可选) | 开启 / 关闭自动更新；省略则显示状态 |

**示例:**
```
update auto
update auto on
update auto off
```
