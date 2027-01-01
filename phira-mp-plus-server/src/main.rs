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
use serde_json::Value;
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
    long_about = "Phira multiplayer server with WASM plugins, OpenUDS local control, and extension APIs."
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

    #[arg(
        long = "check-config",
        help = "Validate the configuration offline, print a redacted effective summary and warnings, then exit (0 = valid, 1 = invalid)"
    )]
    check_config: bool,

    #[arg(
        long = "init-config",
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "",
        help = "Print (or write to PATH) a configuration template that passes --check-config; defaults to the recommended embedded PostgreSQL template (add --external for external PostgreSQL)"
    )]
    init_config: Option<String>,

    #[arg(
        long = "embedded",
        requires = "init_config",
        conflicts_with = "external",
        help = "With --init-config, generate the embedded PostgreSQL template (the default; kept for compatibility)"
    )]
    embedded: bool,

    #[arg(
        long = "external",
        requires = "init_config",
        conflicts_with = "embedded",
        help = "With --init-config, generate the external PostgreSQL template (optional; large or managed database deployments)"
    )]
    external: bool,

    #[arg(
        long = "force",
        requires = "init_config",
        help = "With --init-config PATH, overwrite an existing configuration file"
    )]
    force: bool,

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

    if args.check_config && args.init_config.is_some() {
        eprintln!("error: --check-config and --init-config cannot be used together");
        exit_with_code(2);
    }
    if args.check_config {
        run_check_config(&args);
    }
    if let Some(path) = args.init_config.as_deref() {
        run_init_config(&args, path);
    }

    let (mut base_config, config_load) = load_config(&args.config)?;
    if matches!(&config_load, ConfigLoad::Generated) {
        print_generated_config_guidance(&args.config);
        return Err(anyhow!(
            "configuration template generated at {}; edit it and start again",
            args.config
        ));
    }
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

    // Initialize logging before validation so configuration warnings emitted by
    // validate()/configuration_warnings() are not dropped (no subscriber yet).
    let _log_guard = phira_mp_plus_server::logging::init(&args.log_file)?;
    config_load.report(&args.config);
    for warning in config.configuration_warnings() {
        warn!(warning = %warning, "configuration warning");
    }
    if let Err(e) = config.validate() {
        print_startup_guidance("配置验证", &e.to_string());
        return Err(e.into());
    }
    info!(
        database_mode = if config.uses_embedded_postgres() {
            "embedded"
        } else {
            "external"
        },
        port = config.port,
        http_port = config.http_port,
        http_bind_address = %config.http_bind_address,
        openuds_enabled = config.openuds.enabled,
        plugins_dir = %config.plugins_dir,
        max_rooms = ?config.max_rooms,
        admin_ids = config.admin_phira_ids.len(),
        profile = ?config.profile,
        auto_update_enabled = config.auto_update.enabled,
        "effective configuration"
    );

    // Optional managed local PostgreSQL cluster ("embedded" mode). It must be
    // ready before PlusServer::new connects to PostgreSQL; the handle stops the
    // cluster after the graceful shutdown (or on an early startup error via
    // Drop). External database_url mode leaves this as None.
    let mut embedded_postgres = if config.uses_embedded_postgres() {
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
        let content = phira_mp_plus_server::message_display::system_message(&lang, &content);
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
    Generated,
}

impl ConfigLoad {
    fn report(&self, path: &str) {
        if matches!(self, Self::Loaded) {
            info!(path, "configuration loaded");
        }
    }
}

/// Flush stdio and exit with an explicit status. Used by the offline
/// `--check-config` / `--init-config` entry points, which must not start the
/// server or touch runtime state.
fn exit_with_code(code: i32) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

