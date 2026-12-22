//! Server configuration types.
//!
//! Extracted from the original `server.rs` — see the parent module for
//! the re-exported type list.

use crate::embedded_postgres::EmbeddedPostgresConfig;
use crate::error::AppError;
use crate::persistence::high_frequency::HighFrequencyConfig;
use crate::phira_client::PhiraHttpPolicyConfig;
use crate::plugin::WasmRuntimeConfig;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use tokio::sync::RwLock;
use uuid::Uuid;

/// Chart information from the Phira API
#[derive(Debug, Deserialize, Clone)]
pub struct Chart {
    pub id: i32,
    pub name: String,
    /// Download URL for the .phira chart file (zip).
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub difficulty: f32,
    #[serde(default)]
    pub charter: String,
    #[serde(default)]
    pub composer: String,
    #[serde(default)]
    pub rating: Option<f32>,
    #[serde(default, rename = "chartUpdated")]
    pub chart_updated: Option<String>,
}

/// Record information from the Phira API
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Record {
    pub id: i32,
    pub player: i32,
    pub score: i32,
    pub perfect: i32,
    pub good: i32,
    pub bad: i32,
    pub miss: i32,
    pub max_combo: i32,
    pub accuracy: f32,
    pub full_combo: bool,
    pub std: f32,
    pub std_score: f32,
}

/// Convenience alias for a tokio RwLock-wrapped HashMap.
pub type SafeMap<K, V> = RwLock<HashMap<K, V>>;

/// Convenience alias for a UUID-keyed SafeMap.
pub type IdMap<V> = SafeMap<Uuid, V>;

pub(crate) fn normalize_phira_api_endpoint(value: &str) -> Result<String, String> {
    let endpoint = value.trim().trim_end_matches('/').to_string();
    if endpoint.is_empty() {
        return Err("phira_api_endpoint cannot be empty".to_string());
    }
    let url =
        reqwest::Url::parse(&endpoint).map_err(|e| format!("invalid phira_api_endpoint: {e}"))?;
    match url.scheme() {
        "http" | "https" => Ok(endpoint),
        other => Err(format!("unsupported phira_api_endpoint scheme: {other}")),
    }
}

pub(crate) fn parse_room_endpoint_value(value: &str) -> Result<Option<String>, String> {
    let raw = value.trim();
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("default")
        || raw.eq_ignore_ascii_case("global")
        || raw.eq_ignore_ascii_case("none")
        || raw.eq_ignore_ascii_case("null")
        || raw.eq_ignore_ascii_case("clear")
        || raw == "全局"
        || raw == "默认"
        || raw == "清除"
    {
        Ok(None)
    } else {
        normalize_phira_api_endpoint(raw).map(Some)
    }
}

// ── Configuration types ────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// Bounded queue size for the ordered PostgreSQL persistence writer.
    #[serde(default = "default_runtime_persistence_queue_capacity")]
    pub persistence_queue_capacity: usize,
    /// Unified Phira HTTP retry/timeout/circuit-breaker policy.
    #[serde(default)]
    pub phira_http: PhiraHttpPolicyConfig,
    /// High-frequency telemetry writer (Touch/Judge) configuration.
    #[serde(default)]
    pub high_frequency: HighFrequencyConfig,
    /// When true, a failure to restore a configured persistent room aborts
    /// startup recovery (fail-closed).  Default false: individual room
    /// restoration failures are logged but do not block startup.
    #[serde(default)]
    pub persistent_rooms_required: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            persistence_queue_capacity: default_runtime_persistence_queue_capacity(),
            phira_http: PhiraHttpPolicyConfig::default(),
            high_frequency: HighFrequencyConfig::default(),
            persistent_rooms_required: false,
        }
    }
}

/// Hot-reloadable runtime configuration subset.
///
/// Fields that can be safely changed at runtime without restarting the server.
/// Updated via the `config reload` CLI command or file watcher.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LiveConfig {
    /// Hot-reloadable Phira API endpoint override (used by Mock Phira in benchmarks).
    /// When empty, consumers fall back to `PlusConfig::phira_api_endpoint`.
    #[serde(default)]
    pub phira_api_endpoint: String,
    /// Chat feature toggle.
    #[serde(default)]
    pub chat_enabled: bool,
    /// Server display name.
    #[serde(default)]
    pub server_name: Option<String>,
    /// Allowed monitor user IDs.
    #[serde(default)]
    pub monitors: Vec<i32>,
    /// Game admin Phira IDs.
    #[serde(default)]
    pub admin_phira_ids: Vec<i32>,
    /// 游玩时间排行榜过滤用户（不显示的 Phira ID，如测试站 Bot）。
    #[serde(default)]
    pub filtered_player_ids: Vec<i32>,
    /// Connection rate limit (per window).
    #[serde(default = "default_rate_limit")]
    pub connection_rate_limit: u32,
    /// Rate limit window in seconds.
    #[serde(default = "default_rate_window")]
    pub connection_rate_window: u32,
    /// Runtime internal policy.
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// 是否允许玩家建房（CLI 可动态切换）。
    #[serde(default = "default_room_creation_enabled")]
    pub room_creation_enabled: bool,
    /// 自动更新配置（`update auto on|off` 运行时切换 enabled）。
    #[serde(default)]
    pub auto_update: AutoUpdateConfig,
}

impl LiveConfig {
    /// Extract hot-reloadable fields from a full config.
    pub fn from_full(config: &PlusConfig) -> Self {
        Self {
            phira_api_endpoint: config.phira_api_endpoint.clone(),
            chat_enabled: config.chat_enabled,
            server_name: config.server_name.clone(),
            monitors: config.monitors.clone(),
            admin_phira_ids: config.admin_phira_ids.clone(),
            filtered_player_ids: config.filtered_player_ids.clone(),
            connection_rate_limit: config.connection_rate_limit,
            connection_rate_window: config.connection_rate_window,
            runtime: config.runtime.clone(),
            room_creation_enabled: config.room_creation_enabled,
            auto_update: config.auto_update.clone(),
        }
    }
}

/// Operating profile that controls safe defaults.
/// Production profile enforces additional validation (finite limits, loopback bind, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigProfile {
    Development,
    Staging,
    Production,
}

/// 官方 Phira 客户端兼容参数。
///
/// 官方 Phira 客户端是不可修改的兼容目标。PMP 必须复现官方 `phira-mp` 的
/// 可观察响应时序：
/// - 响应不能早于客户端安装回调（send→install-callback）；
/// - 响应不能晚于客户端约 7 秒的固定 deadline。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompatibilityConfig {
    /// 是否针对未修改的官方客户端启用兼容延迟。设为 `false` 可做差分/压测。
    #[serde(default = "default_official_phira_client")]
    pub official_phira_client: bool,
    /// 请求型命令响应的最低服务端延迟（毫秒）。从收到命令开始计时。
    /// 默认 0：官方客户端 rcall 在 send 后本地注册回调（微秒级），远快于
    /// 网络响应往返，无回调安装竞态。
    #[serde(default = "default_minimum_response_latency_ms")]
    pub minimum_response_latency_ms: u64,
    /// 单条普通客户端命令的总业务 deadline（毫秒），覆盖 mailbox 发送与
    /// reply 两个阶段。必须明显小于官方客户端约 7 秒的固定等待。
    #[serde(default = "default_session_command_deadline_ms")]
    pub session_command_deadline_ms: u64,
    /// 权威提交后保留的响应/发送/flush 预算（毫秒）。总
    /// `session_command_deadline_ms` 拆分为 commit budget（= 总预算 - 本值）
    /// 与 response budget（= 本值）。authoritative 提交（RoomActor 提交 /
    /// user.room 变更 / 官方广播）必须在 commit deadline 前完成，
    /// 留下至少本值的时间用于最小响应时延与响应 flush——避免「服务端已提交、
    /// 客户端已超时」。默认 1000ms，范围 200..=2500ms，
    /// 且必须严格小于 `session_command_deadline_ms`。
    #[serde(default = "default_commit_response_reserve_ms")]
    pub commit_response_reserve_ms: u64,
    /// 总认证绝对预算（毫秒）。认证流程（Phira API + 重试 + 退避 +
    /// 最低响应时延 + 响应 flush）共用该预算，必须早于官方客户端约 7 秒 deadline。
    /// 默认 5000ms，范围 1000..=6500ms。
    #[serde(default = "default_auth_deadline_ms")]
    pub auth_deadline_ms: u64,
    /// 出站认证屏障（SessionOutboundGate）缓冲事件数量上限。认证握手期间房间
    /// 广播进入该缓冲；超过上限则直接丢弃高频事件（或按分类策略处理），防止
    /// 慢认证连接造成无界内存增长。默认 256。
    #[serde(default = "default_gate_max_pending_events")]
    pub gate_max_pending_events: usize,
    /// 缓冲字节上限（粗估：每 ServerCommand 近似估算）。默认 1 MiB。
    #[serde(default = "default_gate_max_pending_bytes")]
    pub gate_max_pending_bytes: usize,
    /// 认证屏障最大持续时间（毫秒）。超过后强制关闭认证（fail-closed）。默认 8000。
    #[serde(default = "default_gate_max_auth_duration_ms")]
    pub gate_max_auth_duration_ms: u64,
    /// ProtocolHack 补偿消息延迟（毫秒）。`None` 时回退到
    /// `minimum_response_latency_ms`（默认 0ms）；设为 `Some(0)` 可做差分测试
    /// （与官方/无补偿时序对比）。补偿消息在官方响应 flush 之后调度，
    /// 不阻塞 Room Actor（ProtocolHack）。
    #[serde(default)]
    pub protocol_hack_delay_ms: Option<u64>,
}

