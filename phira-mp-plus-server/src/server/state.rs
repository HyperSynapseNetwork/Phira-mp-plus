//! PlusServerState struct definition (fields only).
//!
//! Extracted from the original `server.rs`.

use crate::ban::BanManager;
use crate::extensions::ExtensionManager;
use crate::plugin::PluginManager;
use crate::plugin_http::SseHub;
use phira_mp_common::RoomId;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::Instant;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex, Notify, RwLock, Semaphore};
use uuid::Uuid;

use super::config::{IdMap, LiveConfig, PlusConfig, SafeMap};

pub(crate) const USER_ROOM_HISTORY_LIMIT: usize = 64;
pub(crate) const ROOM_METADATA_REFRESH_CONCURRENCY: usize = 8;
pub(crate) const CONNECTION_LIMITER_CLEANUP_SECS: u64 = 60;

/// Backoff 获取 tokio RwLock 读锁（同步上下文使用，如 Web API 的 try_read 路径）
///
/// 替代自旋 yield_now，使用指数退避（1μs → 2μs → 4μs → … → 1ms cap）
/// 避免在锁竞争时浪费 CPU 并放大尾延迟。
#[macro_export]
macro_rules! read_lock {
    ($lock:expr) => {{
        let mut attempts = 0u32;
        loop {
            match $lock.try_read() {
                Ok(g) => break g,
                Err(_) => {
                    attempts += 1;
                    if attempts > 100 {
                        ::tracing::warn!(
                            "read_lock! spinning on {} ({} attempts)",
                            stringify!($lock),
                            attempts
                        );
                    }
                    // 指数退避：1μs → 2μs → 4μs → … → 1ms cap
                    let cap = std::cmp::min(attempts, 10);
                    let delay_us = 1u64 << cap;
                    let delay = std::cmp::min(delay_us, 1024);
                    std::thread::sleep(std::time::Duration::from_micros(delay));
                }
            }
        }
    }};
}