/// 启动失败时输出引导信息（常见配置问题 → 解决方案）。
fn print_startup_guidance(stage: &str, err_text: &str) {
    eprintln!("\n⚠️  启动失败（{stage}）: {err_text}");
    let msg = err_text.to_lowercase();
    if msg.contains("embedded_postgres") || msg.contains("embedded postgresql") {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  内嵌模式（默认）需要以非 root 用户运行，并准备 PostgreSQL 服务端二进制（initdb/pg_ctl/createdb）：安装发行版 postgresql 服务端包并确保其在 PATH，或设置 embedded_postgres.binaries_dir；也可配置外部 database_url（外部 URL 优先于内嵌默认）"
        );
        eprintln!(
            "  默认模板：`pmpd --init-config <path>`；外部 PostgreSQL 模板：`pmpd --init-config <path> --external`；离线校验：`pmpd --check-config --config <path>`"
        );
    } else if msg.contains("database_url") || msg.contains("postgres") || msg.contains("连接失败")
    {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  1. 外部 PostgreSQL（可选/大服方案）：sudo apt install postgresql && sudo systemctl start postgresql"
        );
        eprintln!("  2. 设置 postgres 密码：sudo -u postgres psql -c \"ALTER USER postgres PASSWORD '你的密码';\"");
        eprintln!("  3. 建库：sudo -u postgres createdb phira_mp_plus");
        eprintln!("  4. 启动时指定连接：PM_DATABASE_URL=\"postgres://postgres:你的密码@localhost:5432/phira_mp_plus\" ./pmpd-linux-musl（外部 URL 优先于内嵌默认）");
        eprintln!(
            "  5. 或使用默认内嵌 PostgreSQL（推荐；需非 root 与系统 PostgreSQL 服务端二进制）：`pmpd --init-config <path>` 生成默认模板"
        );
        eprintln!(
            "  6. 先离线校验：`pmpd --check-config --config <path>`（缺 DB 时会给出明确提示）"
        );
    } else if msg.contains("wal") || msg.contains("dead-letter") {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  旧版本遗留未清空的本地 WAL/dead-letter 文件；先用旧版本清空（pmp wal inspect pending=0）并优雅停机后再升级，或确认可丢弃后传 --ignore-legacy-wal（文件不会被删除）"
        );
    } else if msg.contains("config") || stage == "配置验证" {
        eprintln!("  ─ 解决方案 ─");
        eprintln!(
            "  先离线校验：`pmpd --check-config --config <path>`；生成默认内嵌模板：`pmpd --init-config <path>`（外部 PostgreSQL 模板加 `--external`）"
        );
        eprintln!(
            "  检查配置文件字段（参考 docs/reference/config.md）；可用 --config 指定，或 PM_DATABASE_URL 环境变量覆盖 database_url"
        );
    } else if msg.contains("permission") || msg.contains("denied") || msg.contains("拒绝") {
        eprintln!("  ─ 解决方案 ─");
        eprintln!("  检查运行用户对 data/ 和插件目录的写权限");
    } else {
        eprintln!("  ─ 排查 ─");
        eprintln!("  参考 docs/deployment.md；或查看 log/ 目录日志");
    }
    eprintln!();
}

/// 首次启动已生成模板：明确下一步并退出，不假装服务已启动。
fn print_generated_config_guidance(path: &str) {
    eprintln!("\n已生成配置模板（默认内嵌 PostgreSQL）: {path}");
    eprintln!("下一步（二选一）:");
    eprintln!(
        "  A) 默认内嵌 PostgreSQL（推荐）：确保以非 root 用户运行且已安装 PostgreSQL 服务端二进制（initdb/pg_ctl/createdb；找不到时设置 embedded_postgres.binaries_dir），然后运行 `pmpd --check-config --config {path}` 与 `pmpd --config {path}`"
    );
    eprintln!(
        "  B) 外部 PostgreSQL（可选/大服方案）：运行 `pmpd --init-config {path} --external --force`，再把 database_url 占位符替换为真实连接串（或设置 PM_DATABASE_URL）"
    );
    eprintln!();
}

fn load_config(path: &str) -> Result<(PlusConfig, ConfigLoad)> {
    if !Path::new(path).exists() {
        // 首次启动：生成可通过 --check-config 的默认内嵌 PostgreSQL 模板，
        // 由调用方给出下一步并退出，避免带着未校验/未配置的数据库继续启动。
        generate_default_config(path).inspect_err(|e| {
            print_startup_guidance("生成默认配置", &e.to_string());
        })?;
        return Ok((PlusConfig::default(), ConfigLoad::Generated));
    }

    let config = PlusConfig::from_yaml(path)?;
    Ok((config, ConfigLoad::Loaded))
}