impl Default for CompatibilityConfig {
    fn default() -> Self {
        Self {
            official_phira_client: default_official_phira_client(),
            minimum_response_latency_ms: default_minimum_response_latency_ms(),
            session_command_deadline_ms: default_session_command_deadline_ms(),
            commit_response_reserve_ms: default_commit_response_reserve_ms(),
            auth_deadline_ms: default_auth_deadline_ms(),
            gate_max_pending_events: default_gate_max_pending_events(),
            gate_max_pending_bytes: default_gate_max_pending_bytes(),
            gate_max_auth_duration_ms: default_gate_max_auth_duration_ms(),
            protocol_hack_delay_ms: None,
        }
    }
}

fn default_official_phira_client() -> bool {
    true
}

fn default_minimum_response_latency_ms() -> u64 {
    0
}

fn default_session_command_deadline_ms() -> u64 {
    4500
}

fn default_commit_response_reserve_ms() -> u64 {
    1000
}

fn default_auth_deadline_ms() -> u64 {
    5000
}

fn default_gate_max_pending_events() -> usize {
    256
}

fn default_gate_max_pending_bytes() -> usize {
    1_048_576
}

fn default_gate_max_auth_duration_ms() -> u64 {
    8000
}

impl Default for ConfigProfile {
    fn default() -> Self {
        Self::Development
    }
}

/// 欢迎语配置（单文件：server_config.yml 的 `welcome` 段）。
/// 缺省（不配置）时使用内置国际化，按用户语言渲染。字段均可省略：
/// 例如只配置 `messages` 时，`show_time`/`time_format` 回落到默认值。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WelcomeConfig {
    /// lang → 欢迎语模板列表（含占位符）。未命中该语言回落内置国际化。
    pub messages: std::collections::HashMap<String, Vec<String>>,
    /// 是否显示时间。
    pub show_time: bool,
    /// 时间格式（strftime）。
    pub time_format: String,
    /// 人文化开关（默认开）：该用户语言未配置 `messages`（回落内置默认欢迎语）时，内置默认欢迎语自动前置
    /// `[greeting]`（按本地时段）并在末尾追加 `[random]`（每次连接随机一条）；
    /// 自定义 `messages` 不受自动装饰影响，但可在模板里显式使用 `[greeting]`
    /// 与 `[random]`。`false` 完全恢复旧输出：不自动加句，`[greeting]`/
    /// `[random]` 按普通字面文本处理（`[server_name]`/`[time]` 修复保留）。
    #[serde(default = "default_true")]
    pub humanize: bool,
    /// lang → 随机欢迎句候选列表；仅在 `humanize=true` 且模板（或内置默认）
    /// 使用 `[random]` 时生效。未命中/为空时回落内置三语随机句。
    #[serde(default)]
    pub random_messages: std::collections::HashMap<String, Vec<String>>,
}

impl Default for WelcomeConfig {
    fn default() -> Self {
        Self {
            messages: std::collections::HashMap::new(),
            show_time: true,
            time_format: "%Y-%m-%d %H:%M".to_string(),
            humanize: true,
            random_messages: std::collections::HashMap::new(),
        }
    }
}

/// 单表保留策略：按行数上限 和/或 保留天数裁剪。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableRetention {
    /// 行数上限：超过后清理最旧行至 80%（需 time_col 可用）。
    pub max_rows: Option<u64>,
    /// 保留天数：超期删除（需 time_col 可用）。
    pub days: Option<u32>,
    /// 时间列名（BIGINT 毫秒）。缺省时该表的裁剪跳过。
    pub time_col: Option<String>,
}

/// DEC-08: core data is kept forever; event streams and runtime telemetry are
/// retained for 30 days by default. Operators can override any table in
/// `table_retention`; setting `days: 0` disables the default for that table.
pub fn default_table_retention() -> HashMap<String, TableRetention> {
    fn thirty_days(time_col: &str) -> TableRetention {
        TableRetention {
            max_rows: None,
            days: Some(30),
            time_col: Some(time_col.to_string()),
        }
    }
    let mut retention = HashMap::new();
    retention.insert("mp_events".to_string(), thirty_days("created_at"));
    retention.insert(
        "mp_runtime_telemetry_batches".to_string(),
        thirty_days("created_at"),
    );
    retention.insert(
        "mp_runtime_telemetry_items".to_string(),
        thirty_days("created_at"),
    );
    retention
}

/// Deserialize `table_retention` on top of the built-in defaults.
///
/// An explicit entry replaces the default policy for that table, while tables
/// the operator did not mention keep the DEC-08 default. This makes a partial
/// config such as `mp_events: { days: 7 }` an override instead of silently
/// disabling retention for every other table.
fn deserialize_table_retention<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, TableRetention>, D::Error>
where
    D: Deserializer<'de>,
{
    let configured = HashMap::<String, TableRetention>::deserialize(deserializer)?;
    let mut retention = default_table_retention();
    retention.extend(configured);
    Ok(retention)
}

/// Phira-mp+ 增强配置（支持 YAML 文件、环境变量、CLI 参数三层覆盖）。
///
/// 未知配置字段**忽略**（不 deny_unknown_fields）：自动更新换二进制后，
/// 旧 server_config.yml 里已删除的字段不会导致启动失败（运维只需按需清理）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlusConfig {
    #[serde(default)]
    pub profile: ConfigProfile,
    pub port: u16,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    /// HTTP/SSE listener bind address. Defaults to loopback for production
    /// safety; change to "0.0.0.0" only when a reverse proxy requires
    /// it and the network boundary is explicitly controlled.
    #[serde(default = "default_http_bind_address")]
    pub http_bind_address: String,
    #[serde(default = "default_monitors")]
    pub monitors: Vec<i32>,
    /// Explicit CLI monitor override retained across `config reload`.
    #[serde(skip)]
    pub cli_monitors_override: Option<Vec<i32>>,
    #[serde(default = "default_plugins_dir")]
    pub plugins_dir: String,
    pub extensions_file: Option<String>,
    /// Source YAML path used by `config reload`.
    #[serde(skip, default = "default_config_path")]
    pub config_path: String,
    /// Start even when undrained legacy WAL/dead-letter files from a
    /// pre-PostgreSQL-authority release are present (`--ignore-legacy-wal`).
    #[serde(skip)]
    pub ignore_legacy_wal: bool,
    #[serde(default = "default_true")]
    pub cli_enabled: bool,
    #[serde(default)]
    pub max_rooms: Option<usize>,
    #[serde(default)]
    pub max_users_per_room: Option<usize>,
    /// 每个房间内存保留的最近游玩轮次上限（房间信息 `rounds` 展示用）。
    #[serde(default = "default_play_history_cache_size")]
    pub play_history_cache_size: usize,
    /// 每个房间内存保留的最近聊天消息条数（新人加入时回放；0 = 不缓存）。
    #[serde(default = "default_chat_history_limit")]
    pub chat_history_limit: usize,
    /// 准备倒计时（秒）。房主/管理员发起游戏后，未在此时长内准备的玩家自动弃权。
    #[serde(default = "default_ready_countdown_secs")]
    pub ready_countdown_secs: u64,
    /// 对局超时偏移量（秒）。谱面时长 + 此偏移 = 最大对局时间。
    /// 首个完成者出现后，偏移量会重新计算（给其他玩家追赶时间）。
    /// 设为 0 表示不启用对局超时。
    #[serde(default = "default_playing_timeout_offset_secs")]
    pub playing_timeout_offset_secs: u64,
    #[serde(default = "default_room_creation_enabled")]
    pub room_creation_enabled: bool,
    /// Maximum number of authenticated/registered sessions.
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    /// Maximum number of concurrent pre-authentication handshakes.
    #[serde(default = "default_max_pending_auth")]
    pub max_pending_auth: usize,
    /// Total deadline used by the ordered shutdown sequence.
    #[serde(default = "default_graceful_shutdown_timeout_secs")]
    pub graceful_shutdown_timeout_secs: u64,
    /// 日志保留天数（`log/` 目录，0 = 不清理），默认 7 天。
    #[serde(default = "default_log_retention_days")]
    pub log_retention_days: u32,
    /// Port for the optional forwarded-header compatibility listener.
    #[serde(default = "default_trusted_forwarded_http_port")]
    pub trusted_forwarded_http_port: u16,
    /// Comma-separated CIDR allowlist for HAProxy PROXY protocol v1/v2.
    ///
    /// When set, connections whose peer IP matches an entry in this list
    /// are inspected for a PROXY protocol header.  The real client address
    /// from that header replaces the socket peer address for authentication
    /// and rate-limiting.
    ///
    /// Example: `"10.0.0.0/8,192.168.0.0/16"`
    #[serde(default)]
    pub proxy_allow_cidr: Option<String>,
    /// Cross-origin origins allowed to call the HTTP API (scheme://host[:port]).
    /// Empty means no cross-origin access; same-origin and non-browser clients
    /// are unaffected.
    #[serde(default)]
    pub cors_allow_origins: Vec<String>,
    #[serde(default = "default_rate_limit")]
    pub connection_rate_limit: u32,
    #[serde(default = "default_rate_window")]
    pub connection_rate_window: u32,
    #[serde(default)]
    pub server_name: Option<String>,
    /// 可选：欢迎语国际化（Fluent .ftl）文件目录。目录内按
    /// `welcome-{lang}.ftl` 命名（如 welcome-zh-CN.ftl），每条含 `welcome-message`
    /// 欢迎语配置（单文件：server_config.yml 内）。`messages` 为 lang → 模板列表
    /// （含占位符），缺省语言回落内置国际化；`show_time` 控制时间显示。
    #[serde(default)]
    pub welcome: WelcomeConfig,
    #[serde(default = "default_phira_api")]
    pub phira_api_endpoint: String,
    #[serde(default = "default_true")]
    pub chat_enabled: bool,
    #[serde(default)]
    pub database_url: String,
    /// Managed local PostgreSQL subprocess ("embedded" mode). Disabled by
    /// default; when enabled, `database_url` must be empty and the server
    /// starts/stops a loopback-only cluster using system PostgreSQL binaries.
    #[serde(default)]
    pub embedded_postgres: EmbeddedPostgresConfig,
    /// PostgreSQL `statement_timeout` applied to every pooled connection, in
    /// milliseconds. `0` disables the timeout.
    #[serde(default = "default_db_statement_timeout_ms")]
    pub db_statement_timeout_ms: u64,
    /// PostgreSQL `lock_timeout` applied to every pooled connection, in
    /// milliseconds. `0` disables the timeout.
    #[serde(default = "default_db_lock_timeout_ms")]
    pub db_lock_timeout_ms: u64,
    /// PostgreSQL `idle_in_transaction_session_timeout` applied to every
    /// pooled connection, in milliseconds. `0` disables the timeout.
    #[serde(default = "default_db_idle_in_transaction_timeout_ms")]
    pub db_idle_in_transaction_timeout_ms: u64,
    /// Maximum number of PostgreSQL pool connections.
    #[serde(default = "default_db_max_connections")]
    pub db_max_connections: u32,
    /// Maximum time to wait for a pooled connection, in milliseconds.
    #[serde(default = "default_db_acquire_timeout_ms")]
    pub db_acquire_timeout_ms: u64,
    /// 每表保留策略（行数上限 和/或 保留天数）。键为任意 PMP PostgreSQL 表名，
    /// 值为 `{ max_rows?, days?, time_col? }`。time_col 为表的时间列
    /// （BIGINT 毫秒），缺省时该表的裁剪跳过。替换旧全局
    /// persistence/touch_judge/round_data retention_days 与 table_row_caps。
    /// 未显式配置时使用 DEC-08 默认值：`mp_events` 与运行遥测表保留 30 天，
    /// 核心数据永久保留。
    #[serde(
        default = "default_table_retention",
        deserialize_with = "deserialize_table_retention"
    )]
    pub table_retention: std::collections::HashMap<String, TableRetention>,
    #[serde(default)]
    pub admin_phira_ids: Vec<i32>,
    /// 游玩时间排行榜过滤用户（不显示的 Phira ID，如测试站 Bot）。
    #[serde(default)]
    pub filtered_player_ids: Vec<i32>,
    #[serde(default)]
    pub wasm_runtime: WasmRuntimeConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// Idle mode configuration.
    #[serde(default)]
    pub idle: IdleConfig,
    /// OpenUDS (Unix Domain Socket) API configuration.
    #[serde(default)]
    pub openuds: OpenUdsConfig,
    /// 官方 Phira 客户端兼容参数。
    #[serde(default)]
    pub compatibility: CompatibilityConfig,
    /// 自动更新配置。
    #[serde(default)]
    pub auto_update: AutoUpdateConfig,
}

