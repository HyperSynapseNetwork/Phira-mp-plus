# 配置参考（`server_config.yml`）

> 本页是 `server_config.yml` 的完整参考：加载规则、最小/完整示例、全部配置项与默认值，以及 `compatibility`/`welcome`/`wasm_runtime`/`runtime`/`idle` 等分组与运行期行为说明。部署/升级/备份/排障步骤见[部署与运维](../deployment.md)；机器可读字段定义见 [`operations/config-schema.json`](../operations/config-schema.json)。
>
> 优先级：CLI 参数 > 环境变量（`PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）> YAML；未知字段被忽略（便于升级后旧字段共存）。
>
> 数据库选择优先级：显式外部 `database_url`（含 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE` 提供的值）> 内嵌 PostgreSQL 子进程（`embedded_postgres.enabled` 默认 `true`）。即：**默认使用内嵌 PG**；只要配置了外部 URL 就自动走外部 PostgreSQL（向后兼容旧配置）；`embedded_postgres.enabled: false` 且无外部 URL 时启动失败（fail-closed）。内嵌字段仅在内嵌模式生效时校验。

## 配置加载规则

- 默认读取项目当前工作目录下的 `server_config.yml`。
- 可用 `--config <FILE>` 指定其他 YAML 配置文件。
- 仓库根 `server_config.yml` 是**默认内嵌 PostgreSQL 模式**样例（`embedded_postgres.enabled: true`、`database_url` 为空），`pmpd --check-config --config server_config.yml` 可直接通过且无占位符警告；直接启动会使用系统 PostgreSQL 服务端二进制启动本地内嵌集群。外部 PostgreSQL 为可选方案：设置 `database_url`（或 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`）即优先走外部数据库；仓库样例在注释中给出外部占位连接串示例。
- 配置文件不存在时：首次启动会生成**默认内嵌 PostgreSQL 模板**并打印下一步，然后**以非零退出**（不会带着未校验的默认配置继续启动）；按提示校验并启动即可。生成需要创建父目录并写盘；父目录不可创建、目标不可写、写盘后被截断或生成内容无法通过校验时直接失败并返回非零退出码，错误信息包含具体路径与权限提示；不会静默降级为默认配置。
- 配置文件存在但 YAML 解析失败或校验不通过时直接拒绝启动。
- YAML 可以只写需要覆盖的字段，其余字段使用结构体默认值；未知字段会被忽略。
- 只有显式提供的命令行参数才覆盖 YAML：`--port`、`--http-port`、`--forwarded-http-port`、`--monitor`、`--plugins-dir`、`--ext-file`。未提供的 CLI 参数不会再用其默认值覆盖 YAML。
- `config reload` 仍遵循同一优先级：显式 `--monitor` 不会被 YAML 重载覆盖；运行时或数据库维护的管理员/压测凭据在 YAML 与持久化文件均未声明时保持不变。
- CLI `config reload` 与 OpenUDS `server.config_reload` 共用同一实现：先完整读取/解析/规范化/校验，全部成功后才提交到运行时；失败保留当前配置，两者失败语义一致（不会因为运行时锁被短暂持有而返回“忙”）。
- `phira_api_endpoint` 在启动和重载时会去除首尾空白及末尾 `/`，并校验必须为 HTTP(S) URL。
- `RUST_LOG`、`NO_COLOR`、`TERM`、`STY`、`TMUX` 等环境变量只影响日志或终端显示，不会覆盖业务配置项。
- 敏感凭据：`PM_DATABASE_URL` / `PM_DATABASE_URL_FILE`（数据库）、`HSN_SECRET_KEY`（与 HSN 监控代理共享的密钥，未设置时使用进程内临时值）。


## 离线校验与模板生成（`--check-config` / `--init-config`）

### `pmpd --check-config`

不启动服务、不连接数据库、不写文件；按与启动相同的加载/覆盖/校验流程输出**脱敏**生效摘要与警告后退出：

- 生效摘要按 `necessary`（总是显示）/ `main`（非默认或显式配置才显示）/ `side`（仅非默认值）分组；每项标注来源：`[default]`、`[yaml]`、`[env:PM_DATABASE_URL]`/`[env:PM_DATABASE_URL_FILE]`、`[cli:--port]` 等；凭据值脱敏。`necessary` 首行给出 `database_mode = embedded | external | none  [effective]`，直接说明本次生效的是内嵌还是外部 PostgreSQL（`none` 表示 `embedded_postgres.enabled: false` 且无外部 URL，属于未配置数据库，随后校验失败并以退出码 1 结束）。
- 支持 `--config <FILE>` 与 `--port`、`--http-port`、`--forwarded-http-port`、`--monitor`、`--plugins-dir`、`--ext-file` 等 CLI 覆盖，以及 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE`。
- 退出码：`0` 合法；`1` 非法/文件不存在/读取或解析失败；与 `--init-config` 同时给出为用法错误（退出码 `2`）。
- 仓库根 `server_config.yml` 与默认 `--init-config` 模板是内嵌模式（无占位符、无占位符警告）；`--init-config --external` 生成的外部模板使用占位连接串，因此 `--check-config` 会通过并给出占位符警告（启动前必须替换）。
- 警告不阻塞启动，但 `--check-config` 会列出（正常启动时以 `configuration warning` 写入日志）：
  - 未知 YAML 键（被忽略，提示拼写/移除）；
  - `profile=development` 且 `http_bind_address=0.0.0.0`；
  - `max_rooms` 未设上限；
  - `admin_phira_ids` 为空（游戏内 `_` 管理命令不可用）；
  - `database_url` 仍是占位值（如 `CHANGE_ME`）；
  - `auto_update.enabled=true` 但当前形态不支持自替换（容器/systemd/只读目录）；
  - `table_retention.<表>` 引用了白名单外表/时间列，或缺 `time_col`（该表清理将被跳过）。