// ── 离线校验与模板生成 ─────────────────────────────────────────────

/// `--check-config` 生效摘要中展示的键（按 tier 排序）。只展示必要的与
/// 非默认/显式配置项；不输出任何凭据。`tier` 为 `necessary`/`main`/`side`。
const CONFIG_SUMMARY_ROWS: &[(&str, &str)] = &[
    ("database_url", "necessary"),
    ("embedded_postgres.enabled", "necessary"),
    ("port", "necessary"),
    ("http_port", "necessary"),
    ("http_bind_address", "necessary"),
    ("phira_api_endpoint", "necessary"),
    ("openuds.enabled", "main"),
    ("admin_phira_ids", "main"),
    ("server_name", "main"),
    ("monitors", "main"),
    ("max_rooms", "main"),
    ("max_users_per_room", "main"),
    ("room_creation_enabled", "main"),
    ("chat_enabled", "main"),
    ("chat_history_limit", "main"),
    ("ready_countdown_secs", "main"),
    ("playing_timeout_offset_secs", "main"),
    ("log_retention_days", "main"),
    ("welcome.humanize", "main"),
    ("auto_update.enabled", "main"),
    ("plugins_dir", "main"),
    ("profile", "side"),
    ("max_sessions", "side"),
    ("max_pending_auth", "side"),
    ("graceful_shutdown_timeout_secs", "side"),
    ("compatibility.official_phira_client", "side"),
    ("proxy_allow_cidr", "side"),
    ("cors_allow_origins", "side"),
    ("trusted_forwarded_http_port", "side"),
    ("cli_enabled", "side"),
];

fn lookup_json_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

/// 原始 YAML 是否显式写了该键（嵌套路径按点分隔）。用于来源标注。
fn yaml_path_present(raw: Option<&Value>, path: &str) -> bool {
    raw.is_some_and(|value| lookup_json_path(value, path).is_some())
}

fn database_url_env_label() -> Option<&'static str> {
    if std::env::var("PM_DATABASE_URL")
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Some("[env:PM_DATABASE_URL]");
    }
    if std::env::var("PM_DATABASE_URL_FILE")
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Some("[env:PM_DATABASE_URL_FILE]");
    }
    None
}

fn cli_source_for(args: &Args, path: &str) -> Option<&'static str> {
    match path {
        "port" if args.port.is_some() => Some("[cli:--port]"),
        "http_port" if args.http_port.is_some() => Some("[cli:--http-port]"),
        "trusted_forwarded_http_port" if args.trusted_forwarded_http_port.is_some() => {
            Some("[cli:--forwarded-http-port]")
        }
        "plugins_dir" if args.plugins_dir.is_some() => Some("[cli:--plugins-dir]"),
        "extensions_file" if args.extensions_file.is_some() => Some("[cli:--ext-file]"),
        "monitors" if !args.monitors.is_empty() => Some("[cli:--monitor]"),
        _ => None,
    }
}

fn config_value_source(
    args: &Args,
    path: &str,
    raw: Option<&Value>,
    database_url_env: Option<&'static str>,
) -> &'static str {
    if path == "database_url" {
        if let Some(label) = database_url_env {
            return label;
        }
        return if yaml_path_present(raw, path) {
            "[yaml]"
        } else {
            "[default]"
        };
    }
    if let Some(label) = cli_source_for(args, path) {
        return label;
    }
    if yaml_path_present(raw, path) {
        "[yaml]"
    } else {
        "[default]"
    }
}

/// 脱敏数据库连接串：只保留 scheme 与 `@` 之后的部分。
fn redact_database_url(url: &str) -> String {
    if url.is_empty() {
        return "(empty)".to_string();
    }
    match (url.find("://"), url.rfind('@')) {
        (Some(scheme_end), Some(at)) if at > scheme_end + 3 => {
            format!("{}***{}", &url[..scheme_end + 3], &url[at..])
        }
        _ => url.to_string(),
    }
}