/// Phira-mp+ 服务器状态
pub struct PlusServerState {
    /// Monotonic process start marker used for truthful runtime uptime.
    pub started_at: Instant,
    pub config: PlusConfig,
    /// Hot-reloadable runtime config.
    pub live_config: Arc<RwLock<LiveConfig>>,
    pub sessions: IdMap<Arc<crate::session::Session>>,
    pub users: SafeMap<i32, Arc<crate::session::User>>,
    /// Serializes final user registration/reconnect replacement so concurrent
    /// authentication for one account cannot create two authoritative users.
    pub user_registration_gate: Mutex<()>,
    pub rooms: SafeMap<RoomId, Arc<crate::room::Room>>,
    pub lost_con_tx: mpsc::Sender<Uuid>,
    pub plugin_manager: Arc<PluginManager>,
    pub extensions: Arc<ExtensionManager>,
    pub ban_manager: Arc<BanManager>,
    pub shutdown: Notify,
    /// Persistent lifecycle flag used by accept/auth tasks during ordered shutdown.
    pub shutting_down: AtomicBool,
    /// 运维门禁：false 时拒绝**新用户**连接（server.users 中不存在的用户），
    /// 已连接用户重连不受影响。`connections on|off` 切换，config reload 不重置。
    pub accept_new_connections: AtomicBool,
    /// 玩家建房开关（`roomcreation on|off` 切换，config reload 不重置；YAML
    /// `room_creation_enabled` 仅启动时生效）。
    pub room_creation_enabled: AtomicBool,
    /// 自动更新总开关（`update auto on|off` 与 `LiveConfig.auto_update.enabled`
    /// 同步；`config reload` 会按 YAML 重新应用。保留本原子量作为同步可读镜像）。
    pub auto_update_enabled: AtomicBool,
    /// 连接速率限制器（按 IP）
    pub connection_limiter: crate::rate_limiter::ConnectionRateLimiter,
    /// 可信代理连接速率限制器（独立于普通客户端，使用更高限额）
    pub proxy_connection_limiter: crate::rate_limiter::ConnectionRateLimiter,
    /// 轮次数据持久化存储（Touches/Judges 按轮次写入磁盘）
    pub round_store: Arc<crate::round_store::RoundStore>,
    /// 用户房间访问历史: user_id → (room_id, room_uuid, join_timestamp_ms)
    pub user_room_history: SafeMap<i32, Vec<(String, String, i64)>>,
    /// Concurrent pre-authentication handshakes. The listener never waits for authentication.
    pub pre_auth_gate: Arc<Semaphore>,
    /// Capacity reservation held for the entire authenticated session lifetime.
    pub session_gate: Arc<Semaphore>,
    /// 房间展示元数据后台刷新并发闸门。
    pub room_metadata_refresh_gate: Arc<Semaphore>,
    /// Runtime 命令元数据注册表。Step 1 仅用于 help/补全/未来统一入口，不改变现有执行逻辑。
    pub command_registry: Arc<crate::command_registry::CommandRegistry>,
    /// Runtime 事件总线。当前记录新增 Runtime 事件和诊断统计，旧路径仍逐步迁移。
    pub event_bus: Arc<crate::event_bus::EventBus>,
    /// Ordered PostgreSQL persistence writer: authoritative events commit
    /// before acknowledgement, best-effort events are dropped with counters.
    /// Touch/Judge high-frequency rows retain their explicit batch path.
    pub persistence_worker: Arc<crate::persistence::PersistenceWorker>,
    /// High-frequency PostgreSQL batch writer for Touch/Judge user data.
    /// Spawned during `PlusServer::new()`; always present in production.
    pub high_frequency_writer: Arc<crate::persistence::high_frequency::HighFrequencyWriter>,
    /// Runtime Room command gateway. Admin/StateQuery room writes route through this facade while the gateway gradually moves commands into per-room mailboxes.
    pub room_commands: Arc<crate::room_actor::RoomCommandGateway>,
    /// Runtime Phira HTTP client. Authentication/chart/record paths converge here.
    pub phira_client: Arc<crate::phira_client::PhiraRetryClient>,
    /// 管理员 Phira ID 集合。可由配置、PostgreSQL 设置、CLI/WIT 动态修改。
    pub admin_ids: RwLock<HashSet<i32>>,
    pub events: Arc<SseHub>,
    /// 房间 monitor 会话（唯一）
    pub room_monitor: RwLock<Option<Weak<crate::session::Session>>>,
    /// 游戏 monitor 会话（按用户 ID）
    pub game_monitors: SafeMap<i32, Weak<crate::session::Session>>,
    /// PostgreSQL 数据库管理器。
    pub db_manager: crate::db::DbManager,
    /// Plugin TCP actor command sender (production-wired).
    pub plugin_tcp_tx: Option<tokio::sync::mpsc::Sender<crate::plugin_tcp::PluginTcpCommand>>,
    /// 最近一次所有真实玩家（id>0）全部下线的时间戳。自动更新据此判定空闲时长。
    pub last_all_offline_at: Mutex<Instant>,
    /// 预约更新目标版本号（`update schedule` 设置 / run_checker 自动预约）。
    /// `None` = 无预约；后台执行器在下线满 `min_idle_minutes` 后据此自动更新。
    pub pending_update: Mutex<Option<String>>,
    /// CLI 运行期状态：长任务命令（如 benchmark）锁定输入 + 显示状态矩形，
    /// 完成后解锁。TUI 每帧轮询渲染；插件命令经 `CliCommand.handler` 访问。
    pub cli_status: Arc<crate::cli_status::CliStatus>,
    /// Host-side pending confirmations (`confirmation.list`/`.respond`). In-memory
    /// only; created by host code, never by plugins or external clients.
    pub confirmations: Arc<crate::confirmation::ConfirmationBroker>,
}

// ── Narrow capability handles (L2 façade) ──────────────────────────
//
// `PlusServerState` remains the single owned container. The handles below are
// the migration target for subsystem code: each one borrows the container and
// exposes only the fields its layer owns, so call sites can be moved off the
// umbrella type one subsystem at a time. Because the flat fields are still
// public for compatibility, the split is a convention plus a typed entry point
// rather than a compiler-enforced wall; new code should take a handle.
//
// Layer contract (L0 -> L3, no upward edges):
//
//   L0 primitives   : config values, rate_limiter, db, l10n
//   L1 subsystems   : session, room_actor, plugin, persistence, openuds
//   L2 orchestration: this module (handles), init, rooms, events, query
//   L3 entry points : cli, plugin_http, main
//
// Handles are `Copy` borrows: taking one never clones an `Arc`, so it cannot
// create a new strong-reference cycle.