### `pmpd --init-config [PATH]`

生成**可通过 `--check-config`** 的配置模板（`necessary`/`main`/`side` 三段；默认内嵌 PostgreSQL，外部模板使用占位连接串，不含真实凭据）：

- 省略 `PATH`：打印模板到 stdout（**默认内嵌 PostgreSQL 模板**；加 `--external` 打印外部 PostgreSQL 模板）。
- 给出 `PATH`：创建父目录并写入，写入后读回解析/校验；Unix 下收紧为 `0600`；目标已存在时必须加 `--force` 才覆盖；失败不会留下“看起来可用”的配置。
- `--external`（可选）：生成外部 PostgreSQL 模板（占位 `database_url` + 显式 `embedded_postgres.enabled: false`）；适用于大服、托管数据库或已有 PostgreSQL 实例。
- `--embedded`：生成内嵌 PostgreSQL 模板（`database_url: ""` + `embedded_postgres.enabled: true` 等）；由于内嵌已是默认，该参数保留用于兼容旧脚本，可省略；与 `--external` 互斥。
- `--force`：仅与 `--init-config PATH` 连用。
- **参数顺序**：`PATH` 必须紧跟 `--init-config`，如 `pmpd --init-config server_config.yml --external`；`pmpd --init-config --external` 会把外部模板打印到 stdout。
- 退出码：成功 `0`；写盘/校验失败或拒绝覆盖（未加 `--force`）`1`；`--embedded`/`--external`/`--force` 未与 `--init-config` 连用（或 `--embedded` 与 `--external` 同时给出）为用法错误。

## 最小可用配置

**默认使用内嵌 PostgreSQL 子进程**（需以非 root 用户运行并安装 PostgreSQL 服务端二进制 `initdb`/`pg_ctl`/`createdb`）；外部 PostgreSQL 为可选方案。其余字段可省略并使用默认值。推荐直接生成模板：`pmpd --init-config server_config.yml`（默认内嵌）或 `pmpd --init-config server_config.yml --external`（外部 PostgreSQL，再替换占位连接串）；启动前用 `pmpd --check-config --config server_config.yml` 预检。仓库根 `server_config.yml` 即内嵌模式样例；以下为等价的最小示例；若配置有误，`--check-config` 与启动校验会指出字段与范围，修正后重启即可。

```yaml
# 1) 数据库：默认内嵌 PostgreSQL 子进程（可省略本段直接使用默认值；显式写出便于阅读）
embedded_postgres:
  enabled: true
  data_dir: data/postgres
  port: 54329
  user: pmp
  database: pmp

# 外部 PostgreSQL（可选/大服方案）：设置 database_url 后外部 URL 优先于内嵌默认，
# 可同时设 embedded_postgres.enabled: false 显式声明外部模式：
# database_url: "postgres://pmp:CHANGE_ME@127.0.0.1:5432/phira_mp_plus"

# 2) 监听与对外地址（默认值已可用；对外部署请确认 http_bind_address）
port: 12346
http_port: 12347
# http_bind_address: "127.0.0.1"

# 3) Phira API 上游（默认官方；自建/代理时修改）
phira_api_endpoint: "https://phira.5wyxi.com"
```


## 完整配置示例

按主题列出的全量示例；未列出的键使用默认值，完整字段与默认值见 [`operations/config-schema.json`](../operations/config-schema.json) 与仓库根的 [`server_config.yml`](../../server_config.yml)。`pmpd --init-config` 生成的模板键集合与示例一致，但按 `necessary`/`main`/`side` 三段组织并使用占位连接串。

```yaml
# ---- 安全配置 ----
# profile: production          # production 额外要求 http_bind_address 非 0.0.0.0 且 max_rooms 有限

# ---- 数据库（默认内嵌 PostgreSQL；外部 PostgreSQL 可选） ----
# 默认与推荐：内嵌 PostgreSQL 子进程（需非 root + 系统 PostgreSQL 服务端二进制）：
embedded_postgres:
  enabled: true
  data_dir: data/postgres
  port: 54329
  user: pmp
  database: pmp
  timeout_secs: 30
# 外部 PostgreSQL（可选/大服方案）：设置 database_url 后外部 URL 优先于内嵌默认；
# 显式声明外部模式可同时设 embedded_postgres.enabled: false：
# database_url: "postgres://user:password@localhost:5432/phira_mp_plus"

# ---- 网络 ----
port: 12346
http_port: 12347
# http_bind_address: "127.0.0.1"
# trusted_forwarded_http_port: 12344  # 可信 X-Forwarded-For 兼容监听；不是 PROXY v1/v2
# proxy_allow_cidr: "10.0.0.0/8"      # HAProxy PROXY protocol 可信来源 CIDR
max_sessions: 4096
max_pending_auth: 256
graceful_shutdown_timeout_secs: 20

# ---- 认证 / Phira API ----
monitors: []
phira_api_endpoint: "https://phira.5wyxi.com"

# ---- 房间 / 游玩 ----
# max_rooms: 100
# max_users_per_room: 100
ready_countdown_secs: 60
playing_timeout_offset_secs: 60
room_creation_enabled: true
chat_history_limit: 50
play_history_cache_size: 100

# ---- 插件 / 数据 ----
plugins_dir: plugins
extensions_file: data/extensions.json
log_retention_days: 7
table_retention:
  mp_events: { days: 30, time_col: created_at }

# ---- 功能开关 ----
chat_enabled: true
# cli_enabled: true    # 已弃用：仅保留旧配置兼容，不再启动进程内控制台

# ---- 容量与限速 ----
connection_rate_limit: 30
connection_rate_window: 10

# ---- 展示 / 管理 ----
# server_name: "My Phira Server"
admin_phira_ids: []
# filtered_player_ids: []
# welcome:
#   messages:
#     zh-CN: ["欢迎 [user_name] 来到本服！当前在线 [player-count] 人。"]
#   show_time: true

# ---- WASM 运行时限制 ----
wasm_runtime:
  max_memory_mb: 64
  fuel_per_call: 10000000
  max_stack_bytes: 2097152
  http_timeout_secs: 10
  max_http_response_bytes: 2097152
  max_file_bytes: 4194304
  allow_private_network: false
  max_event_concurrency: 8
  event_queue_capacity: 2048
  call_timeout_ms: 2000
  init_timeout_ms: 10000
```


