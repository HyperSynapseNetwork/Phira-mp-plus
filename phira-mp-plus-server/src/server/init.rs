//! PlusServer::new() — full server initialization.

use crate::ban::BanManager;
use crate::extensions::ExtensionManager;
use crate::plugin::PluginManager;
use crate::plugin_http::{PluginHttpServer, SseHub};
use anyhow::Result;
use phira_mp_plus_server_api as api;
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex, Notify, RwLock, Semaphore};
use tracing::{error, info, warn};

use super::config::{IdMap, LiveConfig, PlusConfig, SafeMap};
use super::events::{spawn_event_subscribers, spawn_runtime_event_observer};
use super::state::{
    PlusServer, PlusServerState, CONNECTION_LIMITER_CLEANUP_SECS, ROOM_METADATA_REFRESH_CONCURRENCY,
};

/// Supervisor name of the server-instance heartbeat task and its degradation
/// key. A missing/blank heartbeat weakens crash-recovery playtime accounting,
/// but it is a recoverable dependency failure rather than a dead task.
const SERVER_INSTANCE_HEARTBEAT_TASK: &str = "server-instance-heartbeat";

/// Apply one heartbeat result to the recoverable-failure tracker.
///
/// The degradation is reported once when the consecutive-failure threshold is
/// crossed, and cleared on the first subsequent success. Clearing (rather than
/// latching a global counter) is what lets `/health/ready` recover after a
/// transient PostgreSQL outage or an instance row that was re-registered.
fn handle_heartbeat_result(
    tracker: &mut crate::supervisor_actor::RecoverableFailureTracker,
    result: Result<(), String>,
) {
    match result {
        Ok(()) => {
            if tracker.record_success() {
                crate::supervisor_actor::clear_recoverable_degraded(SERVER_INSTANCE_HEARTBEAT_TASK);
                tracing::info!(
                    "server instance heartbeat recovered; readiness is no longer degraded"
                );
            }
        }
        Err(error) => match tracker.record_failure() {
            Some(failures) => {
                crate::supervisor_actor::mark_recoverable_degraded(
                    SERVER_INSTANCE_HEARTBEAT_TASK,
                    format!(
                        "server instance heartbeat failed {failures} times consecutively: {error}"
                    ),
                );
            }
            None => {
                tracing::warn!(
                    error = %error,
                    consecutive_failures = tracker.consecutive_failures(),
                    "server instance heartbeat failed"
                );
            }
        },
    }
}

