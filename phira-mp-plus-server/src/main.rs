#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use anyhow::{anyhow, Result};
use clap::Parser;
use phira_mp_plus_server::benchmark::mode::{BenchmarkMode, ModeParams};
use phira_mp_plus_server::benchmark::BenchmarkHarness;
use phira_mp_plus_server::cli_status::CliStatus;
use phira_mp_plus_server::server::accept::AcceptBackoff;
use phira_mp_plus_server::server::{PlusConfig, PlusConfigCli, PlusServer};
use phira_mp_plus_server::terminal::TerminalProfile;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Parser, Debug)]
#[command(
    name = "pmpd",
    author,
    version,
    about = "Enhanced Phira multiplayer server",
    long_about = "Phira multiplayer server with WASM plugins, an administrative console, and extension APIs."
)]
struct Args {
    #[arg(
        short,
        long,
        help = "TCP listen port (overrides YAML only when provided)"
    )]
    port: Option<u16>,

    #[arg(
        short = 'd',
        long = "plugins-dir",
        help = "WASM plugin directory (overrides YAML only when provided)"
    )]
    plugins_dir: Option<String>,

    #[arg(
        short = 'e',
        long = "ext-file",
        help = "Extension data file (overrides YAML only when provided)"
    )]
    extensions_file: Option<String>,

    #[arg(short, long, default_value = "pmpd", help = "Log file prefix")]
    log_file: String,

    #[arg(
        short = 'm',
        long = "monitor",
        help = "User ID allowed to spectate; may be repeated"
    )]
    monitors: Vec<i32>,

    #[arg(
        long = "http-port",
        help = "HTTP and SSE listen port (overrides YAML only when provided)"
    )]
    http_port: Option<u16>,

    #[arg(
        long = "forwarded-http-port",
        help = "Trusted forwarded-header compatibility HTTP port (0 = disabled; overrides YAML only when provided)"
    )]
    trusted_forwarded_http_port: Option<u16>,

    #[arg(
        short = 'c',
        long = "config",
        default_value = "server_config.yml",
        help = "YAML configuration file"
    )]
    config: String,

    #[arg(
        long = "work-dir",
        help = "Working directory for relative data/plugins/log paths (set before loading config)"
    )]
    work_dir: Option<String>,

    #[arg(
        long = "ignore-legacy-wal",
        help = "Start even when undrained legacy WAL/dead-letter files from a pre-PostgreSQL-authority release are present (the files are ignored, not replayed or deleted)"
    )]
    ignore_legacy_wal: bool,

    #[arg(
        long = "service",
        help = "Windows only: run under the Windows Service Control Manager (installed service mode)"
    )]
    service: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Run the in-process sandbox benchmark without starting the server.
    Benchmark {
        #[command(subcommand)]
        command: BenchmarkCommand,
    },
}

#[derive(clap::Subcommand, Debug)]
enum BenchmarkCommand {
    Run(BenchmarkRunArgs),
}

#[derive(clap::Args, Debug)]
struct BenchmarkRunArgs {
    #[command(subcommand)]
    mode: BenchmarkRunMode,
}

#[derive(clap::Args, Debug, Clone)]
struct BenchmarkCommonArgs {
    /// Duration in seconds (0 runs one tick).
    #[arg(long, default_value_t = 60)]
    duration: u64,

    /// Output format. The one-shot entry point emits only JSON.
    #[arg(long, default_value = "json", value_parser = ["json"])]
    output: String,

    /// Explicitly disable any UI; the one-shot entry point is always headless.
    #[arg(long)]
    headless: bool,
}

#[derive(clap::Subcommand, Debug)]
enum BenchmarkRunMode {
    Fixed {
        #[command(flatten)]
        common: BenchmarkCommonArgs,

        /// Maximum simultaneously playing rooms.
        #[arg(long = "playing-rooms", visible_alias = "rooms", default_value_t = 0)]
        playing_rooms: u32,
    },
    Ramp {
        #[command(flatten)]
        common: BenchmarkCommonArgs,

        /// CPU cap percentage (0-100).
        #[arg(long, default_value_t = 0.0)]
        cpu: f64,

        /// RAM cap (e.g. 4096m, 4g, or raw bytes).
        #[arg(long, value_parser = ModeParams::parse_ram_bytes)]
        ram: Option<u64>,
    },
}

/// 在 Linux 下提前配置 jemalloc 以更快地归还空闲内存给 OS。
/// 可通过环境变量 `MALLOC_CONF` 覆盖（例如 `MALLOC_CONF=background_thread:false`）。
fn configure_jemalloc() {
    #[cfg(target_os = "linux")]
    {
        // 仅在用户未显式设置 MALLOC_CONF 时使用优化的默认值
        if std::env::var("MALLOC_CONF").is_err() {
            std::env::set_var(
                "MALLOC_CONF",
                "background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000",
            );
        }
    }
}

#[cfg(windows)]
mod windows_service;