## 配置项说明

配置项按 `necessary`（必要）/ `main`（常用）/ `side`（高级）三层分组，与 `pmpd --check-config` 的生效摘要分组及 [`operations/config-schema.json`](../operations/config-schema.json) 的 `x-pmp-tier` 元数据一致。层级只是展示分组，YAML 仍使用顶层键（不存在 `necessary:`/`main:`/`side:` 嵌套键）。

### necessary（必要）

不确认/不设置就跑不起来或对外不可用：数据库二选一、监听端口/地址、Phira API 上游。

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `port` | `u16` | `12346` | TCP 游戏协议监听端口。Phira 客户端连接这个端口。 |
| `http_port` | `u16` | `12347` | PMP HTTP/SSE/WebSocket 端口 |
| `http_bind_address` | `String` | `127.0.0.1` | HTTP/SSE/WebSocket 监听地址。默认仅本机；直接对外需显式改为 `0.0.0.0` 或具体网卡地址。 |
| `phira_api_endpoint` | `String` | `https://phira.5wyxi.com` | 全局 Phira API 地址。认证默认访问它；房间未配置覆盖时，查谱面、查成绩也访问它。 |
| `database_url` | `String` | `""`（空） | 外部 PostgreSQL 连接串（可选；大服/托管数据库/已有实例），格式 `postgres://user:password@host:port/dbname`。非空时**优先于内嵌默认**并忽略 `embedded_postgres` 配置（旧外部配置无需改动仍可工作）；也可通过 `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE` 提供。留空且 `embedded_postgres.enabled: true` 时使用默认内嵌 PG；留空且 `enabled: false` 时启动失败。外部模式数据库需预先创建（PMP 只执行迁移，不会建库）。 |
| `embedded_postgres` | `object` | 开启（`enabled: true`） | 内嵌 PostgreSQL 子进程配置：`{ enabled, data_dir, port, user, database, binaries_dir?, timeout_secs }`。默认在无外部 `database_url`/`PM_DATABASE_URL` 时启用，由 `pmpd` 调用系统 `initdb`/`pg_ctl`/`createdb` 管理 loopback-only 本地集群（非 root 运行，Unix 数据目录 `0700`，首次自动 initdb/createdb，停机 `pg_ctl stop -m fast`）；与外部 URL 同时存在时外部 URL 优先、内嵌配置被忽略且不参与校验；`enabled: false` 表示只允许外部 PostgreSQL（无外部 URL 则 fail-closed）。详见「内嵌 PostgreSQL 子进程」。 |

### main（常用）

多数服主会改或需要知道的：房间/游玩、管理/欢迎语、开关、限流、日志、OpenUDS、自动更新、插件目录。

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `max_rooms` | `usize?` | 不限制 | 最大房间数。达到上限后会拒绝继续创建房间；`production` profile 必须设为正整数。 |
| `max_users_per_room` | `usize?` | 不限制 | 每个房间最大玩家数；设置时必须大于 0 且不超过 `max_sessions`。 |
| `ready_countdown_secs` | `u64` | `60` | 准备倒计时（秒）：发起游戏后未在此时长内准备的玩家自动弃权。 |
| `playing_timeout_offset_secs` | `u64` | `60` | 对局超时相对谱面时长的额外宽限（秒）；谱面时长未知时回退 10000s；开赛后首个完成者会再顺延一个 offset。 |
| `room_creation_enabled` | `bool` | `true` | 是否允许玩家建房；`false` 时只有管理员可通过 CLI 创建房间。可由 `roomcreation` 运行时开关切换。 |
| `chat_enabled` | `bool` | `true` | 是否允许聊天；可通过 `config reload` 热更新。 |
| `chat_history_limit` | `usize` | `50` | 每房间内存保留的最近聊天消息条数（新人加入时回放；0 = 不缓存）。 |
| `play_history_cache_size` | `usize` | `100` | 每房间内存保留的最近游玩轮次上限（房间信息 `rounds` 展示用）。 |
| `welcome` | `object` | 内置国际化默认 | 欢迎语配置（`messages`/`show_time`/`time_format`/`humanize`/`random_messages`）；缺省回落内置国际化并随版本更新；`humanize` 默认开；见下文「欢迎语」。 |
| `server_name` | `String?` | 未设置 | 服务器展示名称，可用于欢迎语等场景。 |
| `admin_phira_ids` | `Vec<i32>` | `[]` | 游戏内管理员 Phira ID。管理员可在创建房间弹窗输入 `_命令` 执行 CLI 命令。 |
| `monitors` | `Vec<i32>` | `[]` | Phira 用户 ID 白名单，允许用 room monitor 协议旁观的用户；可通过 `config reload` 热更新，重载后下一次 `JoinRoom{monitor:true}` 立即按新名单判定（白名单 Normal 账号兼容官方 `TeamFlos/phira-monitor`）。 |
| `filtered_player_ids` | `Vec<i32>` | `[]` | 全局过滤玩家（如测试站 Bot）：不计游玩时长/排行榜/房间历史/领域事件，只计入在线数与访问人次；自动更新空闲判定剔除；已有数据启动时自动清除。 |
| `openuds` | `object` | 默认启用 | 本地控制面（Unix 域套接字 / Windows 命名管道）：`enabled`/`socket_path`/`auth_token`/`max_connections`/`event_buffer_size`/`heartbeat_interval_secs`；见下文「TUI / 终端相关配置」与 [OpenUDS 本地控制 API 参考](openuds.md)。 |
| `connection_rate_limit` | `u32` | `30` | 每个统计窗口内允许的连接次数。 |
| `connection_rate_window` | `u32` | `10` | 连接限速窗口，单位秒。 |
| `auto_update` | `object` | 见[部署与运维](../deployment.md)的「自动更新（`auto_update`）」 | 自动更新配置（默认关闭）。 |
| `log_retention_days` | `u32` | `7` | `log/` 日志保留天数（已完成日打包成 tar.gz，超保留期的明文/归档删除；0 = 不清理），默认 7 天。 |
| `plugins_dir` | `String` | `plugins` | WASM 插件目录。服务端启动时会自动创建。 |