impl PlusServer {
    /// 创建新的 Phira-mp+ 服务器
    pub async fn new(config: PlusConfig) -> Result<Self> {
        // Windows 下 IPV6_V6ONLY 默认 true，[::] 不收 IPv4 连接。
        // Linux 下 IPV6_V6ONLY 默认 false，绑 [::] 即可收 IPv4。
        // 统一使用 0.0.0.0 确保两平台局域网 IP 都能连。
        let addr = std::net::SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), config.port);
        let listener = bind_listener_with_retry(addr).await?;
        info!("Phira-mp+ listening on tcp://{}", addr);

        // 初始化 Supervisor Actor（接受子任务注册与健康检查）
        crate::supervisor_actor::init();

        // 初始化 Server Instance ID（用于区分 crash 后重启的 playtime session）
        let instance_id = crate::server_instance::init();
        info!("server instance ID: {instance_id}");

        let (lost_con_tx, mut lost_con_rx) = mpsc::channel(1024);

        // 初始化扩展管理器
        let extensions = Arc::new(ExtensionManager::new(config.extensions_file.clone()));

        // 初始化插件管理器
        let plugin_manager = Arc::new(PluginManager::new(
            &config.plugins_dir,
            Arc::clone(&extensions),
            config.wasm_runtime.clone(),
        ));

        // 初始化黑名单管理器
        let ban_manager = Arc::new(BanManager::new(Arc::clone(&extensions)));

        let http_port = config.http_port;
        let rate_limit = config.connection_rate_limit;
        let rate_window = config.connection_rate_window;
        let mut admin_ids: std::collections::HashSet<i32> =
            config.admin_phira_ids.iter().copied().collect();
        if admin_ids.is_empty() {
            if let Ok(raw) = std::fs::read_to_string("data/admin-phira-ids.json") {
                if let Ok(ids) = serde_json::from_str::<Vec<i32>>(&raw) {
                    admin_ids.extend(ids.into_iter().filter(|id| *id > 0));
                }
            }
        }
        let runtime = config.runtime.clone();
        // PostgreSQL is required infrastructure — the server refuses to start if
        // the connection or migration fails. In embedded mode the managed
        // cluster on 127.0.0.1 is started by the process entry point before
        // this point and its loopback URL is derived from the config.
        let db_url = config.effective_database_url();
        let db_pool_config = config.db_pool_config();
        let db_manager = crate::db::DbManager::new_with_pool_config(&db_url, db_pool_config)
            .await
            .map_err(|e| {
                crate::error::AppError::Database(format!(
                    "PostgreSQL init failed: {e}; PMP requires PostgreSQL and will not start without it."
                ))
            })?;
        // Register DB globally BEFORE PersistenceWorker spawns, so persistence
        // and telemetry code can access the database from the start.
        let _ = crate::internal_hooks::DB.set(db_manager.clone());
        // Register this server instance in mp_server_instances so crash
        // recovery can accrue playtime only up to this instance's last known
        // alive time. A failure here must stop startup: without the row the
        // recovery bound is missing and stale sessions would either count
        // downtime as playtime or silently accrue zero.
        {
            let now = crate::db::now_ms();
            db_manager
                .require_server_instance_registration(instance_id, now)
                .await
                .map_err(|e| {
                    crate::error::AppError::Database(format!(
                        "PostgreSQL server instance registration failed: {e}; \
                         PMP refuses to start without the crash-recovery anchor row."
                    ))
                })?;
            // Heartbeat: keep last_alive_at fresh so a crash is not counted
            // as playtime beyond the last heartbeat.  After several consecutive
            // failures report a *recoverable* degradation — the
            // crash-recovery playtime accuracy depends on this row staying
            // fresh, but a later successful heartbeat must clear the signal so
            // readiness returns without a process restart.
            let hb_db = db_manager.clone();
            let hb_id = instance_id.to_string();
            crate::supervisor_actor::spawn_named(SERVER_INSTANCE_HEARTBEAT_TASK, async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                interval.tick().await; // skip first immediate tick
                let mut tracker = crate::supervisor_actor::RecoverableFailureTracker::new();
                loop {
                    interval.tick().await;
                    let now = crate::db::now_ms();
                    let result = hb_db.heartbeat_server_instance(&hb_id, now).await;
                    handle_heartbeat_result(&mut tracker, result);
                }
            });
        }
        let command_registry = Arc::new(crate::command_registry::runtime_registry());
        let event_bus = Arc::new(crate::event_bus::EventBus::new_with_trace(
            crate::runtime_diagnostics::EVENT_BUS_CHANNEL_CAPACITY,
            crate::runtime_diagnostics::EVENT_TRACE_WINDOW,
        ));
        spawn_runtime_event_observer(Arc::clone(&event_bus));
        let persistence_worker = crate::persistence::PersistenceWorker::spawn(
            runtime.persistence_queue_capacity,
            db_manager.clone(),
        );
        let high_frequency_writer = Arc::new(
            crate::persistence::high_frequency::HighFrequencyWriter::spawn(
                runtime.high_frequency.clone(),
                Arc::new(db_manager.clone()),
            ),
        );
        let room_commands = Arc::new(crate::room_actor::RoomCommandGateway::new());
        // Start PluginTcpActor for plugin TCP capabilities
        let (plugin_tcp_tx, plugin_tcp_rx) =
            mpsc::channel::<crate::plugin_tcp::PluginTcpCommand>(256);
        {
            let mut actor = crate::plugin_tcp::PluginTcpActor::new(plugin_tcp_rx);

            // Wire the TCP event callback to dispatch tcp:accept/receive/disconnect/error
            // events to the owning plugin via call_plugin_api.
            // The worker awaits this future directly — no inner tokio::spawn.
            use std::future::Future;
            use std::pin::Pin;
            let pm_for_tcp = Arc::clone(&plugin_manager);
            let tcp_event_cb: Arc<
                dyn Fn(String, serde_json::Value) -> Pin<Box<dyn Future<Output = ()> + Send>>
                    + Send
                    + Sync,
            > = Arc::new(move |event_type, payload| {
                let pm = Arc::clone(&pm_for_tcp);
                // Extract plugin_id before moving the payload into the future;
                // cloning the whole payload would duplicate large receive data.
                let plugin_id = payload
                    .get("plugin_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                Box::pin(async move {
                    if let Some(plugin_id) = plugin_id {
                        let _ = pm
                            .call_plugin_api(
                                &plugin_id,
                                "tcp:event",
                                vec![serde_json::json!(event_type), payload],
                            )
                            .await;
                    }
                })
            });

            actor.set_event_callback(Arc::clone(&tcp_event_cb));
            plugin_manager.set_tcp_callback(tcp_event_cb);

            crate::supervisor_actor::spawn_critical("plugin-tcp-actor", async move {
                actor.run().await;
            });
        }
        plugin_manager.set_plugin_tcp_tx(plugin_tcp_tx.clone());
        let phira_client = Arc::new(crate::phira_client::PhiraRetryClient::new(
            runtime.phira_http.clone().into_policy(),
        )?);
        let events = Arc::new(SseHub::new());
        // Capture config fields before config is consumed by state
        let trusted_forwarded_http_port = config.trusted_forwarded_http_port;
        let http_bind_address = config.http_bind_address.clone();
        let max_pending_auth = config.max_pending_auth;
        let max_sessions = config.max_sessions;
        // 运行时开关初始值（YAML 播种，config 随后 move 进 state）。
        let initial_room_creation_enabled = config.room_creation_enabled;
        let initial_auto_update_enabled = config.auto_update.enabled;
        let live_config = Arc::new(RwLock::new(LiveConfig::from_full(&config)));
        let state = Arc::new(PlusServerState {
            started_at: std::time::Instant::now(),
            config,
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
            room_creation_enabled: AtomicBool::new(initial_room_creation_enabled),
            auto_update_enabled: AtomicBool::new(initial_auto_update_enabled),
            connection_limiter: crate::rate_limiter::ConnectionRateLimiter::new(
                rate_limit,
                rate_window,
            ),
            // Trusted proxy peers get a dedicated, higher-capacity rate limiter
            // so that traffic from HAProxy/LB is not throttled by the normal
            // client limit (e.g. 30/10s) before the forwarded IP is checked.
            proxy_connection_limiter: crate::rate_limiter::ConnectionRateLimiter::new(1000, 10),
            round_store: Arc::new(crate::round_store::RoundStore::new()),
            user_room_history: SafeMap::default(),
            pre_auth_gate: Arc::new(Semaphore::new(max_pending_auth)),
            session_gate: Arc::new(Semaphore::new(max_sessions)),
            room_metadata_refresh_gate: Arc::new(Semaphore::new(ROOM_METADATA_REFRESH_CONCURRENCY)),
            command_registry,
            event_bus,
            persistence_worker,
            high_frequency_writer,
            room_commands,
            plugin_tcp_tx: Some(plugin_tcp_tx),
            phira_client,
            admin_ids: RwLock::new(admin_ids),
            room_monitor: RwLock::new(None),
            game_monitors: SafeMap::default(),
            events,
            db_manager,
            last_all_offline_at: tokio::sync::Mutex::new(std::time::Instant::now()),
            pending_update: tokio::sync::Mutex::new(None),
            cli_status: Arc::new(crate::cli_status::CliStatus::new()),
            confirmations: Arc::new(crate::confirmation::ConfirmationBroker::new()),
        });
        // Wire PersistenceWorker into ExtensionManager for persistence
        state
            .extensions
            .set_persistence_worker(&state.persistence_worker)
            .await;
        state.plugin_manager.start_event_dispatcher().await;
        spawn_event_subscribers(&state);

        // ── Startup state recovery ─────────────────────────────────────────
        // After DB connection is verified and migrations are applied, but before
        // plugins are loaded or network connections are accepted, recover any
        // state from the previous server session (unfinished rounds, etc.).
        //
        // The RoomCommandGateway mailbox MUST start BEFORE recovery so
        // restore_persistent_rooms → init_empty_room → room_mailbox_sender has
        // the self_ref/state_ref weak references available; starting it after
        // recover_state silently failed persistent room restoration.
        state.room_commands.start_mailbox(Arc::clone(&state), 1024);
        info!("startup recovery: running postgres state recovery");
        super::recovery::recover_state(&state, &state.db_manager).await?;
        info!("startup recovery: complete");
        let lost_con_state = Arc::clone(&state);
        crate::supervisor_actor::spawn_critical("lost-connection-worker", async move {
            while let Some(id) = lost_con_rx.recv().await {
                warn!("lost connection with {id}");
                let session_opt = lost_con_state.sessions.write().await.remove(&id);
                if let Some(session) = session_opt {
                    session.stream.close();
                    let user_ref = {
                        let session_guard = session.user.binding.read().await;
                        session_guard
                            .session
                            .as_ref()
                            .is_some_and(|it| it.ptr_eq(&Arc::downgrade(&session)))
                    };
                    if user_ref {
                        Arc::clone(&session.user).dangle(id).await;
                    }
                }
            }
        });

        // 初始化黑名单扩展字段
        state.ban_manager.register_fields().await;
        // PostgreSQL is the ban authority: load it before accepting sessions.
        // A load failure must abort startup (fail-closed).
        let crate::db::DbManager::Pg(pool) = &state.db_manager;
        state.ban_manager.set_pg_pool(pool.clone());
        state
            .ban_manager
            .load_from_pg()
            .await
            .map_err(|e| anyhow::anyhow!("ban authority load from PostgreSQL failed: {e}"))?;

        // 设置发送聊天消息能力（供插件使用）
        let s = Arc::clone(&state);
        state
            .plugin_manager
            .set_send_chat(Arc::new(move |uid, msg| {
                let s = Arc::clone(&s);
                tokio::spawn(async move {
                    let cmd =
                        phira_mp_common::ServerCommand::Message(phira_mp_common::Message::Chat {
                            user: 0,
                            content: msg,
                        });

                    // WASM `send.to_all` uses uid = 0.  Older code only looked up a
                    // concrete user id, so `send.to_all` could silently send to no
                    // one.  Clone user Arcs before awaiting to avoid holding the
                    // global users lock across network sends.
                    if uid == 0 {
                        let recipients = {
                            let users = s.users.read().await;
                            users.values().cloned().collect::<Vec<_>>()
                        };
                        for user in recipients {
                            // 插件 send_chat 消息非房间状态事件，cutover 不适用。
                            user.try_send(cmd.clone(), None).await;
                        }
                        return;
                    }

                    let user = {
                        let users = s.users.read().await;
                        users.get(&uid).cloned()
                    };
                    if let Some(user) = user {
                        // 插件 send_chat 消息非房间状态事件，cutover 不适用。
                        user.try_send(cmd, None).await;
                    }
                });
            }))
            .await;

        // Legacy/default state query. WIT components receive a stricter per-plugin wrapper.
        // The closure is owned by `plugin_manager`, which is itself a field of
        // `state`: capture a `Weak` so the state never keeps itself alive
        // through the plugin manager's default query handler.
        let state_query_all = api::ServerStateQuery::new({
            let weak = Arc::downgrade(&state);
            move |method: &str, args: &[Value]| -> Result<Value, String> {
                let Some(state) = weak.upgrade() else {
                    return Err("server state is no longer available".to_string());
                };
                super::query::server_state_query_for_host(&state, method, args)
            }
        });
        state
            .plugin_manager
            .set_default_state(state_query_all)
            .await;

        // http_port>0 时才启动 HTTP 服务
        let http_server = if http_port > 0 {
            let srv = Arc::new(PluginHttpServer::new(
                http_port,
                &http_bind_address,
                trusted_forwarded_http_port,
                Arc::clone(&state.events),
            ));
            let http_handle =
                api::HttpHandle::new(crate::plugin_http::HttpHandleBridge(Arc::clone(&srv)));
            state.plugin_manager.set_http_handle(http_handle).await;
            Some(srv)
        } else {
            None
        };
        // 设置 WIT 组件模型所需的服务端状态引用
        state
            .plugin_manager
            .set_server_state(Arc::clone(&state))
            .await;
        // 设置命令注册表的 Room ID 补全引用
        state.command_registry.install_room_completer(&state);

        // Session actor mailbox 在每连接认证后独立初始化，不再需要全局 init。

        // 加载插件
        let plugin_count = state.plugin_manager.load_plugins().await.unwrap_or(0);
        info!("loaded {} plugin(s)", plugin_count);

        // 初始化内置功能（欢迎语/追踪/排行等）
        let http_server_ref = http_server.as_ref().map(|s| Arc::clone(s));
        crate::internal_hooks::init_internal_hooks(&state, &http_server_ref, &state.plugin_manager)
            .await;

        // 启动中央 HTTP 服务器（所有路由已注册完毕）
        // The `start()` method binds the listener; failure is reported to Supervisor.
        if let Some(srv) = http_server {
            let http_state = Arc::clone(&state);
            crate::supervisor_actor::spawn_named("http-server", async move {
                if let Err(err) = srv.start(http_state).await {
                    error!("HTTP server failed to start: {err}");
                    crate::supervisor_actor::report_critical_failure("http-server", err).await;
                }
            });
        }

        // Periodic side tasks below hold `Weak` state references: they must not
        // keep the server state alive on their own, otherwise a shutdown could
        // never drop the final `Arc<PlusServerState>` (and its sockets/persistence handles).
        // The strong reference is taken only for the duration of one tick, so
        // a task can linger up to one interval after shutdown without pinning
        // the state; the `shutting_down` check makes the next tick a no-op.
        let persist_weak = Arc::downgrade(&state);
        crate::supervisor_actor::spawn_named("auth-cache-persist", async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let Some(state) = persist_weak.upgrade() else {
                    break;
                };
                if state
                    .handles()
                    .shutdown()
                    .shutting_down()
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    break;
                }
                if let Err(e) = state.extensions.persist().await {
                    warn!("auth cache persist: {e}");
                }
            }
        });

        let limiter_cleanup_weak = Arc::downgrade(&state);
        crate::supervisor_actor::spawn_named("rate-limiter-cleanup", async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(
                    CONNECTION_LIMITER_CLEANUP_SECS,
                ))
                .await;
                let Some(state) = limiter_cleanup_weak.upgrade() else {
                    break;
                };
                if state
                    .handles()
                    .shutdown()
                    .shutting_down()
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    break;
                }
                state.handles().security().connection_limiter().cleanup();
                state
                    .handles()
                    .security()
                    .proxy_connection_limiter()
                    .cleanup();
            }
        });

        // PostgreSQL 每表保留策略定期清理（每小时检查一次）。
        if !state.config.table_retention.is_empty() {
            let retention = state.config.table_retention.clone();
            let cleanup_weak = Arc::downgrade(&state);
            crate::supervisor_actor::spawn_named("retention-cleanup", async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    let Some(state) = cleanup_weak.upgrade() else {
                        break;
                    };
                    if state
                        .handles()
                        .shutdown()
                        .shutting_down()
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        break;
                    }
                    if let Some(db) = crate::internal_hooks::DB.get() {
                        db.cleanup_expired(&retention).await;
                    }
                }
            });
        }

        // OpenUDS: start the local control server if enabled. The transport is
        // platform-selected (Unix domain socket or Windows named pipe).
        if state.config.openuds.enabled {
            let uds_state = Arc::clone(&state);
            let uds_config = state.config.openuds.clone();
            crate::supervisor_actor::spawn_named("openuds-server", async move {
                crate::openuds::server::start(uds_state, &uds_config).await;
            });
        }

        Ok(Self { state, listener })
    }
}

