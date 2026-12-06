//! Structural contracts for UDS-04 (hot reload consistency) and OPS-11-15
//! (first-run config generation must fail closed).
//!
//! The behavioral half of the reload pipeline lives in
//! `src/server/reload.rs` unit tests (real YAML -> validated candidate ->
//! applied live state). These tests pin the wiring that cannot be exercised
//! without a full server instance: both reload entry points must delegate to
//! the shared implementation, monitor admission must read the live config,
//! and config generation must not swallow IO errors.

use std::path::PathBuf;

fn source(relative: &str) -> String {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(manifest.join(relative))
        .unwrap_or_else(|e| panic!("{relative} should be readable: {e}"))
}

#[test]
fn cli_and_openuds_reload_share_one_implementation() {
    let cli = source("src/cli/commands/specs/core.rs");
    let uds = source("src/openuds/dispatch.rs");

    for (name, body) in [("CLI", &cli), ("OpenUDS", &uds)] {
        assert!(
            body.contains("crate::server::reload::reload_from_disk"),
            "{name} config reload must call the shared reload implementation"
        );
        assert!(
            !body.contains("live_config.try_write()"),
            "{name} reload must not reintroduce try_write 'busy' semantics"
        );
    }

    // The OpenUDS action must not carry a second YAML parse/validate pipeline.
    let reload_start = uds
        .find("async fn cmd_server_config_reload")
        .expect("cmd_server_config_reload must exist");
    let reload_end = uds[reload_start..]
        .find("async fn cmd_server_shutdown")
        .map(|offset| reload_start + offset)
        .expect("cmd_server_shutdown must follow the reload action");
    let reload_body = &uds[reload_start..reload_end];
    assert!(
        !reload_body.contains("serde_yaml::from_str"),
        "OpenUDS reload must not re-implement YAML parsing"
    );
    assert!(
        !reload_body.contains("try_write"),
        "OpenUDS reload must share the CLI failure semantics"
    );
}

#[test]
fn monitor_admission_reads_runtime_live_config() {
    let body = source("src/session_room.rs");

    // Pre-fix shape: admission consulted the startup snapshot, so a reloaded
    // whitelist never affected the next join.
    assert!(
        !body.contains("server.config.monitors.contains"),
        "monitor whitelist must not read the immutable startup config"
    );
    assert!(
        body.contains("live_config.read().await") && body.contains("monitors.contains(&user.id)"),
        "monitor whitelist must read LiveConfig so config reload applies"
    );
    assert!(
        body.contains("resolve_monitor_role("),
        "join admission must go through the audited role resolver"
    );
}

#[test]
fn auto_update_checker_reads_live_config_and_cli_writes_it() {
    let auto = source("src/auto_update.rs");
    let update_cli = source("src/cli/commands/specs/update.rs");

    assert!(
        auto.contains("fn checker_settings(live: &LiveConfig)"),
        "checker settings must be derived from LiveConfig"
    );
    let start = auto
        .find("pub async fn run_checker")
        .expect("run_checker must exist");
    let end = auto[start..]
        .find("async fn check_once")
        .map(|offset| start + offset)
        .expect("check_once must follow run_checker");
    let checker_loop = &auto[start..end];
    assert!(
        checker_loop.contains("checker_settings"),
        "the checker loop must resolve enabled/interval from LiveConfig each cycle"
    );
    assert!(
        !checker_loop.contains("auto_update_enabled"),
        "the checker loop must not rely on the AtomicBool mirror"
    );
    assert!(
        update_cli.contains("crate::auto_update::set_enabled(&state"),
        "`update auto on|off` must write LiveConfig through the shared helper"
    );
}

#[test]
fn first_run_config_generation_never_swallows_io_errors() {
    let main = source("src/main.rs");

    assert!(
        !main.contains("let _ = std::fs::create_dir_all(parent)"),
        "create_dir_all failure must fail startup (OPS-11-15)"
    );
    assert!(
        !main.contains("let _ = std::fs::write(path, content)"),
        "config write failure must fail startup (OPS-11-15)"
    );
    assert!(
        main.contains("无法写入配置文件"),
        "write failure must report the target path"
    );
    assert!(
        main.contains("写权限"),
        "write failure must include a permission hint"
    );
}