### side（高级）

默认无需修改；安全开关、兼容、容量上限、代理/CORS、DB 池/路径覆盖、保留策略、WASM/runtime/idle/弃用键。

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `profile` | `String` | `development` | 运行配置档：`development` / `staging` / `production`。`production` 额外校验：`http_bind_address` 不能为 `0.0.0.0`，且必须设置有限的 `max_rooms`（同时把 `max_rooms` 设为正整数）。 |
| `max_sessions` | `usize` | `4096` | 在线/已注册会话硬上限；容量名额从认证前预留到 Session 生命周期结束。 |
| `max_pending_auth` | `usize` | `256` | 并发认证握手上限；必须大于 0 且不超过 `max_sessions`。 |
| `graceful_shutdown_timeout_secs` | `u64` | `20` | 会话通知、插件事件、持久化 flush 和后台任务退出共享的总时限；范围 1..=20，必须低于 systemd/Compose 的 30s 外部停止超时。 |
| `cors_allow_origins` | `Vec<String>` | `[]` | 允许跨域调用 HTTP API 的浏览器 Origin（如 `https://hns.example`）；默认同源 only。 |
| `trusted_forwarded_http_port` | `u16` | `0` | 可信转发头（`X-Forwarded-For`）兼容监听端口；`0` 禁用；不是 PROXY protocol v1/v2。启用时需 `http_port > 0` 且不能与 `port`/`http_port` 冲突。 |
| `proxy_allow_cidr` | `String?` | 无 | 逗号分隔的 HAProxy PROXY protocol v1/v2 来源 CIDR 白名单；仅从这些来源读取 PROXY 头并用其客户端地址做认证/限速；须部署在可信网络内。 |
| `db_max_connections` | `u32` | `10` | PostgreSQL 连接池上限，范围 1..=1000。高并发部署按实际连接需求提高。 |
| `db_acquire_timeout_ms` | `u64` | `5000` | 从连接池获取连接的最长等待时间（毫秒），范围 1..=60000。 |
| `db_statement_timeout_ms` | `u64` | `15000` | 每条池连接生效的 PostgreSQL `statement_timeout`（毫秒）；0 表示禁用。单条语句超过该预算会报错而不是无限占用连接。 |
| `db_lock_timeout_ms` | `u64` | `5000` | 每条池连接生效的 PostgreSQL `lock_timeout`（毫秒）；0 表示禁用。等锁超时返回错误而不是长期挂起。 |
| `db_idle_in_transaction_timeout_ms` | `u64` | `30000` | 每条池连接生效的 PostgreSQL `idle_in_transaction_session_timeout`（毫秒）；0 表示禁用。事务空闲超时后连接被服务端回收，避免脏连接长期占用池。 |
| `extensions_file` | `String?` | `data/extensions.json` | 扩展数据持久化 JSON 路径。 |
| `cli_enabled` | `bool` | `true` | 已弃用：管理控制台已拆分到独立 `pmp` 客户端（经 OpenUDS 连接）；该键保留兼容，不再启动进程内控制台。 |
| `table_retention` | `map` | 事件/遥测 30 天 | 每表保留策略：`{ max_rows?: u64, days?: u32, time_col?: string }`；**仅对内置白名单表与合法时间列生效**（`db.rs` 的 `RETENTION_TABLES`），未知表/未知时间列会跳过并记录告警；`time_col` 缺省时该表跳过（`days`/`max_rows` 不生效），清理按 `(time_col, 主键)` 分批执行。默认（DEC-08）仅清理 `mp_events`、`mp_runtime_telemetry_batches`、`mp_runtime_telemetry_items`（`days: 30`，`created_at`），核心数据永久保留；显式条目按表覆盖默认值（`days: 0` 关闭该表默认清理）。旧的全局 retention_days / table_row_caps 配置已移除，未知字段会被忽略。 |
| `wasm_runtime` | `object` | 见下文「WASM 运行时限制」 | WASM 插件运行时资源限制。 |
| `runtime` | `object` | 见下文 | 持久化内部策略（持久化队列、Phira HTTP、Touch/Judge 批写）；见下文「持久化内部策略」。 |
| `idle` | `object` | 见下文 | 会话超时与断线宽限（配置组名 `idle` 为历史命名，**不是低功耗/空载模式开关**）；见下文「会话与断线超时」。 |
| `compatibility` | `object` | 见下文 | 官方客户端兼容时序参数（最低响应延迟、命令/认证 deadline、认证屏障等）；见下文「官方客户端兼容」。 |