fn main() -> Result<()> {
    // Allocator and terminal environment configuration must happen before the
    // Tokio runtime starts worker threads: `std::env::set_var` is not safe to
    // call while other threads may read the process environment.
    configure_jemalloc();
    let terminal = TerminalProfile::detect();
    terminal.apply_environment();
    let args = Args::parse();
    if args.service {
        // Windows service mode owns the runtime: the SCM dispatcher must run on
        // the process main thread, so `windows_service::run` builds the Tokio
        // runtime inside the service main callback instead of using `main`'s
        // runtime.
        #[cfg(windows)]
        {
            return windows_service::run(args);
        }
        #[cfg(not(windows))]
        {
            let _ = &args;
            return Err(anyhow!(
                "--service is only supported on Windows; run pmpd without --service"
            ));
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run(args))
}

#[allow(clippy::collapsible_if)]
async fn run(mut args: Args) -> Result<()> {
    if let Some(work_dir) = args.work_dir.as_deref() {
        std::env::set_current_dir(work_dir)
            .map_err(|error| anyhow!("--work-dir {work_dir}: {error}"))?;
    }

    // `pmpd benchmark` runs the in-process sandbox without starting the
    // server. The daemon is always headless; the TUI/CLI lives in the separate
    // `pmp` client over OpenUDS.
    if let Some(Command::Benchmark { command }) = args.command.take() {
        return run_benchmark_command(command).await;
    }

    let (mut base_config, config_load) = load_config(&args.config)?;
    base_config.config_path = args.config.clone();
    let mut config = base_config.merge_cli(PlusConfigCli {
        port: args.port,
        http_port: args.http_port,
        trusted_forwarded_http_port: args.trusted_forwarded_http_port,
        monitors: args.monitors.clone(),
        plugins_dir: args.plugins_dir.clone(),
        extensions_file: args.extensions_file.clone(),
        disable_cli: true,
    });
    config.ignore_legacy_wal = args.ignore_legacy_wal;
    config.normalize()?;
    std::fs::create_dir_all("data")?;
    std::fs::create_dir_all(&config.plugins_dir)?;
    if let Err(e) = config.validate() {
        print_startup_guidance("配置验证", &e.to_string());
        return Err(e.into());
    }

    let _log_guard = phira_mp_plus_server::logging::init(&args.log_file, None)?;
    config_load.report(&args.config);

    // Optional managed local PostgreSQL cluster ("embedded" mode). It must be
    // ready before PlusServer::new connects to PostgreSQL; the handle stops the
    // cluster after the graceful shutdown (or on an early startup error via
    // Drop). External database_url mode leaves this as None.
    let mut embedded_postgres = if config.embedded_postgres.enabled {
        match phira_mp_plus_server::embedded_postgres::EmbeddedPostgres::start(
            &config.embedded_postgres,
        )
        .await
        {
            Ok(cluster) => Some(cluster),
            Err(error) => {
                print_startup_guidance("内嵌 PostgreSQL", &error);
                return Err(anyhow!("embedded PostgreSQL startup failed: {error}"));
            }
        }
    } else {
        None
    };

    // 日志保留清理：启动时清一次，之后每天清一次（`log_retention_days`，默认 7 天；
    // 0 = 不清理）。已完成日打包成 tar.gz，超保留期的删除，避免 `log/` 无限累积。
    {
        let retention_days = config.log_retention_days;
        let log_file = args.log_file.clone();
        phira_mp_plus_server::supervisor_actor::spawn_named("log-retention", async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
            loop {
                interval.tick().await;
                let report = phira_mp_plus_server::logging::cleanup_old_logs(
                    std::path::Path::new("log"),
                    &log_file,
                    retention_days,
                );
                if report.handled > 0 || report.failed > 0 {
                    info!(
                        handled = report.handled,
                        failed = report.failed,
                        "log retention cleanup (gzip + delete) finished"
                    );
                }
                if !report.is_clean() {
                    warn!(
                        failed = report.failed,
                        "log retention cleanup had failures; see the path-specific warnings"
                    );
                }
            }
        });
    }

    // 启动时序可观测性 —— 打印生效的官方客户端兼容时序参数，
    // 便于运维在启动时一眼核对兼容时间线（最低响应时延 / 命令 deadline /
    // 认证 deadline / ProtocolHack 补偿延迟）。
    info!(
        compat_official_phira_client = config.compatibility.official_phira_client,
        minimum_response_latency_ms = config.compatibility.minimum_response_latency_ms,
        session_command_deadline_ms = config.compatibility.session_command_deadline_ms,
        commit_response_reserve_ms = config.compatibility.commit_response_reserve_ms,
        auth_deadline_ms = config.compatibility.auth_deadline_ms,
        protocol_hack_delay_ms = config.compatibility.protocol_hack_delay_ms,
        "启动时序参数（官方客户端兼容）: min_latency={}ms, cmd_deadline={}ms (commit={}ms+response={}ms), auth_deadline={}ms, hack_delay={:?}",
        config.compatibility.minimum_response_latency_ms,
        config.compatibility.session_command_deadline_ms,
        config.compatibility.session_command_deadline_ms
            .saturating_sub(config.compatibility.commit_response_reserve_ms),
        config.compatibility.commit_response_reserve_ms,
        config.compatibility.auth_deadline_ms,
        config.compatibility.protocol_hack_delay_ms,
    );

    let server = match PlusServer::new(config).await {
        Ok(server) => server,
        Err(e) => {
            if let Some(cluster) = embedded_postgres.as_mut() {
                if let Err(stop_error) = cluster.stop().await {
                    warn!(error = %stop_error, "failed to stop embedded PostgreSQL after startup failure");
                }
            }
            print_startup_guidance("服务器启动", &e.to_string());
            return Err(e);
        }
    };

    // 自动更新检查器：启动时检查一次，之后按配置间隔定期检查。
    // 检查失败只记 warn（静默降级），不影响启动。
    {
        let state = Arc::clone(&server.state);
        phira_mp_plus_server::supervisor_actor::spawn_named("auto-update-checker", async move {
            phira_mp_plus_server::auto_update::run_checker(state).await;
        });
    }

    info!(
        tcp_port = server.state.config.port,
        http_port = server.state.config.http_port,
        "server started"
    );

    // 自动更新完成标记：上一次更新替换二进制后写入目标版本，此处校验并输出
    // "更新完成"一次性提示，随后清除标记。
    if let Some(msg) = phira_mp_plus_server::auto_update::check_updated_version_notice() {
        info!(target: "auto_update", "{msg}");
    }

    // Graceful shutdown on SIGINT (Ctrl+C) / SIGTERM so accepted events are
    // drained to PostgreSQL and the high-frequency writer commits pending
    // Touch/Judge batches before the process exits.
    //
    // The SIGTERM future is built INSIDE the loop: `tokio::select!` has no
    // rule for a `#[cfg]` attribute on an individual branch (and moving a
    // single future into `select!` consumes it, so it cannot be reused across
    // loop iterations), so the cfg is applied to the expression that builds
    // the future here and the branch in the select is unconditional.  On
    // non-Unix platforms there is no SIGTERM, so the future never resolves
    // and the branch simply never fires.
    #[cfg(unix)]
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut accept_backoff = AcceptBackoff::new();
    loop {
        let sigterm_fut = {
            #[cfg(unix)]
            {
                signal.recv()
            }
            #[cfg(not(unix))]
            {
                std::future::pending::<()>()
            }
        };
        let mut pause = None;
        tokio::select! {
            result = server.accept() => {
                match result {
                    Ok(()) => accept_backoff.record_success(),
                    Err(err) => {
                        let failure = accept_backoff.record_failure_anyhow(&err);
                        match failure {
                            Some(pause) if pause.log => {
                                warn!(
                                    ?err,
                                    retry_delay_ms = pause.delay.as_millis(),
                                    "accept failed: listener resources exhausted; backing off"
                                );
                            }
                            Some(_) => {}
                            None => warn!(?err, "accept failed"),
                        }
                        pause = failure;
                    }
                }
            }
            _ = server.state.shutdown.notified() => {
                info!("shutdown requested");
                break;
            }
            _ = wait_for_ctrl_c() => {
                info!("SIGINT received; starting graceful shutdown");
                server.state.shutdown.notify_waiters();
                break;
            }
            _ = wait_for_service_stop() => {
                info!("Windows service stop requested; starting graceful shutdown");
                server.state.shutdown.notify_waiters();
                break;
            }
            _ = sigterm_fut => {
                info!("SIGTERM received; starting graceful shutdown");
                server.state.shutdown.notify_waiters();
                break;
            }
        }

        // Resource-exhaustion accept failures must not spin: wait with backoff
        // while still observing shutdown requests. A signal that arrives during
        // the wait is consumed here instead of after the full delay.
        if let Some(pause) = pause {
            let sigterm_fut = {
                #[cfg(unix)]
                {
                    signal.recv()
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<()>()
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(pause.delay) => {}
                _ = server.state.shutdown.notified() => {
                    info!("shutdown requested");
                    break;
                }
                _ = wait_for_ctrl_c() => {
                    info!("SIGINT received; starting graceful shutdown");
                    server.state.shutdown.notify_waiters();
                    break;
                }
                _ = wait_for_service_stop() => {
                    info!("Windows service stop requested; starting graceful shutdown");
                    server.state.shutdown.notify_waiters();
                    break;
                }
                _ = sigterm_fut => {
                    info!("SIGTERM received; starting graceful shutdown");
                    server.state.shutdown.notify_waiters();
                    break;
                }
            }
        }
    }

    // A second Ctrl+C during draining must not silently hang: exit
    // immediately so an operator can always stop the process.
    let force_exit = tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\n收到第二次 SIGINT，强制退出（可能丢失未刷盘数据）");
            std::process::exit(130);
        }
    });

    phira_mp_plus_server::supervisor_actor::begin_shutdown();
    server
        .state
        .shutting_down
        .store(true, std::sync::atomic::Ordering::Release);
    // Prevent new permit acquisition immediately. Existing pre-auth tasks check
    // `shutting_down` before publishing a Session into the authoritative map.
    server.state.pre_auth_gate.close();
    server.state.session_gate.close();

    // Clean up the OpenUDS control endpoint if this process created it (Unix
    // socket file; named pipes disappear when the handles close).
    if server.state.config.openuds.enabled {
        let endpoint = phira_mp_plus_server::openuds::socket::control_socket_path(
            &server.state.config.openuds.socket_path,
        );
        phira_mp_plus_server::openuds::socket::remove_if_ours(&endpoint);
    }

    let shutdown_timeout =
        Duration::from_secs(server.state.config.graceful_shutdown_timeout_secs.max(1));
    let shutdown_deadline = Instant::now() + shutdown_timeout;
    let remaining = || shutdown_deadline.saturating_duration_since(Instant::now());

    // Remove transports from the authoritative session map first. Their later
    // socket callbacks then find no session and cannot repeat shutdown effects.
    let sessions = {
        let mut sessions = server.state.sessions.write().await;
        std::mem::take(&mut *sessions)
            .into_values()
            .collect::<Vec<_>>()
    };
    let mut disconnect_users = std::collections::HashMap::<i32, (String, String)>::new();
    for session in &sessions {
        session.user.clear_session().await;
        if session.user.id >= 0 {
            disconnect_users
                .entry(session.user.id)
                .or_insert_with(|| (session.user.name.clone(), session.id.to_string()));
        }
        let lang = session.user.lang.clone();
        let content = phira_mp_plus_server::l10n::translate_system(
            &lang,
            "server-shutting-down",
            &fluent::FluentArgs::new(),
        );
        session
            .try_send(
                phira_mp_common::ServerCommand::Message(phira_mp_common::Message::Chat {
                    user: 0,
                    content,
                }),
                // 服务器关闭通知非房间状态事件，cutover 不适用。
                None,
            )
            .await;
        session.stream.close();
    }

    // Any shutdown stage skipped for lack of budget, plugin cleanup or
    // supervisor failure, or any dropped/pending row must make the process
    // exit non-zero (DEC-10).
    let mut shutdown = ShutdownOutcome::default();

    // Emit one canonical disconnect and one offline write per user. This avoids
    // the ordinary reconnect grace period leaving stale online rows on process exit.
    let lifecycle_budget = remaining();
    if !lifecycle_budget.is_zero() {
        let lifecycle = async {
            for (user_id, (user_name, session_id)) in disconnect_users {
                server
                    .state
                    .publish_user_disconnected(user_id, user_name.clone())
                    .await;
                if let Err(e) = server
                    .state
                    .persistence_worker
                    .enqueue(
                        phira_mp_plus_server::persistence::message::PersistenceEvent::UserDisconnect {
                            user_id,
                            user_name,
                            server_instance_id: phira_mp_plus_server::server_instance::current().to_string(),
                            session_id: session_id.clone(),
                            occurred_at: phira_mp_plus_server::db::now_ms(),
                        },
                    )
                    .await
                {
                    warn!(user = user_id, kind = %e.kind(), "UserDisconnect enqueue failed during shutdown");
                    shutdown.fail(ShutdownStage::SessionLifecycle);
                }
                if let Err(e) = server
                    .state
                    .persistence_worker
                    .enqueue(
                        phira_mp_plus_server::persistence::message::PersistenceEvent::UserOffline {
                            user_id,
                            server_instance_id: phira_mp_plus_server::server_instance::current()
                                .to_string(),
                            session_id,
                            occurred_at: phira_mp_plus_server::db::now_ms(),
                        },
                    )
                    .await
                {
                    warn!(user = user_id, kind = %e.kind(), "UserOffline enqueue failed during shutdown");
                    shutdown.fail(ShutdownStage::SessionLifecycle);
                }
            }
        };
        if tokio::time::timeout(lifecycle_budget, lifecycle)
            .await
            .is_err()
        {
            warn!("session lifecycle shutdown exceeded the shared deadline");
            shutdown.fail(ShutdownStage::SessionLifecycle);
        }
    } else {
        warn!("session lifecycle persistence skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::SessionLifecycle);
    }

    let budget = remaining();
    if !budget.is_zero() {
        if let Err(error) = server.state.plugin_manager.flush_events(budget).await {
            warn!(%error, "plugin event flush failed during shutdown");
            shutdown.fail(ShutdownStage::PluginEventFlush);
        }
    } else {
        warn!("plugin event flush skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::PluginEventFlush);
    }
    let budget = remaining();
    if !budget.is_zero() {
        if let Err(error) = server
            .state
            .plugin_manager
            .shutdown_event_dispatcher(budget)
            .await
        {
            warn!(%error, "plugin event dispatcher shutdown failed");
            shutdown.fail(ShutdownStage::PluginEventDispatcher);
        }
    } else {
        warn!("plugin event dispatcher shutdown skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::PluginEventDispatcher);
    }

    let budget = remaining();
    if !budget.is_zero() {
        match tokio::time::timeout(budget, server.state.plugin_manager.cleanup_all()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                warn!(%error, "plugin cleanup failed during shutdown");
                shutdown.fail(ShutdownStage::PluginCleanup);
            }
            Err(_) => {
                warn!("plugin cleanup exceeded the shared shutdown deadline");
                shutdown.fail(ShutdownStage::PluginCleanup);
            }
        }
    } else {
        warn!("plugin cleanup skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::PluginCleanup);
    }
    let budget = remaining();
    if !budget.is_zero() {
        match tokio::time::timeout(budget, server.state.extensions.persist()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(?err, "failed to persist extension data");
                shutdown.fail(ShutdownStage::ExtensionPersistence);
            }
            Err(_) => {
                warn!("extension persistence exceeded the shared shutdown deadline");
                shutdown.fail(ShutdownStage::ExtensionPersistence);
            }
        }
    } else {
        warn!("extension persistence skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::ExtensionPersistence);
    }

    // Flush and shutdown the high-frequency writer before the PersistenceWorker
    // so pending Touch/Judge batches are committed to PostgreSQL.
    let budget = remaining();
    if !budget.is_zero() {
        if let Err(e) = server.state.high_frequency_writer.flush(budget).await {
            warn!(%e, "high frequency writer flush failed during shutdown");
            shutdown.fail(ShutdownStage::HighFrequencyFlush);
        }
    } else {
        warn!("high frequency writer flush skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::HighFrequencyFlush);
    }
    let budget = remaining();
    if !budget.is_zero() {
        if let Err(e) = server.state.high_frequency_writer.shutdown(budget).await {
            warn!(%e, "high frequency writer shutdown failed");
            shutdown.fail(ShutdownStage::HighFrequencyShutdown);
        }
    } else {
        warn!("high frequency writer shutdown skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::HighFrequencyShutdown);
    }

    // Emit a reconciliation of what the high-frequency writer accepted,
    // committed, dropped, and left pending so operators can verify durability
    // at exit. The worker has stopped, so the sequence
    // tracker is stable and this split is exact.
    let hf_recon = server.state.high_frequency_writer.stats().reconciliation();
    if hf_recon.dropped > 0 || hf_recon.pending > 0 {
        // Accepted-but-not-committed or dropped rows are data loss regardless
        // of whether the process is restarting for an update.
        shutdown.fail(ShutdownStage::HighFrequencyDataLoss);
    }
    info!(
        hf_accepted = hf_recon.accepted,
        hf_committed = hf_recon.committed,
        hf_dropped = hf_recon.dropped,
        hf_pending = hf_recon.pending,
        hf_watermark = hf_recon.watermark,
        hf_last_accepted_sequence = hf_recon.last_accepted_sequence,
        hf_shutdown_state = server.state.high_frequency_writer.shutdown_state_name(),
        "high frequency writer shutdown reconciliation"
    );

    let budget = remaining();
    if !budget.is_zero() {
        if let Err(error) = server.state.persistence_worker.flush(budget).await {
            warn!(%error, "persistence flush failed during shutdown");
            shutdown.fail(ShutdownStage::PersistenceFlush);
        }
    } else {
        warn!("persistence flush skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::PersistenceFlush);
    }
    let budget = remaining();
    if !budget.is_zero() {
        if let Err(error) = server.state.persistence_worker.shutdown(budget).await {
            warn!(%error, "persistence shutdown failed");
            shutdown.fail(ShutdownStage::PersistenceShutdown);
        }
    } else {
        warn!("persistence shutdown skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::PersistenceShutdown);
    }

    // Record the final heartbeat on graceful shutdown so that any playtime
    // sessions left open (e.g. if the client never sent UserOffline) accrue
    // playtime only up to this instant, not up to the next startup.
    // Respect the shared remaining shutdown budget.
    let budget = remaining();
    if !budget.is_zero() {
        let instance_id = phira_mp_plus_server::server_instance::current();
        let now = phira_mp_plus_server::db::now_ms();
        let hb = server
            .state
            .db_manager
            .heartbeat_server_instance(instance_id, now);
        match tokio::time::timeout(budget, hb).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                warn!(error = %e, "failed to record final heartbeat on shutdown");
                shutdown.fail(ShutdownStage::FinalHeartbeat);
            }
            Err(_) => {
                warn!("final heartbeat timed out against shutdown budget");
                shutdown.fail(ShutdownStage::FinalHeartbeat);
            }
        }
    } else {
        warn!("final heartbeat skipped: shutdown budget exhausted");
        shutdown.fail(ShutdownStage::FinalHeartbeat);
    }

    let budget = remaining();
    let supervisor_report = phira_mp_plus_server::supervisor_actor::shutdown_all(budget).await;
    if supervisor_report.is_clean() {
        info!(
            stopped_tasks = supervisor_report.stopped,
            total_tasks = supervisor_report.total,
            "background tasks stopped"
        );
    } else {
        warn!(
            stopped_tasks = supervisor_report.stopped,
            total_tasks = supervisor_report.total,
            detail = %supervisor_report.failure_summary(),
            "background task shutdown was incomplete"
        );
        shutdown.fail(ShutdownStage::SupervisorStop);
    }

    force_exit.abort();

    // Stop the managed embedded PostgreSQL cluster after every persistence
    // stage and background task has finished. A stop failure makes the
    // shutdown non-clean (non-zero exit, no clean restart).
    if let Some(cluster) = embedded_postgres.as_mut() {
        let stop_timeout = std::time::Duration::from_secs(cluster.timeout_secs().max(1) + 20);
        match tokio::time::timeout(stop_timeout, cluster.stop()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                warn!(%error, "embedded PostgreSQL stop failed");
                shutdown.fail(ShutdownStage::EmbeddedPostgresStop);
            }
            Err(_) => {
                warn!("embedded PostgreSQL stop timed out");
                shutdown.fail(ShutdownStage::EmbeddedPostgresStop);
            }
        }
    }

    // An auto-update replaced the binary and asked for a restart: use the
    // documented non-zero code so the operator (or a custom supervisor) can
    // tell an update restart from a clean stop and start the new binary.
    // No process is spawned here; systemd/container deployments are refused
    // before the replacement happens. Sessions/persistence were drained above;
    // if the shutdown was not durable, fall through to the persistence error
    // path so a data-loss exit is never disguised as a clean update restart.
    let shutdown_ok = shutdown.is_clean();
    let shutdown_failures = shutdown.failure_summary();
    let restart_requested = phira_mp_plus_server::auto_update::restart_requested();
    let restart_safe =
        restart_requested && durable_shutdown_ok(shutdown_ok, hf_recon.dropped, hf_recon.pending);
    if restart_safe {
        info!("restarting to apply the downloaded update");
        // Drain the non-blocking log worker before the hard exit; destructors
        // do not run on `process::exit`.
        drop(_log_guard);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        std::process::exit(phira_mp_plus_server::auto_update::RESTART_EXIT_CODE);
    }
    if restart_requested {
        return Err(anyhow!(
            "update applied but shutdown was not clean (failed stages: {shutdown_failures}; \
             hf_dropped={}, hf_pending={}); refusing to report a clean restart",
            hf_recon.dropped,
            hf_recon.pending
        ));
    }

    if shutdown_ok {
        info!("server stopped gracefully");
        Ok(())
    } else {
        // Any timed-out or failed stage — including plugin cleanup and the
        // supervisor stop — returns a non-zero exit code so systemd, Docker,
        // and container orchestrators can distinguish an incomplete shutdown
        // from a clean one. The internal budget is capped below the external
        // 30s stop timeout; raising it would just move the SIGKILL boundary.
        Err(anyhow!(
            "server stopped with shutdown errors in [{shutdown_failures}] — data may not be fully durable \
             (hf accepted={} committed={} dropped={} pending={} watermark={} last_accepted_sequence={})",
            hf_recon.accepted,
            hf_recon.committed,
            hf_recon.dropped,
            hf_recon.pending,
            hf_recon.watermark,
            hf_recon.last_accepted_sequence,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownStage {
    SessionLifecycle,
    PluginEventFlush,
    PluginEventDispatcher,
    PluginCleanup,
    ExtensionPersistence,
    HighFrequencyFlush,
    HighFrequencyShutdown,
    HighFrequencyDataLoss,
    PersistenceFlush,
    PersistenceShutdown,
    FinalHeartbeat,
    SupervisorStop,
    EmbeddedPostgresStop,
}

impl ShutdownStage {
    #[cfg(test)]
    const ALL: [Self; 13] = [
        Self::SessionLifecycle,
        Self::PluginEventFlush,
        Self::PluginEventDispatcher,
        Self::PluginCleanup,
        Self::ExtensionPersistence,
        Self::HighFrequencyFlush,
        Self::HighFrequencyShutdown,
        Self::HighFrequencyDataLoss,
        Self::PersistenceFlush,
        Self::PersistenceShutdown,
        Self::FinalHeartbeat,
        Self::SupervisorStop,
        Self::EmbeddedPostgresStop,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::SessionLifecycle => "session-lifecycle",
            Self::PluginEventFlush => "plugin-event-flush",
            Self::PluginEventDispatcher => "plugin-event-dispatcher",
            Self::PluginCleanup => "plugin-cleanup",
            Self::ExtensionPersistence => "extension-persistence",
            Self::HighFrequencyFlush => "high-frequency-flush",
            Self::HighFrequencyShutdown => "high-frequency-shutdown",
            Self::HighFrequencyDataLoss => "high-frequency-data-loss",
            Self::PersistenceFlush => "persistence-flush",
            Self::PersistenceShutdown => "persistence-shutdown",
            Self::FinalHeartbeat => "final-heartbeat",
            Self::SupervisorStop => "supervisor-stop",
            Self::EmbeddedPostgresStop => "embedded-postgres-stop",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ShutdownOutcome {
    failed: Vec<ShutdownStage>,
}

impl ShutdownOutcome {
    fn fail(&mut self, stage: ShutdownStage) {
        if !self.failed.contains(&stage) {
            self.failed.push(stage);
        }
    }

    fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }

    fn failure_summary(&self) -> String {
        if self.failed.is_empty() {
            return "none".to_string();
        }
        self.failed
            .iter()
            .map(|stage| stage.label())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Wait for Ctrl+C / console interrupt.
///
/// In Windows service mode the SCM stop notification drives shutdown instead;
/// the console handler is not registered (a service has no console).
async fn wait_for_ctrl_c() {
    #[cfg(unix)]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    #[cfg(windows)]
    {
        if windows_service::is_service_mode() {
            std::future::pending::<()>().await;
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Windows Service STOP/SHUTDOWN notification; never resolves on other platforms.
async fn wait_for_service_stop() {
    #[cfg(windows)]
    {
        windows_service::wait_for_stop().await;
    }
    #[cfg(not(windows))]
    {
        std::future::pending::<()>().await;
    }
}

async fn run_benchmark_command(command: BenchmarkCommand) -> Result<()> {
    let BenchmarkCommand::Run(run) = command;
    let (params, common) = match run.mode {
        BenchmarkRunMode::Fixed {
            common,
            playing_rooms,
        } => (
            ModeParams {
                mode: BenchmarkMode::Fixed,
                max_playing_rooms: playing_rooms,
                max_cpu_pct: 0.0,
                max_ram_bytes: 0,
                duration: Some(Duration::from_secs(common.duration)),
            },
            common,
        ),
        BenchmarkRunMode::Ramp { common, cpu, ram } => (
            ModeParams {
                mode: BenchmarkMode::Ramp,
                max_playing_rooms: 0,
                max_cpu_pct: cpu,
                max_ram_bytes: ram.unwrap_or(0),
                duration: Some(Duration::from_secs(common.duration)),
            },
            common,
        ),
    };

    params
        .validate()
        .map_err(|e| anyhow!("invalid benchmark parameters: {e}"))?;
    if common.output != "json" {
        return Err(anyhow!(
            "the one-shot benchmark entry point only supports --output json"
        ));
    }
    if !common.headless && std::io::stdout().is_terminal() {
        eprintln!("benchmark: one-shot mode has no TUI; running headless. Use --headless in CI.");
    }

    // Use the built-in default configuration: the sandbox only needs a
    // configuration snapshot, and reading server_config.yml would make CI
    // results depend on the runner checkout. No server, DB or plugin is
    // started by this path.
    let mut config = PlusConfig::default();
    config.normalize()?;
    if config.database_url.trim().is_empty() {
        // `validate()` normally requires a database URL at server startup.
        // The sandbox never connects to this loopback sink; it exists only so
        // the immutable config snapshot passes validation.
        config.database_url =
            "postgres://pmp_benchmark@127.0.0.1:1/pmp_benchmark_sandbox".to_string();
    }
    config.validate()?;
    let status = Arc::new(CliStatus::new());
    let mut harness = BenchmarkHarness::from_config(config, params, status)
        .map_err(|e| anyhow!("benchmark sandbox init failed: {e}"))?;

    let report = harness.run().await;
    let json = report
        .format_json()
        .map_err(|e| anyhow!("benchmark JSON serialization failed: {e}"))?;
    println!("{json}");
    if report.errors_total > 0 {
        eprintln!(
            "benchmark completed with {} internal error(s); see benchmark.json for details",
            report.errors_total
        );
    }
    Ok(())
}

/// A clean exit requires all shutdown stages to succeed and no dropped or
/// pending high-frequency rows, independent of whether the process is
/// restarting.
fn durable_shutdown_ok(shutdown_ok: bool, dropped: u64, pending: u64) -> bool {
    shutdown_ok && dropped == 0 && pending == 0
}

enum ConfigLoad {
    Loaded,
    Missing,
}

impl ConfigLoad {
    fn report(&self, path: &str) {
        match self {
            Self::Loaded => info!(path, "configuration loaded"),
            Self::Missing => info!(path, "configuration file not found; using defaults"),
        }
    }
}

/// 启动失败时输出引导信息（常见配置问题 → 解决方案）。
fn print_startup_guidance(stage: &str, err_text: &str) {
    eprintln!("\n⚠️  启动失败（{stage}）: {err_text}");
    let msg = err_text.to_lowercase();
    if msg.contains("embedded_postgres") || msg.contains("embedded postgresql") {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  内嵌模式需要 PostgreSQL 服务端二进制（initdb/pg_ctl/createdb）：安装发行版 postgresql 服务端包并确保其在 PATH，或设置 embedded_postgres.binaries_dir；也可关闭 embedded_postgres.enabled 并配置外部 database_url"
        );
    } else if msg.contains("database_url") || msg.contains("postgres") || msg.contains("连接失败")
    {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  1. 安装 PostgreSQL：sudo apt install postgresql && sudo systemctl start postgresql"
        );
        eprintln!("  2. 设置 postgres 密码：sudo -u postgres psql -c \"ALTER USER postgres PASSWORD '你的密码';\"");
        eprintln!("  3. 建库：sudo -u postgres createdb phira_mp_plus");
        eprintln!("  4. 启动时指定连接：PM_DATABASE_URL=\"postgres://postgres:你的密码@localhost:5432/phira_mp_plus\" ./pmpd-linux-musl");
    } else if msg.contains("wal") || msg.contains("dead-letter") {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  旧版本遗留未清空的本地 WAL/dead-letter 文件；先用旧版本清空（pmp wal inspect pending=0）并优雅停机后再升级，或确认可丢弃后传 --ignore-legacy-wal（文件不会被删除）"
        );
    } else if msg.contains("config") || stage == "配置验证" {
        eprintln!("  ─ 解决方案 ─");
        eprintln!("  检查配置文件字段（参考 docs/deployment.md）；可用 --config 指定，或 PM_DATABASE_URL 环境变量覆盖 database_url");
    } else if msg.contains("permission") || msg.contains("denied") || msg.contains("拒绝") {
        eprintln!("  ─ 解决方案 ─");
        eprintln!("  检查运行用户对 data/ 和插件目录的写权限");
    } else {
        eprintln!("  ─ 排查 ─");
        eprintln!("  参考 docs/deployment.md 与 docs/operations.md；或查看 log/ 目录日志");
    }
    eprintln!();
}

fn load_config(path: &str) -> Result<(PlusConfig, ConfigLoad)> {
    if !Path::new(path).exists() {
        // 首次启动 —— 生成完整配置文件，只激活最小必要项，其余全部注释。
        // 写入失败（只读目录、父路径是文件、磁盘满等）必须启动失败：
        // 静默降级会让运维以为配置已生效，而 `config reload` 永远读不到它。
        let generated = generate_default_config(path).inspect_err(|e| {
            print_startup_guidance("生成默认配置", &e.to_string());
        })?;
        println!("{}", generated);
        return Ok((PlusConfig::default(), ConfigLoad::Missing));
    }

    let config = PlusConfig::from_yaml(path)?;
    Ok((config, ConfigLoad::Loaded))
}

/// 生成完整配置文件，最小化激活、其余注释，方便运维按需开启。
///
/// Returns an error (instead of silently continuing) when the parent directory
/// cannot be created, the file cannot be written, or the bytes that landed on
/// disk cannot be read back and parsed by `config reload`.
fn generate_default_config(path: &str) -> Result<String> {
    let content = r##"# Phira-mp+ 配置文件
# 首次启动自动生成。只激活了最小必要配置，其余选项全部注释并按需开启。
# 修改后重启或 CLI 执行 config reload 使变更生效。

# ---- 网络 ----

# 游戏 TCP 监听端口
port: 12346

# HTTP/SSE/WebSocket 端口
http_port: 12347

# HTTP 监听地址（默认 127.0.0.1，仅本机）
# http_bind_address: "127.0.0.1"

# 可信转发兼容端口（X-Forwarded-For，设 0 禁用）
# trusted_forwarded_http_port: 12344

# PROXY protocol v1/v2 来源 CIDR 白名单
# proxy_allow_cidr: "10.0.0.0/8"

# 认证完成前与在线会话容量
# max_sessions: 4096
# max_pending_auth: 256

# SIGTERM/Ctrl+C 后的总关闭时限（秒）
# graceful_shutdown_timeout_secs: 20

# ---- 认证 / Phira API ----

# Phira API 端点（必须正确配置）
phira_api_endpoint: "https://phira.5wyxi.com"

# 游戏内管理员 Phira ID
# admin_phira_ids: []

# ---- 数据库 ----

# PostgreSQL 连接（留空 = 尝试本地默认连接）
# database_url: "postgres://postgres:postgres@localhost:5432/phira_mp_plus"

# ---- 插件 ----

# WASM 插件目录
plugins_dir: plugins

# 扩展数据持久化文件
# extensions_file: "data/extensions.json"

# ---- 房间 ----

# 最大房间数（不设则无限制）
# max_rooms: 100

# 每房间最大玩家数
# max_users_per_room: 100

# 每房间聊天历史缓存条数（新人加入时回放；0 = 不缓存）
# chat_history_limit: 50

# 准备倒计时（秒）。发起游戏后未在此时长内准备的玩家自动弃权
# ready_countdown_secs: 60

# ---- 功能开关 ----

# 启用聊天
chat_enabled: true

# 已弃用：管理控制台已拆分到独立的 `pmp` 客户端（经 OpenUDS 连接）。
# 该键保留用于兼容旧配置，不再启动进程内控制台。
cli_enabled: true

# 日志保留天数（0 = 不清理），默认 7 天。
# log_retention_days: 7

# 是否允许玩家建房（false 时只有管理员可通过 CLI 创建房间）
# room_creation_enabled: true

# ---- 自动更新 ----

# 自动更新默认关闭，需显式开启。开启后启动时与每隔 check_interval_secs 检查
# GitHub 最新 Release；检测到新版本且无在线玩家超过 min_idle_minutes 时，
# 自动下载匹配平台的资产、替换自身可执行文件并尝试重启。
# 也可通过 CLI `update auto on|off` 运行时开关。
# auto_update:
#   enabled: false
#   check_interval_secs: 3600
#   min_idle_minutes: 10
#   github_repo: "HyperSynapseNetwork/Phira-mp-plus"

# ---- 限速 ----

# 连接速率限制（每窗口）
# connection_rate_limit: 30
# connection_rate_window: 10

# ---- 空闲 / 断线 ----

# 断线重连宽限时间（秒）
# idle:
#   dangle_grace_secs: 10
#   heartbeat_timeout_secs: 30

# ---- WASM 运行时 ----

# wasm_runtime:
#   max_memory_mb: 64
#   call_timeout_ms: 2000
#   init_timeout_ms: 10000

# ---- 定制 ----

# server_name: "My Phira Server"

"##;
    let target = Path::new(path);
    if let Some(parent) = target.parent() {
        // `Path::new("server_config.yml").parent()` is `Some("")`; creating ""
        // fails with ENOENT, so only create a real parent directory.
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                anyhow!(
                    "无法创建配置目录 {}: {e}（请检查路径是否存在，以及运行用户对该目录的写权限）",
                    parent.display()
                )
            })?;
        }
    }
    std::fs::write(target, content).map_err(|e| {
        anyhow!(
            "无法写入配置文件 {}: {e}（请检查父目录是否存在、运行用户是否有写权限，或用 --config 指定可写路径）",
            target.display()
        )
    })?;
    // Fail closed: the file `config reload` reads back must be parseable. A
    // partial/failed write would otherwise only surface on the next reload.
    let written = std::fs::read_to_string(target).map_err(|e| {
        anyhow!(
            "配置文件写入后无法读回 {}: {e}（请检查文件权限）",
            target.display()
        )
    })?;
    if written != content {
        return Err(anyhow!(
            "配置文件写入内容不完整 {}（磁盘写入被截断，请检查磁盘空间与文件系统）",
            target.display()
        ));
    }
    PlusConfig::from_yaml(path).map_err(|e| {
        anyhow!(
            "生成的配置文件无法被 config reload 解析 {}: {e}（请检查目录权限或磁盘状态）",
            target.display()
        )
    })?;
    Ok(content.to_string())
}

#[cfg(test)]
mod benchmark_headless_tests {
    use super::{Args, BenchmarkCommand, BenchmarkRunMode, Command};
    use clap::Parser;

    #[test]
    fn parses_the_ci_headless_benchmark_invocation() {
        let parsed = Args::try_parse_from([
            "pmpd",
            "benchmark",
            "run",
            "ramp",
            "--cpu",
            "80",
            "--ram",
            "4g",
            "--duration",
            "60",
            "--output",
            "json",
            "--headless",
        ])
        .expect("CI benchmark invocation must parse");

        let Some(Command::Benchmark { command }) = parsed.command else {
            panic!("benchmark subcommand missing");
        };
        let BenchmarkCommand::Run(run) = command;
        match run.mode {
            BenchmarkRunMode::Ramp { common, cpu, ram } => {
                assert_eq!(common.duration, 60);
                assert_eq!(common.output, "json");
                assert!(common.headless);
                assert_eq!(cpu, 80.0);
                assert_eq!(ram, Some(4 * 1024 * 1024 * 1024));
            }
            other => panic!("expected ramp mode, got {other:?}"),
        }
    }

    #[test]
    fn rejects_non_json_output_for_the_one_shot_entry_point() {
        assert!(Args::try_parse_from([
            "pmpd",
            "benchmark",
            "run",
            "fixed",
            "--playing-rooms",
            "2",
            "--output",
            "text",
        ])
        .is_err());
    }
}

#[cfg(test)]
mod durability_tests {
    use super::{durable_shutdown_ok, ShutdownOutcome, ShutdownStage};

    #[test]
    fn dropped_or_pending_rows_block_a_clean_exit() {
        assert!(durable_shutdown_ok(true, 0, 0));
        assert!(!durable_shutdown_ok(false, 0, 0));
        assert!(!durable_shutdown_ok(true, 1, 0));
        assert!(!durable_shutdown_ok(true, 0, 1));
    }

    #[test]
    fn any_shutdown_stage_failure_makes_the_exit_non_zero() {
        let clean = ShutdownOutcome::default();
        assert!(clean.is_clean());
        assert_eq!(clean.failure_summary(), "none");

        for stage in ShutdownStage::ALL {
            let mut outcome = ShutdownOutcome::default();
            outcome.fail(stage);
            assert!(
                !outcome.is_clean(),
                "{stage:?} must make the shutdown result non-zero"
            );
            assert!(
                !durable_shutdown_ok(outcome.is_clean(), 0, 0),
                "{stage:?} must not produce a clean restart"
            );
            assert!(
                outcome.failure_summary().contains(stage.label()),
                "{stage:?} must be visible in the failure summary"
            );
        }
    }
}

#[cfg(test)]
mod config_generation_tests {
    use super::generate_default_config;
    use phira_mp_plus_server::server::PlusConfig;
    use std::path::{Path, PathBuf};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pmp-config-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn generated_config_is_written_readable_and_reloadable() {
        let dir = temp_dir("ok");
        let path = dir.join("nested").join("server_config.yml");
        let path_str = path.to_string_lossy().to_string();

        let content = generate_default_config(&path_str).expect("generation must succeed");
        assert!(path.is_file(), "config file must exist on disk");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            content,
            "the file `config reload` reads must equal what startup generated"
        );

        // `config reload` parses the same path; parsing must not fail.
        let parsed = PlusConfig::from_yaml(&path_str).expect("generated YAML must parse");
        assert!(parsed.monitors.is_empty());
        assert_eq!(parsed.port, 12346);
        assert_eq!(parsed.plugins_dir, "plugins");
    }

    #[test]
    fn unwritable_target_path_fails_closed_with_path_and_permission_hint() {
        // A directory at the target path makes `fs::write` fail deterministically
        // (EISDIR) even when the test runs as root; chmod-based read-only dirs do
        // not stop root.
        let dir = temp_dir("isdir");
        let path = dir.join("server_config.yml");
        std::fs::create_dir(&path).expect("create conflicting directory");
        let path_str = path.to_string_lossy().to_string();

        let err = generate_default_config(&path_str).expect_err("write into a directory must fail");
        let msg = err.to_string();
        assert!(msg.contains(&path_str), "error must name the path: {msg}");
        assert!(
            msg.contains("写权限"),
            "error must hint at permissions: {msg}"
        );
    }

    #[test]
    fn parent_directory_that_is_a_file_fails_closed() {
        // create_dir_all(parent) fails with ENOTDIR regardless of uid.
        let dir = temp_dir("parent-file");
        let parent = dir.join("not-a-dir");
        std::fs::write(&parent, b"occupied").expect("create parent file");
        let path = parent.join("server_config.yml");
        let parent_str = parent.to_string_lossy().to_string();

        let err = generate_default_config(&path.to_string_lossy())
            .expect_err("parent file must fail create_dir_all");
        let msg = err.to_string();
        assert!(
            msg.contains(&parent_str),
            "error must name the parent path: {msg}"
        );
        assert!(
            msg.contains("权限"),
            "error must hint at permissions: {msg}"
        );
        assert!(!Path::new(&path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_parent_directory_fails_closed_for_non_root() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses mode bits; the EISDIR/ENOTDIR tests above still cover
        // the error path there. On the CI runner (non-root) this exercises the
        // real "unwritable parent directory" case.
        // SAFETY: `geteuid` takes no arguments and does not touch process memory.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping read-only-directory assertion: running as root");
            return;
        }

        let dir = temp_dir("readonly");
        let readonly = dir.join("readonly");
        std::fs::create_dir(&readonly).expect("create parent");
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500))
            .expect("chmod parent");
        let path = readonly.join("server_config.yml");
        let path_str = path.to_string_lossy().to_string();

        let result = generate_default_config(&path_str);
        // Restore so the temp tree can be cleaned up.
        let _ = std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700));

        let err = result.expect_err("read-only parent must fail config generation");
        let msg = err.to_string();
        assert!(msg.contains(&path_str), "error must name the path: {msg}");
        assert!(
            msg.contains("写权限"),
            "error must hint at permissions: {msg}"
        );
    }

    #[test]
    fn bare_filename_does_not_require_a_parent_directory() {
        // `Path::new("server_config.yml").parent()` is Some(""); generation must
        // not try to create "" (the old code silently ignored that failure).
        let dir = temp_dir("bare");
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&dir).expect("chdir temp");
        let result = generate_default_config("server_config.yml");
        std::env::set_current_dir(&previous).expect("restore cwd");

        let content = result.expect("bare filename must be generated");
        assert!(!content.is_empty());
        assert!(dir.join("server_config.yml").is_file());
    }
}