/// 自动更新接管时旧进程刚退出、监听端口可能尚未释放，短暂重试窗口保证
/// 新进程能绑定成功（正常启动首次即成功，无额外延迟）。
const BIND_RETRY_WINDOW_MS: u64 = 3000;
const BIND_RETRY_INTERVAL_MS: u64 = 200;

async fn bind_listener_with_retry(addr: std::net::SocketAddr) -> Result<TcpListener> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(BIND_RETRY_WINDOW_MS);
    loop {
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(e) if std::time::Instant::now() < deadline => {
                warn!(
                    "监听端口 {addr} 绑定失败（旧进程可能尚未退出），{BIND_RETRY_INTERVAL_MS}ms 后重试: {e}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(BIND_RETRY_INTERVAL_MS)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{handle_heartbeat_result, SERVER_INSTANCE_HEARTBEAT_TASK};
    use crate::supervisor_actor::{
        clear_recoverable_degraded, is_degraded, recoverable_degradations,
    };

    /// P2-3 negative control: three consecutive heartbeat failures must make
    /// the supervisor degraded, and one subsequent success must clear the
    /// signal again. The previous implementation folded the threshold into the
    /// permanent critical counter, so readiness stayed `not ready` until a
    /// process restart even after PostgreSQL recovered.
    #[tokio::test]
    async fn heartbeat_failures_degrade_and_success_restores_readiness() {
        // Reset the process-wide supervisor state for this test.
        crate::supervisor_actor::init();
        clear_recoverable_degraded(SERVER_INSTANCE_HEARTBEAT_TASK);
        let mut tracker = crate::supervisor_actor::RecoverableFailureTracker::new();

        handle_heartbeat_result(&mut tracker, Err("postgres unavailable".to_string()));
        handle_heartbeat_result(&mut tracker, Err("postgres unavailable".to_string()));
        assert!(!tracker.is_degraded());
        assert!(!is_degraded(), "two failures stay below the threshold");
        assert!(!recoverable_degradations()
            .iter()
            .any(|name| name == SERVER_INSTANCE_HEARTBEAT_TASK));

        handle_heartbeat_result(&mut tracker, Err("postgres unavailable".to_string()));
        assert!(tracker.is_degraded());
        assert!(
            is_degraded(),
            "three consecutive heartbeat failures must block readiness"
        );
        assert!(recoverable_degradations()
            .iter()
            .any(|name| name == SERVER_INSTANCE_HEARTBEAT_TASK));

        let health = crate::persistence::PersistenceWorker::noop().health();
        let ready = crate::plugin_http::readiness_issues(is_degraded(), false, &health, Some(true));
        assert!(
            ready.iter().any(|issue| issue == "supervisor is degraded"),
            "readiness must fail while the heartbeat is degraded: {ready:?}"
        );

        // The instance row was re-created/re-registered (or PostgreSQL came
        // back): the first successful heartbeat must restore readiness.
        handle_heartbeat_result(&mut tracker, Ok(()));
        assert!(!tracker.is_degraded());
        assert!(
            !is_degraded(),
            "a successful heartbeat must clear the degradation without a restart"
        );
        assert!(
            crate::plugin_http::readiness_issues(is_degraded(), false, &health, Some(true))
                .is_empty(),
            "readiness must recover after a successful heartbeat"
        );
        assert!(!recoverable_degradations()
            .iter()
            .any(|name| name == SERVER_INSTANCE_HEARTBEAT_TASK));

        // Negative control: a permanent critical failure (a dead critical
        // task) is not cleared by a later heartbeat success. Only the
        // recoverable heartbeat signal may clear.
        handle_heartbeat_result(&mut tracker, Err("postgres unavailable".to_string()));
        handle_heartbeat_result(&mut tracker, Err("postgres unavailable".to_string()));
        handle_heartbeat_result(&mut tracker, Err("postgres unavailable".to_string()));
        assert!(tracker.is_degraded());
        assert!(recoverable_degradations()
            .iter()
            .any(|name| name == SERVER_INSTANCE_HEARTBEAT_TASK));

        crate::supervisor_actor::report_critical_failure(
            "test-permanent-critical",
            "unit-test failure",
        )
        .await;
        for _ in 0..100 {
            if crate::supervisor_actor::critical_failure_count() > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            is_degraded(),
            "the permanent critical failure must be observable"
        );

        handle_heartbeat_result(&mut tracker, Ok(()));
        assert!(
            !recoverable_degradations()
                .iter()
                .any(|name| name == SERVER_INSTANCE_HEARTBEAT_TASK),
            "the heartbeat recovery must still clear its own degradation"
        );
        assert!(
            is_degraded(),
            "a heartbeat success must not clear a permanent critical failure"
        );
    }
}