端口校验规则：`port`、`http_port` 和启用后的 `trusted_forwarded_http_port` 不能冲突；设置 `trusted_forwarded_http_port > 0` 时必须同时启用 `http_port`。`trusted_forwarded_http_port` 只解析可信代理写入的 `X-Forwarded-For`，不实现 PROXY v1/v2。`max_rooms` 与 `max_users_per_room` 若设置，必须大于 0；`max_sessions`、`max_pending_auth` 和关闭时限也必须为正。`max_rooms` 同时约束客户端建房与管理端/WIT 创建空房。


## 官方客户端兼容（`compatibility`）

PMP 以未修改的官方 Phira 客户端为兼容目标；`compatibility.*` 控制响应时序与认证屏障预算。一般无需修改；调优或差分测试前请先阅读 [`server_config.yml`](../../server_config.yml) 的对应注释。

| 配置项 | 默认值 | 说明 |
|---|---:|---|
| `official_phira_client` | `true` | 是否启用官方客户端兼容延迟；`false` 用于差分/压测。 |
| `minimum_response_latency_ms` | `0` | 请求型命令响应的最低服务端延迟（毫秒），从收到命令开始计时。 |
| `session_command_deadline_ms` | `4500` | 单条普通客户端命令的总业务 deadline（毫秒，范围 100..=6000），需小于官方客户端约 7 秒等待。 |
| `commit_response_reserve_ms` | `1000` | 权威提交后保留的响应/发送/flush 预算（毫秒，范围 200..=2500），必须严格小于 `session_command_deadline_ms`。 |
| `auth_deadline_ms` | `5000` | 认证绝对预算（毫秒，范围 1000..=6500）；`minimum_response_latency_ms + commit_response_reserve_ms` 必须严格小于它。 |
| `gate_max_pending_events` | `256` | 认证握手期间出站认证屏障缓冲的事件数上限（范围 64..=4096）。 |
| `gate_max_pending_bytes` | `1048576` | 认证屏障缓冲字节上限（范围 64KiB..=8MiB）。 |
| `gate_max_auth_duration_ms` | `8000` | 认证屏障最大持续时间（毫秒，范围 1000..=15000），超过后强制关闭认证（fail-closed）。 |
| `protocol_hack_delay_ms` | 省略（回退 `minimum_response_latency_ms`） | ProtocolHack 补偿消息延迟（毫秒，最大 1000）；设为 `0` 用于差分测试。 |

跨字段约束（`commit_response_reserve_ms < session_command_deadline_ms`、`minimum_response_latency_ms + commit_response_reserve_ms < auth_deadline_ms` 等）由启动校验检查，不满足会拒绝启动。生效的时序参数会写入启动日志（`compat_official_phira_client` 等字段），可用 `runtime` 诊断的 latency 分区观察。


## 欢迎语（`welcome`）

欢迎语在 `server_config.yml` 的 `welcome` 段配置（单文件，按用户语言渲染）。优先级：`welcome.messages[lang]` > 内置国际化 `welcome-message`（三语默认模板，随版本更新，并使用 `[server_name]`）> 内置默认文本；`messages` 中该语言的列表为空或未配置时回落内置国际化。`welcome` 下字段均可省略：例如只配置 `messages` 时，`show_time`/`time_format`/`humanize`/`random_messages` 回落到默认值（`true` / `%Y-%m-%d %H:%M` / `true` / 内置三语）。

**人文化（`humanize`，默认 `true`）**：**该用户语言未配置 `welcome.messages[lang]`**（回落内置默认欢迎语）时，发送的模板自动在首条前插入一条 `[greeting]`（按本地时段的内置问候），并在末尾追加一条 `[random]`（每次连接随机取一句）；该语言配置了非空 `welcome.messages[lang]` 时**不会自动增删**模板，但模板里可显式写 `[greeting]`/`[random]`。`humanize: false` 完全恢复旧输出：不自动加句，`[greeting]`/`[random]` 按普通文本原样保留（`[server_name]`/`[time]` 的修复仍生效）。内置欢迎语、问候与随机句均为纯文本，不含 ANSI/控制字符；欢迎语/聊天不做动画（TUI 动画/`--no-anim`/`PMP_REDUCED_MOTION` 属于客户端 CFG-3/UX-4，不影响 daemon 欢迎语）。

欢迎消息按模板列表逐条发送为独立 Chat；**第一条非空消息**会加上本地化前缀 `[欢迎]`（en-US `[Welcome]`、zh-TW `[歡迎]`），其余消息保持原样（不重复加前缀）。消息显示契约见[消息显示文档](../message-display.md)。

| 配置项 | 默认值 | 说明 |
|---|---:|---|
| `welcome.messages` | 内置国际化默认 | `语言 → 模板列表`；占位符见下表；自定义模板按用户语言匹配，未命中回落内置国际化。 |
| `welcome.show_time` | `true` | 是否启用 `[time]` 占位符；为 `false` 时不解析 `[time]`（原样保留为文本）。内置默认模板不依赖 `[time]`。 |
| `welcome.time_format` | `%Y-%m-%d %H:%M` | `[time]` 的 strftime 格式；按**本地时间**渲染；无效格式串回退默认格式（不会 panic）。 |
| `welcome.humanize` | `true` | 人文化开关：某用户语言未配置 `messages`（回落内置默认欢迎语）时自动加 `[greeting]` 与末尾 `[random]`；该语言的自定义 `messages` 不自动装饰；`false` 恢复旧输出并让 `[greeting]`/`[random]` 按字面保留。 |
| `welcome.random_messages` | `{}`（内置三语） | `语言 → 随机句列表`；仅 `humanize=true` 且模板/内置默认使用 `[random]` 时生效；该语言未配置或列表为空时回落内置三语随机句（zh-CN/en-US/zh-TW 各 3 条）。 |