fn display_config_value(path: &str, value: &Value) -> String {
    let mut text = if path == "database_url" {
        redact_database_url(value.as_str().unwrap_or(""))
    } else if let Some(text) = value.as_str() {
        text.to_string()
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| "<unprintable>".to_string())
    };
    const MAX_LEN: usize = 120;
    if text.chars().count() > MAX_LEN {
        text = text.chars().take(MAX_LEN).collect::<String>() + "…";
    }
    text
}

/// 收集 YAML 中 `PlusConfig` 未定义的键（仅警告，不失败）。动态映射
/// （`welcome.messages`、`table_retention`）不做递归检查。
fn collect_unknown_keys(raw: &Value) -> Vec<String> {
    let default = serde_json::to_value(PlusConfig::default()).unwrap_or(Value::Null);
    let mut unknown = Vec::new();
    collect_unknown_keys_at(raw, &default, "", &mut unknown);
    unknown.sort();
    unknown
}

fn collect_unknown_keys_at(raw: &Value, default: &Value, prefix: &str, unknown: &mut Vec<String>) {
    let (Some(raw_map), Some(default_map)) = (raw.as_object(), default.as_object()) else {
        return;
    };
    for (key, value) in raw_map {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let Some(default_value) = default_map.get(key) else {
            unknown.push(path);
            continue;
        };
        if path == "welcome.messages" || path == "table_retention" {
            continue;
        }
        if value.is_object() && default_value.is_object() {
            collect_unknown_keys_at(value, default_value, &path, unknown);
        }
    }
}

fn print_config_report(config: &PlusConfig, args: &Args, raw: Option<&Value>, warnings: &[String]) {
    let current = serde_json::to_value(config).unwrap_or(Value::Null);
    let default = serde_json::to_value(PlusConfig::default()).unwrap_or(Value::Null);
    let database_url_env = database_url_env_label();

    println!("Configuration: {}", args.config);
    println!("Effective configuration (redacted):");
    for tier in ["necessary", "main", "side"] {
        let label = match tier {
            "necessary" => "necessary (required / confirm before deployment)",
            "main" => "main (common)",
            _ => "side (advanced; only non-default values shown)",
        };
        let mut printed = 0usize;
        let mut section = String::new();
        if tier == "necessary" {
            let mode = if config.uses_embedded_postgres() {
                "embedded"
            } else if !config.database_url.trim().is_empty() {
                "external"
            } else {
                "none"
            };
            printed += 1;
            section.push_str(&format!("  database_mode = {mode}  [effective]\n"));
        }
        for (path, row_tier) in CONFIG_SUMMARY_ROWS {
            if *row_tier != tier {
                continue;
            }
            let value = lookup_json_path(&current, path)
                .cloned()
                .unwrap_or(Value::Null);
            let default_value = lookup_json_path(&default, path)
                .cloned()
                .unwrap_or(Value::Null);
            let source = config_value_source(args, path, raw, database_url_env);
            let include = tier == "necessary" || source != "[default]" || value != default_value;
            if !include {
                continue;
            }
            printed += 1;
            section.push_str(&format!(
                "  {path} = {}  {source}\n",
                display_config_value(path, &value)
            ));
        }
        println!("  [{label}]");
        if printed == 0 {
            println!("    (all defaults)");
        } else {
            print!("{section}");
        }
    }
    if warnings.is_empty() {
        println!("Warnings: none");
    } else {
        println!("Warnings ({}):", warnings.len());
        for warning in warnings {
            println!("  - {warning}");
        }
    }
}

