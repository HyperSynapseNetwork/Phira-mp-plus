//! Benchmark 专用隔离沙箱。
//!
//! 压测不得修改生产 `PlusServerState`：虚拟用户、房间、成员、聊天与
//! Touches/Judges 全部落在一个独立的 `PlusServerState` 中。该状态：
//!
//! - 拥有独立的 `users` / `rooms` / `sessions` 映射，不消耗生产房间/会话配额；
//! - 拥有独立的 `RoomCommandGateway` 与每房 mailbox，房间 actor 的
//!   `Weak<PlusServerState>` 指向沙箱自身，不会回写生产房间；
//! - 使用空的 `PluginManager`（未加载任何插件、未启动事件分发器），
//!   压测产生的插件事件不会到达生产插件；
//! - 使用内存版 `RoundStore`（不访问 PostgreSQL）；
//! - 使用 no-op `PersistenceWorker` / `HighFrequencyWriter`（不写 PG）；
//! - 使用独立的 `EventBus` / `SseHub`，不向生产事件流或 SSE 客户端广播；
//! - `DbManager` 是一个惰性的不可达句柄：任何误用的 SQL 都会失败而不是
//!   回落到生产数据库（fail-closed）。
//!
//! 沙箱销毁时通过 [`Drop`] 关闭全部 mailbox，保证取消/超时路径也不会让
//! actor 任务长期持有沙箱状态。

use crate::ban::BanManager;
use crate::extensions::ExtensionManager;
use crate::persistence::high_frequency::HighFrequencyWriter;
use crate::persistence::PersistenceWorker;
use crate::plugin::{PluginManager, WasmRuntimeConfig};
use crate::plugin_http::SseHub;
use crate::room_actor::RoomCommandGateway;
use crate::round_store::RoundStore;
use crate::server::config::{IdMap, LiveConfig, PlusConfig, SafeMap};
use crate::server::PlusServerState;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, Mutex, Notify, RwLock, Semaphore};

/// 沙箱同时存在的房间上限（与 Ramp 模式的硬上限一致）。
pub(super) const SANDBOX_MAX_ROOMS: usize = 5_000;
/// 沙箱虚拟会话上限：每个房间 2 个成员。
pub(super) const SANDBOX_MAX_SESSIONS: usize = SANDBOX_MAX_ROOMS * 2;
/// 沙箱每房 mailbox 容量。独立于生产 `runtime` 配置，压测队列不会占用
/// 生产 mailbox 容量。
pub(super) const SANDBOX_MAILBOX_CAPACITY: usize = 512;
/// 惰性、不可达的 PostgreSQL 目标。仅用于构造 `DbManager`，永不连接生产库。
const SANDBOX_DATABASE_URL: &str = "postgres://pmp_benchmark@127.0.0.1:1/pmp_benchmark_sandbox";

/// 一个完全隔离的 benchmark 运行状态。
pub struct BenchmarkSandbox {
    state: Arc<PlusServerState>,
}

impl BenchmarkSandbox {
    /// 从生产状态读取不可变配置快照，构造独立沙箱。
    ///
    /// 只复制配置（`PlusConfig`），不复制任何用户、房间、插件、数据库句柄
    /// 或事件总线。
    pub fn from_production(server: &PlusServerState) -> Result<Self, String> {
        Self::from_config(server.config.clone())
    }