### 占位符

| 占位符 | 渲染 |
|---|---|
| `[user_name]` | 当前连接用户的用户名。 |
| `[user_id]` | 当前用户的 Phira ID。 |
| `[server_name]` | 配置的 `server_name`（trim 后非空）；未配置或为空白时回退 `Phira-mp+`。 |
| `[player-count]` / `[players]` | 当前在线人数（两者同义）。 |
| `[playtime]` | 当前用户的累计游玩时长（小时，1 位小数；来自 playtime 缓存，缺省 0）。 |
| `[playtime <id>]` | 指定 Phira ID 的累计游玩时长（小时，1 位小数，如 `[playtime 12345]`；仅整数 ID 解析，否则按普通文本保留）。 |
| `[top_playtime]` | 游玩时长排行 **Top 10**（按总时长降序；用户名取自在线用户/玩家追踪缓存，缺名后台预取）。 |
| `[active_rooms]` | 活跃房间列表（**最多 10 个**、跳过隐藏房间；含房主/人数/上限及锁定/循环标记；无房间时输出本地化“暂无房间”）。 |
| `[time]` | 当前**本地时间**，按 `welcome.time_format` 格式化；仅当 `welcome.show_time=true` 时解析；无效格式回退默认 `%Y-%m-%d %H:%M`（不输出 Unix 时间戳）。 |
| `[greeting]` | 按本地时段的内置问候：深夜 23–4、早上 5–10、中午 11–12、下午 13–17、晚上 18–22；仅 `humanize=true` 时解析（`false` 时按普通文本保留）。 |
| `[random]` | 从 `welcome.random_messages[lang]`（缺省/为空时用内置三语随机句）随机取一条；每次连接只取一次，同一条欢迎语中重复出现也输出同一句；仅 `humanize=true` 时解析。 |

- 未知的 `[xxx]` 按普通文本保留，不会报错；`humanize=false` 时 `[greeting]`/`[random]` 也按未知占位符处理（原样保留）。
- 内置三语新增键：`welcome-greeting-{night,morning,noon,afternoon,evening}`（5 档时段）与 `welcome-random-{1,2,3}`（随机句）；`welcome-config` 会列出内置默认标题/占位符/人文化说明。
- 在控制台执行 `welcome-config` 可查看内置默认欢迎语（zh-CN 示例）与完整占位符说明（该命令由内置功能在启动时注册，见[CLI 手册](../cli.md)的“命令约定”）。
- 修改欢迎语后重启服务生效（`welcome` 不在 `config reload` 即时生效字段内；见[部署与运维](../deployment.md)的「运行时重载」）。



## WASM 运行时限制

| 配置项 | 默认值 | 语义 |
|---|---:|---|
| `max_memory_mb` | `64` | 单个插件 Store 的线性内存增长上限。 |
| `fuel_per_call` | `10000000` | 每次 guest 调用重置的 fuel；PMP 拒绝 `0`，避免无计量执行。 |
| `max_stack_bytes` | `2097152` | Wasmtime guest 栈上限，最小 65536。 |
| `http_timeout_secs` | `10` | 插件出站 HTTP 超时。 |
| `max_http_response_bytes` | `2097152` | 出站 HTTP 流式读取上限。 |
| `max_file_bytes` | `4194304` | 插件文件读取/写入大小上限。 |
| `allow_private_network` | `false` | 是否允许插件访问私网地址；默认拒绝。 |
| `max_event_concurrency` | `8` | 单个有序事件内并行执行的插件数量上限；事件之间仍按队列顺序处理。 |
| `event_queue_capacity` | `2048` | 可靠低/中频插件事件队列容量。 |
| `call_timeout_ms` | `2000` | init/event/API 的墙钟期限。fuel 约束 guest CPU，但进程内宿主阻塞调用不能获得 OS 级强杀保证。 |
| `init_timeout_ms` | `10000` | 插件 init（WASM 加载与初始化）的一次性墙钟期限。 |

插件能力声明按顺序解析：wasm 内嵌 `pmp-manifest` custom section → 同级 manifest v2 `<stem>.manifest.json`（内联 `capabilities` 字段）→ 旧版 `<stem>.capabilities.json` sidecar → 默认非特权能力。内嵌与同级 manifest 同时存在时以内嵌为准；格式错误的声明会拒绝加载，不会静默回退。未知能力会被拒绝加载；新增敏感能力需要 `plugin approve` 审批（旧版继续服务），`plugin rollback` 可回到上一个备份版本。详见 [plugin-dev.md](../plugin-dev.md)。


## 持久化内部策略（配置键 `runtime`）

持久化内部策略优先放在配置文件中，避免继续新增过多管理命令。测试阶段可直接修改这些值并重启服务。

```yaml
runtime:
  persistence_queue_capacity: 2048
  phira_http:
    timeout_ms: 5000
    max_retries: 3
    base_backoff_ms: 200
    max_backoff_ms: 3000
    circuit_breaker:
      enabled: true
      failure_threshold: 8
      open_duration_ms: 20000
  high_frequency:
    channel_capacity: 4096
    max_batch_size: 256
    flush_interval_ms: 500
    max_retries: 3
    overflow_capacity: 1024
    overflow_max_age_ms: 5000
    retry_max_age_ms: 30000
```