/// `pmpd --check-config`：离线校验（不启动服务、不连 DB、不写文件）。
fn run_check_config(args: &Args) -> ! {
    let config_path = args.config.as_str();
    if !Path::new(config_path).exists() {
        eprintln!("error: configuration file not found: {config_path}");
        eprintln!("hint: generate one with `pmpd --init-config {config_path}` (default embedded PostgreSQL) or `pmpd --init-config {config_path} --external` for external PostgreSQL");
        exit_with_code(1);
    }
    let raw_text = match std::fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("error: cannot read configuration file {config_path}: {error}");
            exit_with_code(1);
        }
    };
    let raw: Option<Value> = serde_yaml::from_str(&raw_text).ok();
    let mut config = match PlusConfig::from_yaml(config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: {error}");
            exit_with_code(1);
        }
    };
    config.config_path = config_path.to_string();
    config = config.merge_cli(PlusConfigCli {
        port: args.port,
        http_port: args.http_port,
        trusted_forwarded_http_port: args.trusted_forwarded_http_port,
        monitors: args.monitors.clone(),
        plugins_dir: args.plugins_dir.clone(),
        extensions_file: args.extensions_file.clone(),
        disable_cli: true,
    });
    config.ignore_legacy_wal = args.ignore_legacy_wal;
    if let Err(error) = config.normalize() {
        eprintln!("error: {error}");
        exit_with_code(1);
    }

    let mut warnings = Vec::new();
    if let Some(raw) = raw.as_ref() {
        for key in collect_unknown_keys(raw) {
            warnings.push(format!(
                "unknown configuration key '{key}' (ignored; check spelling or remove)"
            ));
        }
    }
    warnings.extend(config.configuration_warnings());
    let validation = config.validate();
    print_config_report(&config, args, raw.as_ref(), &warnings);
    if let Err(error) = validation {
        println!("error: {error}");
        exit_with_code(1);
    }
    exit_with_code(0);
}

/// `pmpd --init-config [PATH] [--embedded]`：输出或写入可校验的模板。
fn run_init_config(args: &Args, path: &str) -> ! {
    let embedded = args.embedded || !args.external;
    let content = render_config_template(embedded);
    if path.is_empty() {
        print!("{content}");
        exit_with_code(0);
    }
    if let Err(error) = write_config_template(path, &content, args.force) {
        eprintln!("error: {error}");
        exit_with_code(1);
    }
    println!("已生成配置模板: {path}");
    if embedded {
        println!(
            "内嵌 PostgreSQL 模式（默认推荐）：请以非 root 用户运行，并确保系统已安装 PostgreSQL 服务端二进制（initdb/pg_ctl/createdb）。"
        );
        println!(
            "如需外部 PostgreSQL：`pmpd --init-config {path} --external --force`，或设置 database_url（外部 URL 优先于内嵌默认）。"
        );
    } else {
        println!(
            "外部 PostgreSQL 模式：请将 database_url 中的 CHANGE_ME 占位符替换为真实连接串（或设置 PM_DATABASE_URL）。"
        );
        println!("外部 URL 优先于内嵌默认；模板已显式设置 embedded_postgres.enabled: false。");
    }
    println!("校验: pmpd --check-config --config {path}");
    println!("启动: pmpd --config {path}");
    exit_with_code(0);
}

const CONFIG_TEMPLATE_HEAD: &str = r##"# Phira-mp+ 配置文件
# 由 `pmpd --init-config` 或首次启动生成。只激活必要配置，其余按需取消注释。
# 修改后重启，或在控制台执行 config reload；修改前可运行 `pmpd --check-config --config <file>`。
#
# 配置分层：
#   1. 必要配置（necessary）：数据库（默认内嵌 PostgreSQL；外部 URL 优先）、监听端口/地址、Phira API
#   2. 常用配置（main）：房间/游玩、管理/欢迎语、限流、日志、OpenUDS、自动更新
#   3. 高级配置（side）：默认无需修改；调优/兼容/保留策略/诊断
# 未知字段会被忽略；`--check-config` 会列出未知键与警告。

# ═══ 1. 必要配置（necessary）═══

# 游戏 TCP 监听端口
port: 12346

# HTTP/SSE/WebSocket 端口
http_port: 12347

# HTTP 监听地址（默认 127.0.0.1；对外暴露请前置反向代理）
# http_bind_address: "127.0.0.1"

# Phira API 端点
phira_api_endpoint: "https://phira.5wyxi.com"

"##;