/// Template placeholders that are syntactically valid URLs but are not real
/// database credentials. Matches the `--init-config` placeholder and common
/// "your_..." examples.
fn is_placeholder_database_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("change_me") || lower.contains("your_") || lower.contains("your-")
}

fn default_chat_history_limit() -> usize {
    50
}

fn default_play_history_cache_size() -> usize {
    100
}

impl Default for PlusConfig {
    fn default() -> Self {
        Self {
            port: 12346,
            profile: ConfigProfile::Development,
            http_port: 12347,
            http_bind_address: default_http_bind_address(),
            monitors: default_monitors(),
            cli_monitors_override: None,
            plugins_dir: "plugins".to_string(),
            extensions_file: Some("data/extensions.json".to_string()),
            config_path: default_config_path(),
            ignore_legacy_wal: false,
            cli_enabled: true,
            max_rooms: None,
            max_users_per_room: None,
            play_history_cache_size: default_play_history_cache_size(),
            chat_history_limit: default_chat_history_limit(),
            max_sessions: default_max_sessions(),
            max_pending_auth: default_max_pending_auth(),
            graceful_shutdown_timeout_secs: default_graceful_shutdown_timeout_secs(),
            log_retention_days: default_log_retention_days(),
            connection_rate_limit: 30,
            connection_rate_window: 10,
            server_name: None,
            welcome: WelcomeConfig::default(),
            phira_api_endpoint: "https://phira.5wyxi.com".to_string(),
            chat_enabled: true,
            database_url: String::new(),
            embedded_postgres: EmbeddedPostgresConfig::default(),
            db_statement_timeout_ms: default_db_statement_timeout_ms(),
            db_lock_timeout_ms: default_db_lock_timeout_ms(),
            db_idle_in_transaction_timeout_ms: default_db_idle_in_transaction_timeout_ms(),
            db_max_connections: default_db_max_connections(),
            db_acquire_timeout_ms: default_db_acquire_timeout_ms(),
            table_retention: default_table_retention(),
            admin_phira_ids: Vec::new(),
            filtered_player_ids: Vec::new(),
            wasm_runtime: WasmRuntimeConfig::default(),
            runtime: RuntimeConfig::default(),
            idle: IdleConfig::default(),
            openuds: OpenUdsConfig::default(),
            compatibility: CompatibilityConfig::default(),
            auto_update: AutoUpdateConfig::default(),
            trusted_forwarded_http_port: 0,
            proxy_allow_cidr: None,
            cors_allow_origins: Vec::new(),
            ready_countdown_secs: default_ready_countdown_secs(),
            playing_timeout_offset_secs: default_playing_timeout_offset_secs(),
            room_creation_enabled: default_room_creation_enabled(),
        }
    }
}

impl PlusConfig {
    /// Normalize values that are accepted in a user-friendly form but must be
    /// canonical before any subsystem stores them.
    pub fn normalize(&mut self) -> Result<(), AppError> {
        // Environment variable overrides for secrets (highest priority).
        // PM_DATABASE_URL / PM_DATABASE_URL_FILE overrides database_url.
        if let Ok(val) = std::env::var("PM_DATABASE_URL") {
            if !val.trim().is_empty() {
                self.database_url = val.trim().to_string();
            }
        } else if let Ok(path) = std::env::var("PM_DATABASE_URL_FILE") {
            if let Ok(val) = std::fs::read_to_string(&path) {
                let trimmed = val.trim().to_string();
                if !trimmed.is_empty() {
                    self.database_url = trimmed;
                }
            }
        }
        self.phira_api_endpoint = normalize_phira_api_endpoint(&self.phira_api_endpoint)
            .map_err(AppError::ConfigValidation)?;
        Ok(())
    }

    /// Whether the managed embedded PostgreSQL subprocess should be used.
    ///
    /// Embedded mode is the default (`embedded_postgres.enabled` defaults to
    /// `true`). An explicit external `database_url` — including one supplied
    /// through `PM_DATABASE_URL`/`PM_DATABASE_URL_FILE` and normalized into
    /// `database_url` — takes precedence, so existing external deployments keep
    /// working unchanged. Set `embedded_postgres.enabled: false` to require
    /// external PostgreSQL explicitly.
    pub fn uses_embedded_postgres(&self) -> bool {
        self.embedded_postgres.enabled && self.database_url.trim().is_empty()
    }

    /// Effective PostgreSQL connection URL: the managed embedded cluster
    /// loopback URL when embedded mode applies, otherwise the explicitly
    /// configured external `database_url`.
    pub fn effective_database_url(&self) -> String {
        if self.uses_embedded_postgres() {
            self.embedded_postgres.database_url()
        } else {
            self.database_url.clone()
        }
    }

    /// Database pool and per-session timeout policy derived from this config.
    pub fn db_pool_config(&self) -> crate::db::DbPoolConfig {
        crate::db::DbPoolConfig {
            statement_timeout_ms: self.db_statement_timeout_ms,
            lock_timeout_ms: self.db_lock_timeout_ms,
            idle_in_transaction_timeout_ms: self.db_idle_in_transaction_timeout_ms,
            max_connections: self.db_max_connections,
            acquire_timeout_ms: self.db_acquire_timeout_ms,
        }
    }

    /// Return a YAML representation of the config with secret fields masked.
    pub fn redacted_string(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        // Mask known secret fields (top-level and nested). Keep the shape so
        // operators can still diff the rest of the config safely.
        if let Some(obj) = value.as_object_mut() {
            mask_secret_field(obj, "database_url");
            if let Some(openuds) = obj.get_mut("openuds").and_then(|v| v.as_object_mut()) {
                mask_secret_field(openuds, "auth_token");
            }
        }
        // Convert to YAML-like format (serde_json→serde_yaml)
        serde_yaml::to_string(&value).unwrap_or_else(|_| "<redacted config error>".to_string())
    }