生产 Touch/Judge 用户数据统一通过 `HighFrequencyWriter` 写入 PostgreSQL（批量 COPY/事务写入 `mp_round_player_data` 与 `mp_runtime_telemetry_*`），保留重要用户数据并启用 PostgreSQL COPY 以最大化吞吐量。

PostgreSQL 是唯一持久化权威，不再写本地 WAL/dead-letter 文件。权威事件（认证、离线、断连、轮次结算、持久房间快照）使用稳定幂等键与 3 次内联重试（100/300ms 退避），在单个 PostgreSQL 事务内提交成功后才向调用方 ACK；重试耗尽返回错误并使就绪探针降级，直到后续权威写入成功。非权威审计/统计事件（`ServerEvent`、`UserRoomHistory`、`BenchmarkReport`）为 best-effort，单次尝试，失败或队列满时丢弃并计入 `dropped` / `db_dispatch_failures`。Touch/Judge 批次使用有界队列/溢出队列与重试上限，停机时 flush 并核对 accepted/committed/dropped/pending。

`phira_http` 控制统一 Phira RetryClient。默认策略会在连续失败达到阈值后短暂打开熔断器，避免 Phira 官方服务 502/超时期间继续把认证、选谱、成绩查询压在业务热路径上。基准测试（`benchmark run`）为进程内内部调用，不走线协议，认证/选谱不经过该 client。

插件/WIT/host API 可读取：

```text
persist.events          # 参数：since_sequence, limit, kind?, room_id?, user_id?
persist.rooms           # 参数：since_sequence, limit
persist.playtime        # 参数：user_id
persist.top_playtime    # 参数：limit
persist.touches         # 参数：since_sequence?, limit?, round_uuid?, player_id?
persist.judges          # 参数：since_sequence?, limit?, round_uuid?, player_id?
```


## 房间独立 Phira API endpoint

`server_config.yml` 中的 `phira_api_endpoint` 是全局默认值。管理员可以为某个正在运行的房间单独配置 endpoint：

```bash
room set <房间ID> phira_api_endpoint https://phira.example.com
room set <房间ID> phira_api_endpoint default
```

规则：

- 房间覆盖值只保存在运行中的房间状态中，设置后立即生效。
- 值必须是 `http://` 或 `https://` URL；末尾 `/` 会自动去掉。
- `default` / `global` / `none` / `null` / `clear` / `默认` / `全局` / `清除` 会清除覆盖，恢复全局配置。
- 能确定房间上下文的服务端 Phira API 请求优先使用房间 endpoint，例如房间命令查谱、服务端记录校验、终端/欢迎语/Web API 展示中的谱面名和用户名刷新。
- MP 服务端不会尝试改写客户端本机 Phira API 请求行为。
- 登录认证 `/me` 仍使用全局 `phira_api_endpoint`。

WASM/host API 也支持：`room.create_empty`、`room.set_persistent_empty`、`room.set_host`、`room.clear_host`、`room.set_phira_api_endpoint`、`room.get_phira_api_endpoint`、`room.clear_phira_api_endpoint`。

无人持久房间配置不写入全局配置文件，而是运行时房间状态：

```bash
room create-empty <房间ID> [phira_api_endpoint]
room set <房间ID> persistent true
room set <房间ID> persistent false
room set <房间ID> host ?          # 显式设为系统房主，不被后续加入者自动接管
```

`persistent=true` 时最后一名玩家离开后房间仍保留；空房间没有房主，首个普通玩家加入时会静默成为房主，不会广播 `NewHost` 造成 `? 成为房主` 提示。


## 游戏内管理员与 `_` 命令入口

管理员 Phira ID 可写在配置文件：

```yaml
admin_phira_ids:
  - 123456
  - 234567
```


## 全局过滤玩家

不想让某些用户（如测试站 Bot）计入任何数据时，用 `filtered_player_ids`——过滤玩家**不计游玩时长/排行榜/房间历史/领域事件**，只计入在线数与服务访问人次；**自动更新空闲判定也剔除**（常驻 Bot 不会阻塞更新）；其既有数据在服务器启动时自动清除。

```yaml
filtered_player_ids:
  - 999999
  - 888888
```

也可在 `pmp` 客户端中维护（`pmp exec ...` / attach 后输入）：

```text
admin-id list
admin-id add <Phira用户ID>
admin-id remove <Phira用户ID>
admin-id set <ID1> <ID2> ...
```

WIT/host API 支持：

```text
admin.ids
admin.is_admin
admin.add_id
admin.remove_id
admin.set_ids
```

管理员在客户端”创建房间”弹窗输入 `_<CLI命令>` 时，服务端不会创建房间，而是执行对应 CLI 命令，并将输出通过聊天消息发回该客户端。非管理员输入 `_...` 会按普通房间名处理。


## 隐藏房间配置与行为

隐藏房间不是全局配置项，而是房间状态：

- 房间名以 `-` 开头时默认隐藏。
- 可用 `room set <房间ID> hidden true|false` 修改。
- WASM/host API 可用 `room.set_hidden`、`room.is_hidden` 管理。
- 隐藏房间不会出现在房间列表（`rooms.list`，插件挂载的 `GET /api/rooms` 等端点基于此列表）、`[active_rooms]` 欢迎语占位符和房间 SSE 初始公开快照中。
- 隐藏只影响公开展示，不等于权限隔离；管理员命令和有权限插件仍可定向管理该房间。


## TUI / 终端相关配置