const CONFIG_TEMPLATE_EXTERNAL_DB: &str = r##"# 数据库：外部 PostgreSQL（可选；适用于大服、托管数据库或已有 PostgreSQL 实例）
# 设置 database_url（或 PM_DATABASE_URL / PM_DATABASE_URL_FILE）后，外部 PostgreSQL 优先于内嵌默认；
# 把占位符替换为真实连接串。模板显式设置 embedded_postgres.enabled: false。
database_url: "postgres://pmp:CHANGE_ME@127.0.0.1:5432/phira_mp_plus"
embedded_postgres:
  enabled: false

"##;

const CONFIG_TEMPLATE_EMBEDDED_DB: &str = r##"# 数据库：内嵌 PostgreSQL 子进程（默认与推荐；由 `pmpd --init-config` 生成）
# 需要以非 root 用户运行，并确保系统已安装 PostgreSQL 服务端二进制（initdb/pg_ctl/createdb）；
# 仅监听 127.0.0.1，Unix 数据目录权限 0700，首次启动自动 initdb 并创建应用数据库，停机时优雅停止。
# 外部 PostgreSQL（可选/大服方案）：设置 database_url（或 PM_DATABASE_URL）即优先使用外部数据库；
# 也可用 `pmpd --init-config <path> --external` 生成外部模板。
database_url: ""
embedded_postgres:
  enabled: true
  data_dir: data/postgres
  port: 54329
  user: pmp
  database: pmp
  # binaries_dir: /usr/lib/postgresql/16/bin
  timeout_secs: 30

"##;

const CONFIG_TEMPLATE_TAIL: &str = r##"# ═══ 2. 常用配置（main）═══

# 游戏内管理员 Phira ID（留空时游戏内 `_` 管理命令不可用；也可用 admin-id 动态维护）
# admin_phira_ids: []

# 服务器展示名称（欢迎语等）
# server_name: "My Phira Server"

# WASM 插件目录
plugins_dir: plugins

# 扩展数据持久化文件
# extensions_file: "data/extensions.json"

# 最大房间数（不设则无限制；生产环境建议设置有限值）
# max_rooms: 100

# 每房间最大玩家数（默认 100）
# max_users_per_room: 100

# 每房间聊天历史缓存条数（新人加入时回放；0 = 不缓存）
# chat_history_limit: 50

# 准备倒计时（秒）。发起游戏后未在此时间内准备的玩家自动弃权
# ready_countdown_secs: 60

# 对局超时偏移量（秒）。谱面时长 + 偏移 = 最大对局时间；0 = 不启用
# playing_timeout_offset_secs: 60

# 功能开关
chat_enabled: true
# room_creation_enabled: true

# 日志保留天数（0 = 不清理，默认 7 天；完成日归档为 tar.gz）
# log_retention_days: 7

# 连接限速（每窗口允许的连接次数）
# connection_rate_limit: 30
# connection_rate_window: 10

# 欢迎语（单文件配置；缺省使用内置三语）。messages 为 lang → 模板列表；
# 占位符见 `welcome-config` 命令（[user_name]、[server_name]、[player-count]、
# [active_rooms]、[time]、[greeting]、[random] 等）。
# 人文化（humanize，默认 true）：该语言未配置 messages（回落内置）时内置默认欢迎语自动加
# [greeting]（按本地时段）与末尾 [random]（随机一句）；该语言自定义 messages 不自动加句，
# 但可显式使用 [greeting]/[random]；humanize=false 恢复旧输出。
# welcome:
#   messages:
#     zh-CN: ["欢迎 [user_name] 来到本服！当前在线 [player-count] 人。", "活跃房间：[active_rooms]"]
#     en-US: ["Welcome [user_name]! [player-count] online.", "Active rooms: [active_rooms]"]
#   show_time: true
#   time_format: "%Y-%m-%d %H:%M"
#   humanize: true
#   random_messages:
#     zh-CN: ["今天也要开心地打歌哦～"]
#     en-US: ["Have a lovely chart today~"]

# 自动更新默认关闭。开启后检查 GitHub Release，下载校验并替换可执行文件；
# 替换后进程以退出码 10 退出，不会自行拉起新进程（需由操作者或外部 supervisor 重启）；
# 容器、systemd 托管与只读目录会直接拒绝自替换。也可用 `update auto on|off` 运行时开关。
# auto_update:
#   enabled: false
#   check_interval_secs: 3600
#   min_idle_minutes: 10
#   github_repo: "HyperSynapseNetwork/Phira-mp-plus"