    /// 从 YAML 文件加载配置
    pub fn from_yaml(path: &str) -> Result<Self, anyhow::Error> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read config '{path}': {e}"))?;
        let config: Self = serde_yaml::from_str(&content)
            .map_err(|e| anyhow::anyhow!("failed to parse config '{path}': {e}"))?;
        Ok(config)
    }

    /// 启动时校验配置合法性。
    pub fn validate(&self) -> Result<(), AppError> {
        for origin in &self.cors_allow_origins {
            let parsed = reqwest::Url::parse(origin).map_err(|error| {
                AppError::ConfigValidation(format!(
                    "invalid cors_allow_origins entry '{origin}': {error}"
                ))
            })?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || parsed.query().is_some()
                || parsed.fragment().is_some()
                || !matches!(parsed.path(), "" | "/")
            {
                return Err(AppError::ConfigValidation(format!(
                    "cors_allow_origins entries must be origins like https://hns.example (got '{origin}')"
                )));
            }
        }
        if self.port == 0 {
            return Err(AppError::ConfigValidation(format!(
                "端口 {} 超出范围 (1-65535)",
                self.port
            )));
        }
        if self.http_port > 0 && self.port == self.http_port {
            return Err(AppError::ConfigValidation(
                "TCP 端口和 HTTP 端口不能相同".into(),
            ));
        }
        if self.trusted_forwarded_http_port > 0 && self.http_port == 0 {
            return Err(AppError::ConfigValidation(
                "启用 trusted_forwarded_http_port 时必须同时启用 http_port".into(),
            ));
        }
        if self.trusted_forwarded_http_port > 0
            && (self.trusted_forwarded_http_port == self.port
                || self.trusted_forwarded_http_port == self.http_port)
        {
            return Err(AppError::ConfigValidation(
                "可信转发 HTTP 端口不能与 TCP/HTTP 端口相同".into(),
            ));
        }
        if self.http_port > 0 && self.http_bind_address.trim().is_empty() {
            return Err(AppError::ConfigValidation(
                "http_bind_address 不能为空".into(),
            ));
        }
        // Fail-closed: production must never silently expose the HTTP/SSE/WS
        // surface on every interface. Operators who really need it must front
        // it with a reverse proxy bound to loopback.
        if self.profile == ConfigProfile::Production && self.http_bind_address == "0.0.0.0" {
            return Err(AppError::ConfigValidation(
                "production profile 不允许 http_bind_address = 0.0.0.0；请绑定 127.0.0.1 并由反向代理对外提供服务"
                    .into(),
            ));
        }
        if self.http_port > 0 && self.http_bind_address != "0.0.0.0" {
            // Validate that the address can be parsed, but don't force a specific format.
            let addr = format!("{}:{}", self.http_bind_address, self.http_port);
            if addr.parse::<std::net::SocketAddr>().is_err() {
                return Err(AppError::ConfigValidation(format!(
                    "http_bind_address \"{}\" 无法解析为有效的 IP 地址",
                    self.http_bind_address
                )));
            }
        }
        if self.max_rooms == Some(0) {
            return Err(AppError::ConfigValidation("max_rooms 必须大于 0".into()));
        }
        if self.max_rooms.is_none() {
            if self.profile == ConfigProfile::Production {
                return Err(AppError::ConfigValidation(
                    "production profile requires finite max_rooms (set max_rooms to a positive integer)"
                        .into(),
                ));
            }
        }
        if self.max_users_per_room == Some(0) {
            return Err(AppError::ConfigValidation(
                "max_users_per_room 必须大于 0".into(),
            ));
        }
        if self
            .max_users_per_room
            .is_some_and(|max_users| max_users > self.max_sessions)
        {
            return Err(AppError::ConfigValidation(
                "max_users_per_room 不能超过 max_sessions".into(),
            ));
        }
        if self.max_sessions == 0 || self.max_sessions > 1_000_000 {
            return Err(AppError::ConfigValidation(
                "max_sessions 必须在 1..=1000000 范围内".into(),
            ));
        }
        if self.max_pending_auth == 0 || self.max_pending_auth > self.max_sessions {
            return Err(AppError::ConfigValidation(
                "max_pending_auth 必须大于 0 且不能超过 max_sessions".into(),
            ));
        }
        if !(1..=20).contains(&self.graceful_shutdown_timeout_secs) {
            return Err(AppError::ConfigValidation(
                "graceful_shutdown_timeout_secs 必须在 1..=20 范围内，且必须低于 systemd/Compose 的 30s 外部停止超时"
                    .into(),
            ));
        }
        if self.plugins_dir.trim().is_empty() {
            return Err(AppError::ConfigValidation("plugins_dir 不能为空".into()));
        }
        if !(1..=4096).contains(&self.wasm_runtime.max_memory_mb) {
            return Err(AppError::ConfigValidation(
                "wasm_runtime.max_memory_mb 必须在 1..=4096 范围内".into(),
            ));
        }
        if self.wasm_runtime.fuel_per_call == 0 {
            return Err(AppError::ConfigValidation(
                "wasm_runtime.fuel_per_call 必须大于 0；PMP 不允许无计量插件执行".into(),
            ));
        }
        if !((64 * 1024)..=(64 * 1024 * 1024)).contains(&self.wasm_runtime.max_stack_bytes) {
            return Err(AppError::ConfigValidation(
                "wasm_runtime.max_stack_bytes 必须在 65536..=67108864 范围内".into(),
            ));
        }
        if !(1..=300).contains(&self.wasm_runtime.http_timeout_secs)
            || !(1..=(128 * 1024 * 1024)).contains(&self.wasm_runtime.max_http_response_bytes)
            || !(1..=(128 * 1024 * 1024)).contains(&self.wasm_runtime.max_file_bytes)
            || !(1..=256).contains(&self.wasm_runtime.max_event_concurrency)
            || !(16..=1_000_000).contains(&self.wasm_runtime.event_queue_capacity)
            || !(1..=300_000).contains(&self.wasm_runtime.call_timeout_ms)
            || !(1..=300_000).contains(&self.wasm_runtime.init_timeout_ms)
        {
            return Err(AppError::ConfigValidation(
                "wasm_runtime 的超时、大小、并发或队列限制超出安全范围".into(),
            ));
        }
        let runtime = &self.runtime;
        if !(16..=1_000_000).contains(&runtime.persistence_queue_capacity) {
            return Err(AppError::ConfigValidation(
                "runtime.persistence_queue_capacity 必须在 16..=1000000 范围内".into(),
            ));
        }
        // Embedded PostgreSQL is the default; an explicit external database URL
        // (config or env) takes precedence and leaves embedded settings unused,
        // so embedded options are only validated when embedded mode applies.
        if self.uses_embedded_postgres() {
            self.embedded_postgres
                .validate()
                .map_err(AppError::ConfigValidation)?;
        } else if self.database_url.trim().is_empty() {
            return Err(AppError::ConfigValidation(
                "未配置数据库：embedded_postgres.enabled 为 false 且未设置外部 database_url（或 PM_DATABASE_URL）；请提供外部 database_url，或去掉 embedded_postgres.enabled: false 以启用默认内嵌 PostgreSQL"
                    .into(),
            ));
        }
        // 数据库连接池与会话超时。0 表示禁用对应 PostgreSQL 超时；连接数与
        // 连接获取等待必须为正，避免池无法提供连接或无限等待。
        if self.db_statement_timeout_ms > 600_000 {
            return Err(AppError::ConfigValidation(
                "db_statement_timeout_ms 不能超过 600000ms（0 表示禁用）".into(),
            ));
        }
        if self.db_lock_timeout_ms > 600_000 {
            return Err(AppError::ConfigValidation(
                "db_lock_timeout_ms 不能超过 600000ms（0 表示禁用）".into(),
            ));
        }
        if self.db_idle_in_transaction_timeout_ms > 3_600_000 {
            return Err(AppError::ConfigValidation(
                "db_idle_in_transaction_timeout_ms 不能超过 3600000ms（0 表示禁用）".into(),
            ));
        }
        if !(1..=1_000).contains(&self.db_max_connections) {
            return Err(AppError::ConfigValidation(
                "db_max_connections 必须在 1..=1000 范围内".into(),
            ));
        }
        if !(1..=60_000).contains(&self.db_acquire_timeout_ms) {
            return Err(AppError::ConfigValidation(
                "db_acquire_timeout_ms 必须在 1..=60000ms 范围内".into(),
            ));
        }
        if !(1..=10_000).contains(&self.connection_rate_limit) {
            return Err(AppError::ConfigValidation(
                "connection_rate_limit 必须在 1..=10000 范围内".into(),
            ));
        }
        if !(1..=3600).contains(&self.connection_rate_window) {
            return Err(AppError::ConfigValidation(
                "connection_rate_window 必须在 1..=3600 秒范围内".into(),
            ));
        }
        if !is_valid_github_repo(&self.auto_update.github_repo) {
            return Err(AppError::ConfigValidation(format!(
                "auto_update.github_repo \"{}\" 必须符合 owner/repo（仅允许字母、数字、'_'、'.'、'-'）",
                self.auto_update.github_repo
            )));
        }
        if let Some(ref cidr) = self.proxy_allow_cidr {
            if let Err(e) = super::proxy_protocol::validate_cidr_list(cidr) {
                return Err(AppError::ConfigValidation(format!(
                    "proxy_allow_cidr 无效: {e}"
                )));
            }
        }
        // 官方客户端兼容参数校验：总 deadline 必须明显小于客户端约 7 秒超时。
        if !(100..=6000).contains(&self.compatibility.session_command_deadline_ms) {
            return Err(AppError::ConfigValidation(
                "compatibility.session_command_deadline_ms 必须在 100..=6000ms 范围内（需小于官方客户端约 7 秒 deadline）"
                    .into(),
            ));
        }
        // 提交后响应预算范围校验。该值把总命令 deadline 拆分为
        // commit budget 与 response budget，必须保证权威提交后仍留有足够
        // 响应/flush 时间。
        if !(200..=2500).contains(&self.compatibility.commit_response_reserve_ms) {
            return Err(AppError::ConfigValidation(
                "compatibility.commit_response_reserve_ms 必须在 200..=2500ms 范围内".into(),
            ));
        }
        // 跨字段校验：reserve 必须严格小于总命令 deadline。否则
        // commit deadline 落在接收点之前，命令永远无法提交（拆分失效）。
        if self.compatibility.commit_response_reserve_ms
            >= self.compatibility.session_command_deadline_ms
        {
            return Err(AppError::ConfigValidation(
                "compatibility.commit_response_reserve_ms 必须严格小于 session_command_deadline_ms：否则 commit deadline 落在接收点之前，命令永远无法提交"
                    .into(),
            ));
        }
        // 认证绝对预算必须早于官方客户端约 7 秒 deadline，同时给 Phira API
        // 重试/退避留出合理空间。
        if !(1000..=6500).contains(&self.compatibility.auth_deadline_ms) {
            return Err(AppError::ConfigValidation(
                "compatibility.auth_deadline_ms 必须在 1000..=6500ms 范围内（需早于官方客户端约 7 秒 deadline）"
                    .into(),
            ));
        }
        if self.compatibility.minimum_response_latency_ms > 1000 {
            return Err(AppError::ConfigValidation(
                "compatibility.minimum_response_latency_ms 不能超过 1000ms".into(),
            ));
        }
        // `commit_response_reserve_ms` 就是文档中的提交后响应/发送/flush
        // 预留。认证预算必须容纳最低响应时延与该预留，否则认证响应会稳定
        // 撞上官方客户端 deadline：min_latency < auth_deadline - flush_reserve。
        let flush_reserve = self.compatibility.commit_response_reserve_ms;
        if self.compatibility.minimum_response_latency_ms + flush_reserve
            >= self.compatibility.auth_deadline_ms
        {
            return Err(AppError::ConfigValidation(
                "compatibility.minimum_response_latency_ms + flush_reserve (commit_response_reserve_ms) 必须严格小于 auth_deadline_ms：否则认证响应预算被时延/刷盘预留吃光"
                    .into(),
            ));
        }
        if self
            .compatibility
            .protocol_hack_delay_ms
            .is_some_and(|ms| ms > 1000)
        {
            return Err(AppError::ConfigValidation(
                "compatibility.protocol_hack_delay_ms 不能超过 1000ms（None 回退到 minimum_response_latency_ms）"
                    .into(),
            ));
        }
        // 官方客户端（phira-mp-client）rcall 在 send 后本地注册回调（微秒级），
        // 远快于网络响应往返，min_latency=0 无回调安装竞态。

        // 出站认证屏障缓冲与超时上限校验。数量/字节上限用于
        // 防止慢认证连接造成无界内存增长；持续时间上限用于 fail-closed
        // 强制关闭认证。
        if !(64..=4096).contains(&self.compatibility.gate_max_pending_events) {
            return Err(AppError::ConfigValidation(
                "compatibility.gate_max_pending_events 必须在 64..=4096 范围内".into(),
            ));
        }
        if !((64 * 1024)..=(8 * 1024 * 1024)).contains(&self.compatibility.gate_max_pending_bytes) {
            return Err(AppError::ConfigValidation(
                "compatibility.gate_max_pending_bytes 必须在 64KiB..=8MiB 范围内".into(),
            ));
        }
        if !(1000..=15000).contains(&self.compatibility.gate_max_auth_duration_ms) {
            return Err(AppError::ConfigValidation(
                "compatibility.gate_max_auth_duration_ms 必须在 1000..=15000ms 范围内".into(),
            ));
        }
        Ok(())
    }

    /// 配置层提示（不阻断校验/启动）。`--check-config` 与启动日志共用；
    /// 只包含可操作建议，不包含任何凭据。
    pub fn configuration_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.profile == ConfigProfile::Development
            && self.http_port > 0
            && self.http_bind_address == "0.0.0.0"
        {
            warnings.push(
                "http_bind_address is 0.0.0.0 while profile=development; bind loopback and put a reverse proxy in front, or use the production profile"
                    .to_string(),
            );
        }
        if self.max_rooms.is_none() {
            warnings.push(
                "max_rooms is unlimited; set a finite max_rooms for production safety".to_string(),
            );
        }
        if self.admin_phira_ids.is_empty() {
            warnings.push(
                "admin_phira_ids is empty; in-game `_` admin commands are disabled (set admin_phira_ids or use `admin-id`)"
                    .to_string(),
            );
        }
        if is_placeholder_database_url(&self.database_url) {
            warnings.push(
                "database_url still contains a placeholder value; replace it with a real PostgreSQL URL before starting"
                    .to_string(),
            );
        }
        if let (true, Some(reason)) = (
            self.auto_update.enabled,
            crate::auto_update::self_replace_blocked_reason(),
        ) {
            warnings.push(format!(
                "auto_update.enabled is true but self-update is unsupported here ({reason}); update attempts will be refused"
            ));
        }
        for (table, retention) in &self.table_retention {
            match retention.time_col.as_deref() {
                Some(time_col) if crate::db::retention_target_is_known(table, time_col) => {}
                Some(time_col) => warnings.push(format!(
                    "table_retention.{table} references an unsupported table/time column ({table}.{time_col}) outside the built-in retention allowlist; it will be skipped"
                )),
                None => warnings.push(format!(
                    "table_retention.{table} has no time_col; it will be skipped"
                )),
            }
        }
        warnings
    }

    /// 合并 CLI 参数覆盖。只有显式提供的参数才覆盖 YAML。
    pub fn merge_cli(mut self, cli: PlusConfigCli) -> Self {
        if let Some(port) = cli.port {
            self.port = port;
        }
        if let Some(http_port) = cli.http_port {
            self.http_port = http_port;
        }
        if !cli.monitors.is_empty() {
            self.cli_monitors_override = Some(cli.monitors.clone());
            self.monitors = cli.monitors;
        }
        if let Some(plugins_dir) = cli.plugins_dir {
            self.plugins_dir = plugins_dir;
        }
        if let Some(ext) = cli.extensions_file {
            self.extensions_file = Some(ext);
        }
        if let Some(trusted_forwarded_http_port) = cli.trusted_forwarded_http_port {
            self.trusted_forwarded_http_port = trusted_forwarded_http_port;
        }
        if cli.disable_cli {
            self.cli_enabled = false;
        }
        self
    }
}