/// Read-only configuration + hot-reload snapshot access.
#[derive(Clone, Copy)]
pub struct ConfigHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> ConfigHandle<'a> {
    /// Startup configuration (immutable for the process lifetime).
    pub fn config(self) -> &'a PlusConfig {
        &self.state.config
    }

    /// Hot-reloadable live configuration.
    pub fn live(self) -> &'a Arc<RwLock<LiveConfig>> {
        &self.state.live_config
    }

    /// Cloned snapshot of the live configuration (releases the lock immediately).
    pub async fn live_snapshot(self) -> LiveConfig {
        self.state.live_config.read().await.clone()
    }
}

/// Ban lists, admin identity, connection limiters and operator kill switches.
#[derive(Clone, Copy)]
pub struct SecurityHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> SecurityHandle<'a> {
    pub fn bans(self) -> &'a Arc<BanManager> {
        &self.state.ban_manager
    }

    pub fn admin_ids(self) -> &'a RwLock<HashSet<i32>> {
        &self.state.admin_ids
    }

    pub fn connection_limiter(self) -> &'a crate::rate_limiter::ConnectionRateLimiter {
        &self.state.connection_limiter
    }

    pub fn proxy_connection_limiter(self) -> &'a crate::rate_limiter::ConnectionRateLimiter {
        &self.state.proxy_connection_limiter
    }

    pub fn accept_new_connections(self) -> &'a AtomicBool {
        &self.state.accept_new_connections
    }

    pub fn room_creation_enabled(self) -> &'a AtomicBool {
        &self.state.room_creation_enabled
    }

    pub fn auto_update_enabled(self) -> &'a AtomicBool {
        &self.state.auto_update_enabled
    }
}

/// Live sessions, registered users, admission gates and monitor bindings.
#[derive(Clone, Copy)]
pub struct SessionHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> SessionHandle<'a> {
    pub fn sessions(self) -> &'a IdMap<Arc<crate::session::Session>> {
        &self.state.sessions
    }

    pub fn users(self) -> &'a SafeMap<i32, Arc<crate::session::User>> {
        &self.state.users
    }

    pub fn registration_gate(self) -> &'a Mutex<()> {
        &self.state.user_registration_gate
    }

    pub fn pre_auth_gate(self) -> &'a Arc<Semaphore> {
        &self.state.pre_auth_gate
    }

    pub fn session_gate(self) -> &'a Arc<Semaphore> {
        &self.state.session_gate
    }

    pub fn room_history(self) -> &'a SafeMap<i32, Vec<(String, String, i64)>> {
        &self.state.user_room_history
    }

    pub fn lost_connection_tx(self) -> &'a mpsc::Sender<Uuid> {
        &self.state.lost_con_tx
    }

    /// Current room monitor session, if any.
    pub async fn room_monitor(self) -> Option<Arc<crate::session::Session>> {
        self.state
            .room_monitor
            .read()
            .await
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub async fn set_room_monitor(self, session: Weak<crate::session::Session>) {
        *self.state.room_monitor.write().await = Some(session);
    }

    pub async fn game_monitor(self, player_id: i32) -> Option<Arc<crate::session::Session>> {
        self.state
            .game_monitors
            .read()
            .await
            .get(&player_id)
            .and_then(Weak::upgrade)
    }

    pub async fn set_game_monitor(self, player_id: i32, session: Weak<crate::session::Session>) {
        self.state
            .game_monitors
            .write()
            .await
            .insert(player_id, session);
    }
}

/// Room registry and the single room-command gateway.
#[derive(Clone, Copy)]
pub struct RoomHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> RoomHandle<'a> {
    pub fn rooms(self) -> &'a SafeMap<RoomId, Arc<crate::room::Room>> {
        &self.state.rooms
    }

    pub fn commands(self) -> &'a Arc<crate::room_actor::RoomCommandGateway> {
        &self.state.room_commands
    }

    pub fn metadata_refresh_gate(self) -> &'a Arc<Semaphore> {
        &self.state.room_metadata_refresh_gate
    }
}

/// Durable side: PostgreSQL, ordered persistence writer and high-frequency telemetry.
#[derive(Clone, Copy)]
pub struct PersistenceHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> PersistenceHandle<'a> {
    pub fn db(self) -> &'a crate::db::DbManager {
        &self.state.db_manager
    }

    pub fn worker(self) -> &'a Arc<crate::persistence::PersistenceWorker> {
        &self.state.persistence_worker
    }

    pub fn high_frequency(
        self,
    ) -> &'a Arc<crate::persistence::high_frequency::HighFrequencyWriter> {
        &self.state.high_frequency_writer
    }

    pub fn round_store(self) -> &'a Arc<crate::round_store::RoundStore> {
        &self.state.round_store
    }
}

