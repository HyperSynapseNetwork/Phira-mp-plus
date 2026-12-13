//! Structural contracts for background-task supervision.
//!
//! Process-lifetime loops must register with the supervisor so shutdown can
//! order them and wait for their termination before the process exits.
//! Per-connection I/O tasks stay detached on purpose: their lifetime is bounded
//! by the socket and their completion is not a shutdown stage.

use std::path::PathBuf;

fn source(relative: &str) -> String {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(manifest.join(relative))
        .unwrap_or_else(|e| panic!("{relative} should be readable: {e}"))
}

#[test]
fn persistence_wal_recovery_scanner_is_supervised() {
    let body = source("src/persistence/worker.rs");
    assert!(
        !body.contains("tokio::spawn(wal_recovery_scanner("),
        "the WAL recovery scanner must be registered with the supervisor, not detached"
    );
    assert!(
        body.contains("\"persistence-wal-recovery-scanner\"")
            && body.contains("ShutdownOrder::Persistence"),
        "the WAL recovery scanner must shut down in the persistence stage"
    );
}

#[test]
fn plugin_tcp_accept_loop_is_supervised() {
    let body = source("src/plugin_tcp/events.rs");
    assert!(
        !body.contains("tokio::spawn(tcp_accept_loop("),
        "the plugin TCP accept loop must be registered with the supervisor, not detached"
    );
    assert!(
        body.contains("ShutdownOrder::Listeners"),
        "the plugin TCP accept loop must shut down in the listeners stage"
    );
}

#[test]
fn trusted_forwarded_http_listener_is_supervised() {
    let body = source("src/plugin_http.rs");
    assert!(
        !body.contains("tokio::spawn"),
        "the compatibility HTTP listener must be registered with the supervisor, not detached"
    );
    assert!(
        body.contains("\"trusted-forwarded-http\"")
            && body.contains("ShutdownOrder::Listeners"),
        "the compatibility HTTP listener must shut down in the listeners stage"
    );
}

#[test]
fn periodic_maintenance_tasks_are_named() {
    let body = source("src/internal_hooks.rs");
    assert!(
        !body.contains("tokio::spawn"),
        "both periodic maintenance loops must be named supervisor tasks"
    );
    assert!(
        body.contains("spawn_named(\"playtime-cache-refresh\""),
        "playtime cache refresh must be a named supervisor task"
    );
    assert!(
        body.contains("spawn_named(\"login-count-reconcile\""),
        "login_count reconciliation must be a named supervisor task"
    );
}

#[test]
fn supervisor_starts_before_any_background_task() {
    let body = source("src/server/init.rs");
    let init_at = body
        .find("supervisor_actor::init()")
        .expect("server init must initialize the supervisor");
    let first_spawn = body
        .find("supervisor_actor::spawn")
        .expect("server init must start supervised background tasks");
    assert!(
        init_at < first_spawn,
        "supervisor must be initialized before the first task registration"
    );
}