/// Mask a non-empty secret string in place; leave absent/empty fields untouched.
fn mask_secret_field(obj: &mut serde_json::Map<String, serde_json::Value>, field: &str) {
    let should_mask = obj
        .get(field)
        .and_then(|value| value.as_str())
        .is_some_and(|s| !s.is_empty());
    if should_mask {
        obj.insert(field.to_string(), serde_json::json!("****"));
    }
}

/// `owner/repo` restricted to GitHub's safe character set.
/// Mirrors `^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$` and rejects path traversal.
fn is_valid_github_repo(value: &str) -> bool {
    let mut parts = value.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let valid = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    valid(owner) && valid(repo)
}

/// CLI 覆盖配置（只有用户显式提供的参数才覆盖 YAML）
pub struct PlusConfigCli {
    pub port: Option<u16>,
    pub http_port: Option<u16>,
    pub trusted_forwarded_http_port: Option<u16>,
    pub monitors: Vec<i32>,
    pub plugins_dir: Option<String>,
    pub extensions_file: Option<String>,
    pub disable_cli: bool,
}

// ── Default-value helpers ──────────────────────────────────────────

fn default_http_port() -> u16 {
    12347
}

fn default_http_bind_address() -> String {
    "127.0.0.1".to_string()
}
fn default_config_path() -> String {
    "server_config.yml".to_string()
}
fn default_plugins_dir() -> String {
    "plugins".to_string()
}
fn default_monitors() -> Vec<i32> {
    // DEC-06: no default monitor whitelist. Normal accounts may only join as
    // read-only monitors when an operator explicitly configures their id.
    Vec::new()
}
fn default_true() -> bool {
    true
}
fn default_rate_limit() -> u32 {
    30
}
fn default_rate_window() -> u32 {
    10
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdleConfig {
    #[serde(default = "default_heartbeat_timeout")]
    pub heartbeat_timeout_secs: u64,
    #[serde(default = "default_auth_timeout")]
    pub auth_timeout_secs: u64,
    /// 断线重连宽限时间（秒）。玩家断线后在此时长内重连可恢复。
    #[serde(default = "default_dangle_grace_secs")]
    pub dangle_grace_secs: u64,
    /// Playing 状态断线重连宽限时间（秒）。
    /// Playing 中断线不立即踢出房间，保留成员资格等待重连。
    /// 默认为 15 秒，设为 0 表示立即踢出（旧行为）。
    #[serde(default = "default_playing_reconnect_grace_secs")]
    pub playing_reconnect_grace_secs: u64,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            heartbeat_timeout_secs: default_heartbeat_timeout(),
            auth_timeout_secs: default_auth_timeout(),
            dangle_grace_secs: default_dangle_grace_secs(),
            playing_reconnect_grace_secs: default_playing_reconnect_grace_secs(),
        }
    }
}

fn default_heartbeat_timeout() -> u64 {
    30
}
fn default_auth_timeout() -> u64 {
    15
}
fn default_dangle_grace_secs() -> u64 {
    10
}
fn default_playing_reconnect_grace_secs() -> u64 {
    15
}

// ── OpenUDS Config ──────────────────────────────────────────

/// OpenUDS (Unix Domain Socket) API configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenUdsConfig {
    /// Whether to enable the OpenUDS API. Enabled by default: it is the only
    /// local control plane used by the `pmp` client and external tools.
    #[serde(default = "default_openuds_enabled")]
    pub enabled: bool,
    /// Unix Domain Socket path. Empty (the default) resolves
    /// `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` → `/run/pmp/pmp.sock`.
    #[serde(default = "default_openuds_socket_path")]
    pub socket_path: String,
    /// Auth token for automatic authentication.
    /// Empty string = direct mode (socket filesystem permissions gate access).
    #[serde(default)]
    pub auth_token: String,
    /// Maximum concurrent UDS connections.
    #[serde(default = "default_openuds_max_connections")]
    pub max_connections: u32,
    /// Event buffer size per connection.
    #[serde(default = "default_openuds_event_buffer_size")]
    pub event_buffer_size: u32,
    /// Heartbeat interval in seconds.
    #[serde(default = "default_openuds_heartbeat_interval_secs")]
    pub heartbeat_interval_secs: u64,
}

