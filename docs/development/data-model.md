# 数据存储总览（房间 / 用户 / 持久化）

> 本页说明运行期内存数据与 PostgreSQL 持久化数据的边界（从[功能总览](../features.md)拆分）；表结构/迁移以 `phira-mp-plus-server/migrations/` 与 `_pmp_schema_version` 为准；保留策略见[配置参考](../reference/config.md)，隐私边界见[隐私政策](../privacy-policy.md)。

### 房间数据（内存状态，非持久化）

房间是 **Actor 模型**：权威状态在 `RoomActorState`（每房间独占），外部只读走快照缓存。

| 数据 | 说明 |
|---|---|
| `id` / `uuid` | 房间名（玩家可见）/ 唯一标识 |
| `creator_id` | 建房者（房主回退标识） |
| `lifecycle` | `SelectChart` / `WaitForReady{started, admin_started}` / `Playing{results, aborted}` |
| `control` | host_id、locked、cycle、hidden、persistent_empty、system_host、phira_api_endpoint、max_users、generation |
| `members` | users（玩家）+ monitors（观战），弱引用 |
| `chart` / `chart_name` | 当前谱面 ID 与名称 |
| `round` | `round_id`（当前轮标识；`round_uuid` 为兼容/DB 别名） |
| 计时 | `ready_countdown_started_at`、`playing_timeout_deadline`、`chart_duration`（秒）、`playing_started_at` |
| `progress_subscribers` | 进度通知订阅者（user_id → 上次通知时间） |
| `live` / `degraded` | 活跃标志 / 降级（Join 补偿失败阻塞） |
| `play_history` | 历史游玩记录（**不持久化**，房间解散即清除） |
| `room_event_seq` | 权威状态事件序号（快照 cutover 用） |

### 用户数据（内存 + 持久化）

| 数据 | 内存/持久化 | 说明 |
|---|---|---|
| `id`（Phira ID）| 内存 | 唯一标识 |
| `name` | 内存 + 持久化（`mp_users`、事件）| 用户名 |
| `language` | 内存 + 持久化 | 语言（l10n） |
| `auth_token` | **仅内存** | Phira token，不下盘；认证缓存只存其 SHA256 hash |
| `binding`（session generation）| 内存 | 会话代际（重连/代际失效判定） |
| `room` | 内存 | 当前所在房间（弱引用） |
| `monitor` | 内存 | 观战者标志 |
| `dangle_mark` / `admin_cli_pending` / `join_pending_game` | 内存 | 断开宽限 / CLI 续行 / 进行中加入确认 |
| 游玩时长 | 持久化（`playtime`）| 房间内时间（进房计时、离开/断开累加） |
| 在线/访问记录 | 持久化（`mp_users`、`mp_user_visits`）| |
| 房间历史 | 持久化（`mp_user_room_history`）| |
| IP 历史 | 持久化（`user_ip_history`，明文）| 供 `ban_ip` / 审核 |
| 轮次结果 | 持久化（`mp_round_results`）| 按轮次 |
| 认证缓存 | 持久化（`data/extensions.json` auth_cache）| token SHA256 → {user_id, name, language, cached_at}，LRU 上限 |

### 持久化数据（非配置类）

**`data/` 文件：**

| 文件 | 内容 | 说明 |
|---|---|---|
| `data/extensions.json` | 扩展数据存储 | user_data、room_data（含黑/白名单）、auth_cache |
| `data/update/` | 更新下载的二进制 + `updated-version` 标记 | 更新完成后清理 |
| `data/plugins/` | WASM 插件文件 | 运行时加载 |
| `data/admin-phira-ids.json` | 管理员 Phira ID | 运维管理（配置类） |
| `welcome`（server_config.yml） | 欢迎语每语言配置 | 运维配置 |
| `data/low-compat-ack` | 低兼容终端确认 | 一次性确认标记 |

**PostgreSQL 表：**

| 表 | 内容 |
|---|---|
| `mp_users` | 用户记录（认证、在线/离线） |
| `playtime` | 游玩时长（total_secs，房间内时间） |
| `mp_user_visits` | 用户访问记录 |
| `mp_user_room_history` | 用户房间历史 |
| `user_ip_history` | 用户 IP 历史（明文） |
| `mp_rounds` | 轮次记录 |
| `mp_round_results` | 轮次玩家结果 |
| `mp_round_player_data` | 轮次玩家数据：聚合 touches/judges + 嵌套原始批（touch_batches/judge_batches），data_uuid 主键 |
| `mp_room_snapshots` | 持久房间快照 |
| `mp_events` | 领域事件日志（`room.join` / `round.open` / `round.close` / `round.completed` / `room.snapshot` / `chat.message` 等，带全局序列，PPB 事件溯源数据源） |
| `mp_server_instances` | 服务器实例跟踪（心跳） |
| `mp_settings` | 设置 |
| `mp_user_bans` | 用户封禁权威表 |
| `mp_ip_bans` | IP 封禁权威表 |
| `mp_room_bans` | 房间黑名单权威表 |
| `mp_room_whitelist` | 房间白名单权威表 |
| `mp_runtime_telemetry_batches` | **高频运行时遥测批量**：Touch/Judge 遥测项由 HighFrequencyWriter 批量（256 条/500ms）COPY 入库（pipeline=`runtime.telemetry_batcher`），可观测性/审计用；**不影响** `mp_round_player_data` 的回放数据 |
| `mp_runtime_telemetry_items` | 同上遥测的逐条明细 |
| `mp_runtime_benchmark_reports` | benchmark 报告 |
| `mp_runtime_retention_policies` | 保留策略元数据 |
| `mp_runtime_persistence_meta` | 持久化运行元数据 |

---