/// Plugins, extensions, SSE fan-out, command registry and outbound Phira HTTP.
#[derive(Clone, Copy)]
pub struct PluginHostHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> PluginHostHandle<'a> {
    pub fn manager(self) -> &'a Arc<PluginManager> {
        &self.state.plugin_manager
    }

    pub fn extensions(self) -> &'a Arc<ExtensionManager> {
        &self.state.extensions
    }

    pub fn sse_hub(self) -> &'a Arc<SseHub> {
        &self.state.events
    }

    pub fn command_registry(self) -> &'a Arc<crate::command_registry::CommandRegistry> {
        &self.state.command_registry
    }

    pub fn tcp_sender(self) -> Option<&'a mpsc::Sender<crate::plugin_tcp::PluginTcpCommand>> {
        self.state.plugin_tcp_tx.as_ref()
    }

    pub fn phira_client(self) -> &'a Arc<crate::phira_client::PhiraRetryClient> {
        &self.state.phira_client
    }
}

/// Shutdown signal, runtime diagnostics, CLI status and low-rate timers.
#[derive(Clone, Copy)]
pub struct ShutdownCoordinatorHandle<'a> {
    state: &'a PlusServerState,
}

impl<'a> ShutdownCoordinatorHandle<'a> {
    pub fn started_at(self) -> Instant {
        self.state.started_at
    }

    pub fn notify(self) -> &'a Notify {
        &self.state.shutdown
    }

    pub fn shutting_down(self) -> &'a AtomicBool {
        &self.state.shutting_down
    }

    pub fn event_bus(self) -> &'a Arc<crate::event_bus::EventBus> {
        &self.state.event_bus
    }

    pub fn cli_status(self) -> &'a Arc<crate::cli_status::CliStatus> {
        &self.state.cli_status
    }

    pub fn last_all_offline_at(self) -> &'a Mutex<Instant> {
        &self.state.last_all_offline_at
    }

    pub fn pending_update(self) -> &'a Mutex<Option<String>> {
        &self.state.pending_update
    }
}

/// The seven narrow handles, produced together by [`PlusServerState::handles`].
#[derive(Clone, Copy)]
pub struct ServerHandles<'a> {
    config: ConfigHandle<'a>,
    security: SecurityHandle<'a>,
    session: SessionHandle<'a>,
    room: RoomHandle<'a>,
    persistence: PersistenceHandle<'a>,
    plugin: PluginHostHandle<'a>,
    shutdown: ShutdownCoordinatorHandle<'a>,
}

impl PlusServerState {
    /// Borrow the seven narrow capability handles for this state.
    pub fn handles(&self) -> ServerHandles<'_> {
        ServerHandles {
            config: ConfigHandle { state: self },
            security: SecurityHandle { state: self },
            session: SessionHandle { state: self },
            room: RoomHandle { state: self },
            persistence: PersistenceHandle { state: self },
            plugin: PluginHostHandle { state: self },
            shutdown: ShutdownCoordinatorHandle { state: self },
        }
    }
}

impl<'a> ServerHandles<'a> {
    pub fn config(self) -> ConfigHandle<'a> {
        self.config
    }

    pub fn security(self) -> SecurityHandle<'a> {
        self.security
    }

    pub fn session(self) -> SessionHandle<'a> {
        self.session
    }

    pub fn room(self) -> RoomHandle<'a> {
        self.room
    }

    pub fn persistence(self) -> PersistenceHandle<'a> {
        self.persistence
    }

    pub fn plugin(self) -> PluginHostHandle<'a> {
        self.plugin
    }

    pub fn shutdown(self) -> ShutdownCoordinatorHandle<'a> {
        self.shutdown
    }
}

/// Phira-mp+ 服务器
pub struct PlusServer {
    pub state: Arc<PlusServerState>,
    pub(super) listener: TcpListener,
}

/// 服务器统计信息
pub struct ServerStats {
    pub users_online: usize,
    pub active_rooms: usize,
    pub active_sessions: usize,
    pub loaded_plugins: usize,
    pub port: u16,
}