impl Default for OpenUdsConfig {
    fn default() -> Self {
        Self {
            enabled: default_openuds_enabled(),
            socket_path: default_openuds_socket_path(),
            auth_token: String::new(),
            max_connections: default_openuds_max_connections(),
            event_buffer_size: default_openuds_event_buffer_size(),
            heartbeat_interval_secs: default_openuds_heartbeat_interval_secs(),
        }
    }
}

fn default_openuds_enabled() -> bool {
    true
}

fn default_openuds_socket_path() -> String {
    // Empty means "resolve at startup": $PMP_SOCKET, then
    // $XDG_RUNTIME_DIR/pmp/pmp.sock, then /run/pmp/pmp.sock.
    String::new()
}

fn default_openuds_max_connections() -> u32 {
    4
}

fn default_openuds_event_buffer_size() -> u32 {
    1024
}

fn default_openuds_heartbeat_interval_secs() -> u64 {
    60
}

// ── AutoUpdate Config ──────────────────────────────────────────

/// 自动更新配置。默认关闭，需显式开启。
///
/// 开启后，服务器启动时与每隔 `check_interval_secs` 检查 GitHub Release；
/// 有新版本且无在线玩家超过 `min_idle_minutes` 时才自动下载替换并重启。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoUpdateConfig {
    /// 自动更新总开关。默认关。
    #[serde(default)]
    pub enabled: bool,
    /// 检查新版本的间隔（秒）。
    #[serde(default = "default_auto_update_check_interval_secs")]
    pub check_interval_secs: u64,
    /// 无在线玩家达到此分钟数才允许自动更新。
    #[serde(default = "default_auto_update_min_idle_minutes")]
    pub min_idle_minutes: u64,
    /// 更新来源 GitHub 仓库（owner/repo）。
    #[serde(default = "default_auto_update_github_repo")]
    pub github_repo: String,
}

impl Default for AutoUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            check_interval_secs: default_auto_update_check_interval_secs(),
            min_idle_minutes: default_auto_update_min_idle_minutes(),
            github_repo: default_auto_update_github_repo(),
        }
    }
}

fn default_auto_update_check_interval_secs() -> u64 {
    3600
}

fn default_auto_update_min_idle_minutes() -> u64 {
    10
}

fn default_auto_update_github_repo() -> String {
    "HyperSynapseNetwork/Phira-mp-plus".to_string()
}

fn default_phira_api() -> String {
    "https://phira.5wyxi.com".to_string()
}
fn default_trusted_forwarded_http_port() -> u16 {
    0
}
fn default_runtime_persistence_queue_capacity() -> usize {
    2048
}
fn default_max_sessions() -> usize {
    4096
}
fn default_max_pending_auth() -> usize {
    256
}
fn default_ready_countdown_secs() -> u64 {
    60
}
fn default_room_creation_enabled() -> bool {
    true
}
fn default_playing_timeout_offset_secs() -> u64 {
    60
}
fn default_log_retention_days() -> u32 {
    7
}

fn default_graceful_shutdown_timeout_secs() -> u64 {
    // 20s of internal drain budget, leaving headroom under the 30s systemd
    // TimeoutStopSec used by the shipped unit.
    20
}

fn default_db_statement_timeout_ms() -> u64 {
    15_000
}

fn default_db_lock_timeout_ms() -> u64 {
    5_000
}

fn default_db_idle_in_transaction_timeout_ms() -> u64 {
    30_000
}

fn default_db_max_connections() -> u32 {
    10
}

fn default_db_acquire_timeout_ms() -> u64 {
    5_000
}

#[cfg(test)]
mod tests {
    use super::{
        AutoUpdateConfig, ConfigProfile, LiveConfig, OpenUdsConfig, PlusConfig, PlusConfigCli,
    };
    use crate::plugin::WasmRuntimeConfig;
    use crate::RuntimeConfig;

    #[test]
    fn partial_yaml_uses_runtime_defaults() {
        let config: PlusConfig = serde_yaml::from_str(
            "chat_enabled: false
",
        )
        .unwrap();
        assert_eq!(config.port, 12346);
        assert_eq!(config.http_port, 12347);
        assert!(
            config.monitors.is_empty(),
            "DEC-06: the default monitor whitelist must be empty"
        );
        assert_eq!(
            config.extensions_file.as_deref(),
            Some("data/extensions.json")
        );
        assert!(!config.chat_enabled);
    }

    #[test]
    fn normalization_canonicalizes_phira_endpoint() {
        let mut config = PlusConfig {
            phira_api_endpoint: " https://example.com/api/ ".to_string(),
            ..PlusConfig::default()
        };
        config.normalize().unwrap();
        assert_eq!(config.phira_api_endpoint, "https://example.com/api");
    }

    #[test]
    fn unknown_top_level_field_is_ignored() {
        // 自动更新换二进制后，旧配置残留的已删字段必须不影响启动（未知字段忽略）。
        let config: PlusConfig = serde_yaml::from_str(
            "chat_enabld: false\npersistence_retention_days: 15\nround_data_retention_days: 7\n",
        )
        .expect("unknown/stale fields must be ignored, not rejected");
        // 未知字段被忽略；已知字段（chat_enabled）走默认值 true。
        assert!(config.chat_enabled);
    }

    #[test]
    fn welcome_humanize_and_random_messages_defaults() {
        let defaults = PlusConfig::default();
        assert!(defaults.welcome.humanize, "humanize defaults to on");
        assert!(defaults.welcome.random_messages.is_empty());

        let partial: PlusConfig =
            serde_yaml::from_str("welcome:\n  messages:\n    zh-CN: [\"hi\"]\n")
                .expect("partial welcome section");
        assert!(partial.welcome.humanize);
        assert!(partial.welcome.show_time);
        assert_eq!(partial.welcome.messages["zh-CN"], vec!["hi"]);
        assert!(partial.welcome.random_messages.is_empty());

        let off: PlusConfig = serde_yaml::from_str("welcome:\n  humanize: false\n").unwrap();
        assert!(!off.welcome.humanize);

        let custom: PlusConfig = serde_yaml::from_str(
            "welcome:\n  random_messages:\n    zh-CN: [\"a\", \"b\"]\n    en-US: [\"x\"]\n",
        )
        .expect("random_messages section");
        assert!(custom.welcome.humanize);
        assert_eq!(custom.welcome.random_messages["zh-CN"], vec!["a", "b"]);
        assert_eq!(custom.welcome.random_messages["en-US"], vec!["x"]);
    }

    #[test]
    fn default_monitor_whitelist_is_empty() {
        // DEC-06: no built-in monitor id. Operators must opt in explicitly.
        assert!(PlusConfig::default().monitors.is_empty());
        let partial: PlusConfig = serde_yaml::from_str("chat_enabled: true\n").unwrap();
        assert!(partial.monitors.is_empty());
    }

    #[test]
    fn default_retention_covers_events_and_telemetry() {
        // DEC-08: events/telemetry default to 30 days; core tables are not
        // touched by the default policy.
        let config = PlusConfig::default();
        assert_eq!(config.table_retention.len(), 3);
        for table in [
            "mp_events",
            "mp_runtime_telemetry_batches",
            "mp_runtime_telemetry_items",
        ] {
            let policy = config
                .table_retention
                .get(table)
                .unwrap_or_else(|| panic!("missing default retention for {table}"));
            assert_eq!(policy.days, Some(30), "{table}");
            assert_eq!(policy.max_rows, None, "{table}");
            assert_eq!(policy.time_col.as_deref(), Some("created_at"), "{table}");
        }
        for core in ["mp_users", "playtime", "mp_rounds", "mp_round_results"] {
            assert!(
                !config.table_retention.contains_key(core),
                "core table {core} must not be trimmed by default"
            );
        }

        let partial: PlusConfig = serde_yaml::from_str("chat_enabled: true\n").unwrap();
        assert_eq!(partial.table_retention, config.table_retention);
    }

    #[test]
    fn explicit_retention_overrides_default_per_table() {
        let config: PlusConfig = serde_yaml::from_str(
            "table_retention:
  mp_events: { days: 7, time_col: created_at }
  mp_runtime_telemetry_items: { days: 0, time_col: created_at }
",
        )
        .unwrap();
        let events = config.table_retention.get("mp_events").unwrap();
        assert_eq!(events.days, Some(7));
        let items = config
            .table_retention
            .get("mp_runtime_telemetry_items")
            .unwrap();
        assert_eq!(
            items.days,
            Some(0),
            "days: 0 must be able to disable a default"
        );
        let batches = config
            .table_retention
            .get("mp_runtime_telemetry_batches")
            .unwrap();
        assert_eq!(
            batches.days,
            Some(30),
            "unspecified tables keep the default policy"
        );
    }

    #[test]
    fn explicit_empty_monitor_list_is_preserved() {
        let config: PlusConfig = serde_yaml::from_str(
            "monitors: []
",
        )
        .unwrap();
        assert!(config.monitors.is_empty());
    }