TUI 由独立客户端 `pmp` 提供（经 OpenUDS 连接 `pmpd`）；`pmpd` 自身不读取终端，也不受 `TERM`/tmux/Screen 影响。`pmp` 按运行环境自动选择 TUI 或行式输出：

- 普通终端（tmux、xterm、WezTerm、iTerm、Kitty 等）使用完整 TUI；GNU Screen、Linux console、`ansi`/`cons25` 等低兼容终端使用保守 TUI（不启用备用屏幕、鼠标捕获与 Bracketed Paste，修正 Ctrl+H Backspace）。
- 重定向、非 TTY 或 `--plain` 使用逐行模式；`NO_COLOR` 关闭颜色输出。
- `attach` 默认是只读 viewer（观众模式）；需要执行管理命令时显式加 `--write`（`pmp exec <命令...>` 始终执行显式命令）。`Ctrl-P` 命令面板、`Tab` 补全、`PgUp/PgDn` 滚动、`Ctrl-B d` detach；完整按键见 [cli.md](../cli.md)。
- attach 先回放当前快照（状态/房间/用户）与 daemon 日志环最近 200 条（`logs.history`，含 WARN/ERROR），再订阅实时 `logs` 流与房间/用户/轮次事件；没有独立的事件历史环，告警/事件回放以该日志环为准。
- 多客户端可同时 attach（受 `openuds.max_connections` 限制，默认 4）；一个客户端 detach/崩溃不影响 `pmpd` 与其他客户端；`pmpd` 退出时客户端显示 `disconnected` 并等待退出按键。
- OpenUDS 默认启用（`openuds.enabled: true`）；Unix socket 路径留空时按 `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock` 解析，目录 `0700`、socket `0600`，只接受同 UID 对端（`SO_PEERCRED`）。
- Windows 上 OpenUDS 走命名管道 `\\.\pipe\pmp-<user-sid>-<hash>`；ACL 限当前用户/SYSTEM/Administrators 并校验客户端进程 token（同用户或 Administrators）。Windows 服务模式通过 `pmpd --service --config <file> --work-dir <dir>` 由 SCM 启动（前台运行不需要 `--service`）；服务账户（默认 LocalSystem）的 SID 决定管道名，管理员客户端设置 `PMP_SOCKET` 指向该管道。详见 [OpenUDS 本地控制 API 参考](openuds.md) 的传输说明。


## 日志配置

日志文件基础名称来自启动参数 `--log-file`，默认 `pmpd`。日志等级使用 `RUST_LOG`：

```bash
RUST_LOG=info ./pmpd
RUST_LOG=debug ./pmpd
```

`RUST_LOG` 只控制日志过滤级别，不会覆盖 `server_config.yml` 的业务字段。


## 会话与断线超时（配置组 `idle`）

> 配置组名 `idle` 是历史命名，**不是低功耗/空载模式开关**；它只控制心跳、认证、断线与重连宽限。当前版本没有“空闲时自动降载/卸载子系统”的行为。

| 配置项 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `idle.heartbeat_timeout_secs` | `u64` | `30` | 会话心跳超时阈值（秒）；小于 10 会按 10 生效。 |
| `idle.auth_timeout_secs` | `u64` | `15` | 未认证连接超时阈值（秒）；小于 5 会按 5 生效。 |
| `idle.dangle_grace_secs` | `u64` | `10` | 断线重连宽限时间（秒）；小于 5 会按 5 生效。 |
| `idle.playing_reconnect_grace_secs` | `u64` | `15` | Playing 状态断线重连宽限（秒）；Playing 中断线不立即踢出房间，保留成员资格等待重连；设为 0 恢复立即踢出。 |

说明：`idle.*` 当前未纳入启动校验；上表“最小生效值”是代码侧钳制（`session.rs`、`server/accept.rs`、`session_lifecycle.rs`），调小到阈值以下不会生效。会话/断线行为另见[功能总览](../features.md)的“会话 / 认证”一节。


## jemalloc 内存分配器

Linux 下使用 `tikv-jemallocator` 替代 musl/glibc 默认分配器，并启用以下优化默认值：

| 选项 | 值 | 说明 |
|------|----|------|
| `background_thread` | `true` | 后台线程异步归还内存页，减少应用停顿 |
| `dirty_decay_ms` | `5000` | 脏页 5 秒未使用即归还 OS（默认 10 秒） |
| `muzzy_decay_ms` | `5000` | 模糊页 5 秒未使用即归还 OS（默认 10 秒） |

可通过 `MALLOC_CONF` 环境变量覆盖：

```bash
# 还原为 jemalloc 出厂默认值
MALLOC_CONF=background_thread:false,dirty_decay_ms:10000,muzzy_decay_ms:10000 ./pmpd

# 更激进：3 秒回收 + 打印统计
MALLOC_CONF=background_thread:true,dirty_decay_ms:3000,muzzy_decay_ms:3000,stats_print:true ./pmpd
```


## 数据文件路径

| 路径 | 说明 |
|---|---|
| `data/extensions.json` | 扩展数据持久化文件，受 `extensions_file` 影响。 |
| `data/postgres/` | 内嵌 PostgreSQL 数据目录（默认模式；外部 URL 优先时不创建/不使用；`embedded_postgres.data_dir` 可改）。 |
| `data/plugins/<plugin>/` | 插件私有持久化文件目录。 |
| `data/update/` | 自动更新下载的临时/待替换二进制与 `updated-version` 标记。 |
| `log/` | 运行日志目录（按 `log_retention_days` 清理）。 |
| `welcome`（server_config.yml 段） | 欢迎语每语言配置（单文件；缺省用内置国际化，随版本更新）。 |
| `THIRDPARTY_LICENSES` | 版权归属与第三方依赖许可证声明。 |