# ═══ 3. 高级配置（side，默认无需修改）═══

# 安全开关：development | staging | production。production 要求 max_rooms 有限、
# 禁止 http_bind_address=0.0.0.0 等；公网部署建议确认。
# profile: production

# 会话/握手容量上限
# max_sessions: 4096
# max_pending_auth: 256

# 关闭时限（秒，1..=20，需低于 systemd/Compose 的 30s 停止超时）
# graceful_shutdown_timeout_secs: 20

# 官方 Phira 客户端兼容参数（一般无需修改）
# compatibility:
#   official_phira_client: true
#   session_command_deadline_ms: 4500
#   commit_response_reserve_ms: 1000
#   auth_deadline_ms: 5000

# 可信转发头兼容端口 / PROXY protocol CIDR 白名单 / CORS（按部署需要）
# trusted_forwarded_http_port: 12344
# proxy_allow_cidr: "10.0.0.0/8"
# cors_allow_origins: []

# PostgreSQL 连接池与会话超时（毫秒）
# db_max_connections: 10
# db_acquire_timeout_ms: 5000
# db_statement_timeout_ms: 15000
# db_lock_timeout_ms: 5000
# db_idle_in_transaction_timeout_ms: 30000

# 每表保留策略（键为内置白名单表名；time_col 为时间列）
# table_retention:
#   mp_events: { days: 30, time_col: created_at }

# WASM 运行时限制
# wasm_runtime:
#   max_memory_mb: 64
#   call_timeout_ms: 2000
#   init_timeout_ms: 10000

# OpenUDS 本地控制面（默认启用；`pmp` 客户端经此连接）
# openuds:
#   enabled: true
#   socket_path: ""
#   auth_token: ""
#   max_connections: 4

# 空闲/断线宽限
# idle:
#   dangle_grace_secs: 10
#   heartbeat_timeout_secs: 30

"##;

/// 生成与 `--check-config` 兼容的模板。默认（`embedded = true`）是内嵌
/// PostgreSQL 模板；外部模板（`--external`）用占位 URL 以便离线校验通过并
/// 显式关闭 embedded。两者都不包含真实凭据。
fn render_config_template(embedded: bool) -> String {
    let mut out = String::with_capacity(
        CONFIG_TEMPLATE_HEAD.len()
            + CONFIG_TEMPLATE_TAIL.len()
            + CONFIG_TEMPLATE_EXTERNAL_DB
                .len()
                .max(CONFIG_TEMPLATE_EMBEDDED_DB.len()),
    );
    out.push_str(CONFIG_TEMPLATE_HEAD);
    out.push_str(if embedded {
        CONFIG_TEMPLATE_EMBEDDED_DB
    } else {
        CONFIG_TEMPLATE_EXTERNAL_DB
    });
    out.push_str(CONFIG_TEMPLATE_TAIL);
    out
}

/// 写入模板并做读回/解析/校验；失败时不留下“看起来可用”的配置。
fn write_config_template(path: &str, content: &str, force: bool) -> Result<()> {
    let target = Path::new(path);
    if target.exists() && !force {
        return Err(anyhow!(
            "配置文件已存在 {}（如需覆盖请加 --force）",
            target.display()
        ));
    }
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 即使只是模板，也按凭据文件收紧权限；不因 chmod 失败而丢弃刚写入的模板。
        let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o600));
    }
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
    let parsed = PlusConfig::from_yaml(path).map_err(|e| {
        anyhow!(
            "生成的配置文件无法被 config reload 解析 {}: {e}（请检查目录权限或磁盘状态）",
            target.display()
        )
    })?;
    parsed
        .validate()
        .map_err(|e| anyhow!("生成的配置文件未通过校验 {}: {e}", target.display()))?;
    Ok(())
}

/// 生成完整配置文件（首次启动自动生成，或 `--init-config` 写出）。
fn generate_default_config(path: &str) -> Result<String> {
    let content = render_config_template(true);
    write_config_template(path, &content, true)?;
    Ok(content)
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