    #[test]
    fn only_explicit_cli_values_override_yaml() {
        let config = PlusConfig {
            port: 23456,
            http_port: 23457,
            plugins_dir: "custom-plugins".to_string(),
            ..PlusConfig::default()
        }
        .merge_cli(PlusConfigCli {
            port: None,
            http_port: None,
            trusted_forwarded_http_port: None,
            monitors: Vec::new(),
            plugins_dir: None,
            extensions_file: None,
            disable_cli: true,
        });
        assert_eq!(config.port, 23456);
        assert_eq!(config.http_port, 23457);
        assert_eq!(config.plugins_dir, "custom-plugins");
        assert!(config.cli_monitors_override.is_none());
        assert!(!config.cli_enabled);
    }

    #[test]
    fn explicit_monitor_cli_override_is_recorded() {
        let config = PlusConfig::default().merge_cli(PlusConfigCli {
            port: None,
            http_port: None,
            trusted_forwarded_http_port: None,
            monitors: vec![7, 9],
            plugins_dir: None,
            extensions_file: None,
            disable_cli: false,
        });
        assert_eq!(config.monitors, vec![7, 9]);
        assert_eq!(config.cli_monitors_override, Some(vec![7, 9]));
    }
    #[test]
    fn rejects_invalid_capacity_and_shutdown_limits() {
        assert!(PlusConfig {
            max_sessions: 0,
            ..Default::default()
        }
        .validate()
        .is_err());

        assert!(PlusConfig {
            max_pending_auth: PlusConfig::default().max_sessions + 1,
            ..Default::default()
        }
        .validate()
        .is_err());

        assert!(PlusConfig {
            graceful_shutdown_timeout_secs: 0,
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn shutdown_budget_must_stay_below_the_external_stop_timeout() {
        let database_url = "postgres://pmp:pmp@localhost/pmp".to_string();
        let default = PlusConfig {
            database_url: database_url.clone(),
            ..Default::default()
        };
        assert_eq!(default.graceful_shutdown_timeout_secs, 20);
        assert!(default.validate().is_ok());
        assert!(PlusConfig {
            graceful_shutdown_timeout_secs: 20,
            database_url: database_url.clone(),
            ..Default::default()
        }
        .validate()
        .is_ok());

        for too_long in [21, 30, 300] {
            let error = PlusConfig {
                graceful_shutdown_timeout_secs: too_long,
                database_url: database_url.clone(),
                ..Default::default()
            }
            .validate()
            .expect_err("budgets at or above the 30s external stop timeout must be rejected");
            let message = error.to_string();
            assert!(
                message.contains("1..=20") && message.contains("30s"),
                "unexpected validation message: {message}"
            );
        }
    }

    #[test]
    fn rejects_unmetered_or_unbounded_plugin_runtime() {
        assert!(PlusConfig {
            wasm_runtime: WasmRuntimeConfig {
                fuel_per_call: 0,
                ..Default::default()
            },
            ..Default::default()
        }
        .validate()
        .is_err());

        assert!(PlusConfig {
            wasm_runtime: WasmRuntimeConfig {
                event_queue_capacity: 0,
                ..Default::default()
            },
            ..Default::default()
        }
        .validate()
        .is_err());

        assert!(PlusConfig {
            wasm_runtime: WasmRuntimeConfig {
                call_timeout_ms: 0,
                ..Default::default()
            },
            ..Default::default()
        }
        .validate()
        .is_err());

        assert!(PlusConfig {
            wasm_runtime: WasmRuntimeConfig {
                init_timeout_ms: 0,
                ..Default::default()
            },
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn rejects_invalid_runtime_batching_contract() {
        assert!(PlusConfig {
            runtime: RuntimeConfig {
                persistence_queue_capacity: 0,
                ..Default::default()
            },
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn embedded_postgres_is_default_and_external_url_takes_precedence() {
        use crate::embedded_postgres::EmbeddedPostgresConfig;

        // Default config (no external URL): embedded PostgreSQL is selected.
        let mut config = PlusConfig::default();
        assert!(config.embedded_postgres.enabled);
        assert!(config.uses_embedded_postgres());
        assert_eq!(
            config.effective_database_url(),
            "postgres://pmp@127.0.0.1:54329/pmp?sslmode=disable"
        );
        assert!(config.validate().is_ok());

        // Explicit external URL wins over the embedded default (backward
        // compatible with existing external PostgreSQL configurations).
        config.database_url = "postgres://external:5432/pmp".to_string();
        assert!(!config.uses_embedded_postgres());
        assert_eq!(
            config.effective_database_url(),
            "postgres://external:5432/pmp"
        );
        assert!(config.validate().is_ok());

        // `enabled: false` is allowed with an explicit external URL.
        let mut external_only = PlusConfig {
            database_url: "postgres://external:5432/pmp".to_string(),
            embedded_postgres: EmbeddedPostgresConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!external_only.uses_embedded_postgres());
        assert_eq!(
            external_only.effective_database_url(),
            "postgres://external:5432/pmp"
        );
        assert!(external_only.validate().is_ok());

        // `enabled: false` without an external URL fails closed.
        external_only.database_url.clear();
        assert!(external_only.validate().is_err());

        // Invalid embedded settings fail closed when embedded mode is selected.
        let mut invalid = PlusConfig::default();
        invalid.embedded_postgres.port = 80;
        assert!(invalid.validate().is_err());
        invalid.embedded_postgres.port = 54329;
        invalid.embedded_postgres.data_dir = "data dir".to_string();
        assert!(invalid.validate().is_err());

        // An external URL takes precedence, so unused embedded settings do not
        // block an external deployment.
        invalid.database_url = "postgres://external:5432/pmp".to_string();
        assert!(invalid.validate().is_ok());
    }

    #[test]
    fn ignore_legacy_wal_defaults_off_and_is_cli_only() {
        let config = PlusConfig::default();
        assert!(!config.ignore_legacy_wal);

        // Old configs may still carry removed WAL/DLQ keys; unknown fields are
        // ignored and the CLI-only flag cannot be enabled from YAML.
        let parsed: PlusConfig = serde_yaml::from_str(
            "port: 23456\nignore_legacy_wal: true\nruntime:\n  persistence_wal_path: data/old.wal\n  persistence_dead_letter_path: data/old.dlq\n  startup_recovery_timeout_secs: 5\n",
        )
        .unwrap();
        assert!(!parsed.ignore_legacy_wal);
        assert_eq!(parsed.runtime.persistence_queue_capacity, 2048);
    }

    #[test]
    fn auto_update_defaults_are_disabled_and_live_round_trips() {
        let config = PlusConfig::default();
        assert!(!config.auto_update.enabled);
        assert_eq!(config.auto_update.check_interval_secs, 3600);
        assert_eq!(config.auto_update.min_idle_minutes, 10);
        assert_eq!(
            config.auto_update.github_repo,
            "HyperSynapseNetwork/Phira-mp-plus"
        );
        let live = LiveConfig::from_full(&config);
        assert!(!live.auto_update.enabled);
        // 部分 YAML 缺失 auto_update 时使用默认值。
        let parsed: PlusConfig = serde_yaml::from_str("port: 23456\n").unwrap();
        assert!(!parsed.auto_update.enabled);
        assert_eq!(
            parsed.auto_update.github_repo,
            config.auto_update.github_repo
        );
    }

    #[test]
    fn redacted_config_hides_secrets() {
        let mut config = PlusConfig::default();
        config.database_url = "postgres://user:secret@localhost/db".to_string();
        let redacted = config.redacted_string();
        assert!(
            !redacted.contains("secret"),
            "redacted config should not contain secret: {redacted}"
        );
        assert!(
            redacted.contains("****"),
            "redacted config should mask values"
        );
    }

    #[test]
    fn compatibility_defaults_target_official_client() {
        let config = PlusConfig::default();
        assert!(config.compatibility.official_phira_client);
        assert_eq!(config.compatibility.minimum_response_latency_ms, 0);
        assert_eq!(config.compatibility.session_command_deadline_ms, 4500);
        // 提交后响应预算默认 1000ms（总 deadline 拆分为 3500ms
        // commit budget + 1000ms response budget）。
        assert_eq!(config.compatibility.commit_response_reserve_ms, 1000);
        // 认证绝对预算默认 5000ms，必须早于官方客户端约 7 秒 deadline。
        assert_eq!(config.compatibility.auth_deadline_ms, 5000);
        // ProtocolHack 默认回退到 minimum_response_latency_ms（0ms），
        // 可显式设为 0 做差分测试。
        assert_eq!(config.compatibility.protocol_hack_delay_ms, None);
        // 认证屏障默认上限——256 事件 / 1 MiB / 8000ms。
        assert_eq!(config.compatibility.gate_max_pending_events, 256);
        assert_eq!(config.compatibility.gate_max_pending_bytes, 1_048_576);
        assert_eq!(config.compatibility.gate_max_auth_duration_ms, 8000);
    }

    #[test]
    fn compatibility_validates_deadline_bounds() {
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                session_command_deadline_ms: 7000, // at or above client ~7s
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());

        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                minimum_response_latency_ms: 2000,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn commit_response_reserve_validates_bounds_and_cross_field() {
        // 低于下限（200ms）必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                commit_response_reserve_ms: 199,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 高于上限（2500ms）必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                commit_response_reserve_ms: 2501,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 跨字段：reserve 大于等于总命令 deadline 时 commit deadline
        // 落在接收点之前，命令永远无法提交——必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                session_command_deadline_ms: 1000,
                commit_response_reserve_ms: 1000,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 默认值必须在合法范围内（补全 database_url 以满足 validate 前置条件）。
        let config = PlusConfig {
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn auth_deadline_default_is_5000() {
        let config = PlusConfig::default();
        assert_eq!(config.compatibility.auth_deadline_ms, 5000);
    }

    #[test]
    fn auth_deadline_rejects_out_of_range() {
        // 低于下限（1000ms）必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                auth_deadline_ms: 999,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 达到/超过官方客户端约 7 秒 deadline 必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                auth_deadline_ms: 6501,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn gate_config_rejects_out_of_range() {
        // 事件数量低于下限（64）必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                gate_max_pending_events: 16,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 字节上限低于下限（64KiB）必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                gate_max_pending_bytes: 1024,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 认证屏障持续时间超出上限（15000ms）必须校验失败。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                gate_max_auth_duration_ms: 16000,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err());
        // 默认值必须在合法范围内（补全 database_url 以满足 validate 前置条件）。
        let config = PlusConfig {
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn official_compat_rejects_zero_min_latency_unless_hack_zero() {
        // 默认配置（补全 database_url 以满足前置校验）必须通过。
        let config = PlusConfig {
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        // min_latency=0 允许：客户端 rcall 本地注册回调先于网络响应，无竞态。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                official_phira_client: true,
                minimum_response_latency_ms: 0,
                protocol_hack_delay_ms: None,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        // 显式 protocol_hack_delay_ms=Some(0)（差分测试）表示用户有意零延迟，放行。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                official_phira_client: true,
                minimum_response_latency_ms: 0,
                protocol_hack_delay_ms: Some(0),
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn default_http_bind_is_loopback() {
        // Regression guard: the old default bound the HTTP/SSE surface to 0.0.0.0.
        assert_eq!(PlusConfig::default().http_bind_address, "127.0.0.1");
    }

    #[test]
    fn production_profile_rejects_wildcard_bind() {
        // Regression guard: production used to only warn and still boot with 0.0.0.0.
        let config = PlusConfig {
            profile: ConfigProfile::Production,
            http_bind_address: "0.0.0.0".to_string(),
            max_rooms: Some(100),
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        let err = config
            .validate()
            .expect_err("production + 0.0.0.0 must fail closed");
        assert!(
            err.to_string().contains("0.0.0.0"),
            "error should name the offending bind address: {err}"
        );

        // 非 production 仍允许显式 0.0.0.0（用户自担风险）。
        let config = PlusConfig {
            profile: ConfigProfile::Development,
            http_bind_address: "0.0.0.0".to_string(),
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn openuds_is_enabled_by_default_with_auto_socket_path() {
        let config = OpenUdsConfig::default();
        assert!(config.enabled, "OpenUDS must be on by default");
        assert!(
            config.socket_path.is_empty(),
            "empty socket_path resolves $PMP_SOCKET -> XDG -> /run/pmp/pmp.sock"
        );
        let from_yaml: PlusConfig = serde_yaml::from_str("port: 12346").expect("parse config");
        assert!(from_yaml.openuds.enabled);
        assert!(from_yaml.openuds.socket_path.is_empty());
    }

    #[test]
    fn redacted_config_hides_openuds_token() {
        let mut config = PlusConfig {
            database_url: "postgres://user:db-secret@localhost/db".to_string(),
            ..Default::default()
        };
        config.openuds.auth_token = "uds-secret-token".to_string();
        let redacted = config.redacted_string();
        for secret in ["db-secret", "uds-secret-token"] {
            assert!(
                !redacted.contains(secret),
                "redacted config leaked '{secret}': {redacted}"
            );
        }
        assert!(
            redacted.contains("****"),
            "secrets should be masked: {redacted}"
        );
    }

    #[test]
    fn cors_allow_origins_accept_only_origins() {
        for good in ["https://hns.example", "http://127.0.0.1:3000"] {
            let config = PlusConfig {
                database_url: "postgres://localhost/db".to_string(),
                cors_allow_origins: vec![good.to_string()],
                ..Default::default()
            };
            assert!(config.validate().is_ok(), "{good} should be accepted");
        }
        for bad in [
            "hns.example",
            "https://hns.example/path",
            "https://hns.example?x=1",
            "*",
            "file:///etc/passwd",
        ] {
            let config = PlusConfig {
                database_url: "postgres://localhost/db".to_string(),
                cors_allow_origins: vec![bad.to_string()],
                ..Default::default()
            };
            assert!(config.validate().is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn validate_rejects_invalid_auto_update_github_repo() {
        for repo in [
            "",
            "no-slash",
            "owner/repo/extra",
            "owner/../etc",
            "owner/repo with space",
            "owner/re po",
        ] {
            let config = PlusConfig {
                database_url: "postgres://localhost/db".to_string(),
                auto_update: AutoUpdateConfig {
                    github_repo: repo.to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(
                config.validate().is_err(),
                "invalid auto_update.github_repo must be rejected: {repo:?}"
            );
        }

        for repo in [
            "HyperSynapseNetwork/Phira-mp-plus",
            "a/b",
            "a.b-c_d/e.f-g_h",
        ] {
            let config = PlusConfig {
                database_url: "postgres://localhost/db".to_string(),
                auto_update: AutoUpdateConfig {
                    github_repo: repo.to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(
                config.validate().is_ok(),
                "valid auto_update.github_repo must be accepted: {repo:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_out_of_range_connection_rate_limits() {
        for (limit, window) in [(0, 10), (10_001, 10), (30, 0), (30, 3601)] {
            let config = PlusConfig {
                database_url: "postgres://localhost/db".to_string(),
                connection_rate_limit: limit,
                connection_rate_window: window,
                ..Default::default()
            };
            assert!(
                config.validate().is_err(),
                "connection rate limit/window ({limit}, {window}) must be rejected"
            );
        }

        let config = PlusConfig {
            database_url: "postgres://localhost/db".to_string(),
            connection_rate_limit: 10_000,
            connection_rate_window: 3600,
            ..Default::default()
        };
        assert!(config.validate().is_ok(), "upper bounds must be accepted");
    }

    #[test]
    fn validate_rejects_latency_budget_that_consumes_auth_deadline() {
        // Regression guard: each value is individually legal, but min_latency + flush reserve
        // 已经吃光 auth_deadline，认证响应会稳定撞上官方客户端 deadline。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                minimum_response_latency_ms: 1_000,
                commit_response_reserve_ms: 2_500,
                auth_deadline_ms: 3_000,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(
            config.validate().is_err(),
            "min_latency + flush reserve >= auth_deadline must fail closed"
        );

        // 恰好相等也不允许（严格小于）。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                minimum_response_latency_ms: 1_000,
                commit_response_reserve_ms: 2_000,
                auth_deadline_ms: 3_000,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_err(), "equality must be rejected");

        // 留出 1ms 预算即可通过。
        let config = PlusConfig {
            compatibility: crate::CompatibilityConfig {
                minimum_response_latency_ms: 999,
                commit_response_reserve_ms: 2_000,
                auth_deadline_ms: 3_000,
                ..Default::default()
            },
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }
}

#[cfg(test)]
mod db_pool_config_tests {
    use super::PlusConfig;

    fn valid_config() -> PlusConfig {
        PlusConfig {
            database_url: "postgres://localhost/db".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn db_pool_defaults_are_within_validation_bounds() {
        let config = valid_config();
        assert!(config.validate().is_ok());
        assert_eq!(config.db_statement_timeout_ms, 15_000);
        assert_eq!(config.db_lock_timeout_ms, 5_000);
        assert_eq!(config.db_idle_in_transaction_timeout_ms, 30_000);
        assert_eq!(config.db_max_connections, 10);
        assert_eq!(config.db_acquire_timeout_ms, 5_000);

        let pool = config.db_pool_config();
        assert_eq!(pool.statement_timeout_ms, 15_000);
        assert_eq!(pool.lock_timeout_ms, 5_000);
        assert_eq!(pool.idle_in_transaction_timeout_ms, 30_000);
        assert_eq!(pool.max_connections, 10);
        assert_eq!(pool.acquire_timeout_ms, 5_000);
    }

    #[test]
    fn db_pool_zero_timeouts_disable_the_session_budget() {
        let config = PlusConfig {
            db_statement_timeout_ms: 0,
            db_lock_timeout_ms: 0,
            db_idle_in_transaction_timeout_ms: 0,
            ..valid_config()
        };
        assert!(config.validate().is_ok(), "0 disables a timeout");

        let statements = config.db_pool_config().session_setup_statements();
        assert_eq!(statements.len(), 3);
        for statement in statements {
            assert!(
                statement.ends_with(" = 0"),
                "disabled timeout must be set to 0, got: {statement}"
            );
        }
    }

    #[test]
    fn db_pool_validation_rejects_zero_connection_limits() {
        let config = PlusConfig {
            db_max_connections: 0,
            ..valid_config()
        };
        assert!(config.validate().is_err());
        let config = PlusConfig {
            db_acquire_timeout_ms: 0,
            ..valid_config()
        };
        assert!(config.validate().is_err());
        let config = PlusConfig {
            db_max_connections: 1_001,
            ..valid_config()
        };
        assert!(config.validate().is_err());
        let config = PlusConfig {
            db_acquire_timeout_ms: 60_001,
            ..valid_config()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn db_pool_validation_rejects_excessive_session_timeouts() {
        let config = PlusConfig {
            db_statement_timeout_ms: 600_001,
            ..valid_config()
        };
        assert!(config.validate().is_err());
        let config = PlusConfig {
            db_lock_timeout_ms: 600_001,
            ..valid_config()
        };
        assert!(config.validate().is_err());
        let config = PlusConfig {
            db_idle_in_transaction_timeout_ms: 3_600_001,
            ..valid_config()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn db_pool_upper_bounds_are_allowed() {
        let config = PlusConfig {
            db_statement_timeout_ms: 600_000,
            db_lock_timeout_ms: 600_000,
            db_idle_in_transaction_timeout_ms: 3_600_000,
            db_max_connections: 1_000,
            db_acquire_timeout_ms: 60_000,
            ..valid_config()
        };
        assert!(config.validate().is_ok());
    }
}