    /// 使用给定配置构造独立沙箱。
    pub fn from_config(mut config: PlusConfig) -> Result<Self, String> {
        // 沙箱配额独立于生产配置：生产 `max_rooms` 再低也不会限制压测，
        // 压测也不会占用生产计数。
        config.max_rooms = Some(SANDBOX_MAX_ROOMS);
        config.max_sessions = SANDBOX_MAX_SESSIONS;

        let extensions = Arc::new(ExtensionManager::new_in_memory());
        let plugin_manager = Arc::new(PluginManager::new(
            "",
            Arc::clone(&extensions),
            WasmRuntimeConfig::default(),
        ));
        let ban_manager = Arc::new(BanManager::new(Arc::clone(&extensions)));
        let db_manager = sandbox_db_manager()?;
        let round_store = Arc::new(RoundStore::in_memory());
        let event_bus = Arc::new(crate::event_bus::EventBus::new(1024));
        let events = Arc::new(SseHub::new());
        let room_commands = Arc::new(RoomCommandGateway::new());
        let (lost_con_tx, _lost_con_rx) = mpsc::channel(16);
        let live_config = Arc::new(RwLock::new(LiveConfig::from_full(&config)));
        let phira_client = Arc::new(
            crate::phira_client::PhiraRetryClient::new(
                config.runtime.phira_http.clone().into_policy(),
            )
            .map_err(|e| format!("benchmark sandbox phira client init failed: {e}"))?,
        );

        let state = Arc::new(PlusServerState {
            started_at: Instant::now(),
            live_config,
            sessions: IdMap::default(),
            users: SafeMap::default(),
            user_registration_gate: Mutex::new(()),
            rooms: SafeMap::default(),
            lost_con_tx,
            plugin_manager,
            extensions,
            ban_manager,
            shutdown: Notify::new(),
            shutting_down: AtomicBool::new(false),
            accept_new_connections: AtomicBool::new(true),
            room_creation_enabled: AtomicBool::new(true),
            auto_update_enabled: AtomicBool::new(false),
            connection_limiter: crate::rate_limiter::ConnectionRateLimiter::new(
                config.connection_rate_limit,
                config.connection_rate_window,
            ),
            proxy_connection_limiter: crate::rate_limiter::ConnectionRateLimiter::new(
                config.connection_rate_limit,
                config.connection_rate_window,
            ),
            round_store,
            user_room_history: SafeMap::default(),
            pre_auth_gate: Arc::new(Semaphore::new(config.max_pending_auth.max(1))),
            session_gate: Arc::new(Semaphore::new(config.max_sessions.max(1))),
            room_metadata_refresh_gate: Arc::new(Semaphore::new(8)),
            command_registry: Arc::new(crate::command_registry::CommandRegistry::new()),
            event_bus,
            persistence_worker: PersistenceWorker::noop(),
            high_frequency_writer: Arc::new(HighFrequencyWriter::noop()),
            room_commands: Arc::clone(&room_commands),
            phira_client,
            admin_ids: RwLock::new(std::collections::HashSet::new()),
            events,
            room_monitor: RwLock::new(None),
            game_monitors: SafeMap::default(),
            db_manager,
            plugin_tcp_tx: None,
            last_all_offline_at: Mutex::new(Instant::now()),
            pending_update: Mutex::new(None),
            cli_status: Arc::new(crate::cli_status::CliStatus::new()),
            confirmations: Arc::new(crate::confirmation::ConfirmationBroker::new()),
            config,
        });

        // 绑定弱引用到沙箱自身；生产 gateway 不会被使用。
        room_commands.start_mailbox(Arc::clone(&state), SANDBOX_MAILBOX_CAPACITY);
        Ok(Self { state })
    }

    /// 沙箱状态。所有 benchmark 写入只能通过该状态完成。
    pub fn state(&self) -> &Arc<PlusServerState> {
        &self.state
    }
}

impl Drop for BenchmarkSandbox {
    fn drop(&mut self) {
        // 取消/超时路径不会执行异步 teardown。先清空 mailbox sender，让
        // 房间 actor 任务在下一个 recv 返回 None 后退出。
        self.state.room_commands.close_all_mailboxes();
        // 沙箱 User 持有 `Arc<PlusServerState>`，若不清理 users 映射会形成
        // state → users → User → state 的自引用环。异步 teardown 之外的
        // 取消路径必须同步断开该环；这里只触碰沙箱自己的映射。
        for _ in 0..4 {
            if let Ok(mut users) = self.state.users.try_write() {
                users.clear();
                break;
            }
            std::thread::yield_now();
        }
        for _ in 0..4 {
            if let Ok(mut rooms) = self.state.rooms.try_write() {
                rooms.clear();
                break;
            }
            std::thread::yield_now();
        }
    }
}

#[cfg(feature = "postgres")]
fn sandbox_db_manager() -> Result<crate::db::DbManager, String> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(std::time::Duration::from_millis(250))
        // never connects now; any accidental query fails against loopback:1
        .connect_lazy(SANDBOX_DATABASE_URL)
        .map_err(|e| format!("benchmark sandbox database sink init failed: {e}"))?;
    Ok(crate::db::DbManager::Pg(pool))
}

#[cfg(not(feature = "postgres"))]
fn sandbox_db_manager() -> Result<crate::db::DbManager, String> {
    Err("benchmark sandbox requires the `postgres` feature for DbManager".to_string())
}
