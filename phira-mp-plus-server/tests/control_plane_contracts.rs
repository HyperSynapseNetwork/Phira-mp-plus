//! Structural contracts for the headless daemon / OpenUDS client split.
//!
//! The only local control RPC is OpenUDS; `pmpd` is a headless daemon and
//! `pmp` is a separate client binary. These guards fail if a second control
//! channel, an in-process console, or a plugin UI capability is reintroduced.

use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn server_src() -> PathBuf {
    workspace_root().join("phira-mp-plus-server").join("src")
}

#[test]
fn openuds_is_the_only_local_control_rpc() {
    let src = server_src();
    assert!(
        !src.join("local_transport").exists(),
        "the second local control RPC channel must not exist"
    );
    let lib = std::fs::read_to_string(src.join("lib.rs")).expect("read lib.rs");
    assert!(
        !lib.contains("local_transport"),
        "lib.rs must not expose a second control RPC module"
    );
    let socket = std::fs::read_to_string(src.join("openuds/socket.rs")).expect("read socket.rs");
    assert!(
        socket.contains("PMP_SOCKET"),
        "socket path uses $PMP_SOCKET"
    );
    assert!(
        !socket.contains("PMP_CONTROL_SOCKET"),
        "the removed second channel env must not come back"
    );
}

#[test]
fn in_process_console_module_and_tui_log_channel_are_removed() {
    let src = server_src();
    assert!(
        !src.join("cli_tui.rs").exists(),
        "the removed in-process console module must not come back"
    );
    let lib = std::fs::read_to_string(src.join("lib.rs")).expect("read lib.rs");
    assert!(
        !lib.contains("cli_tui"),
        "lib.rs must not expose the removed in-process console"
    );
    let logging = std::fs::read_to_string(src.join("logging.rs")).expect("read logging.rs");
    assert!(
        !logging.contains("ChannelWriterFactory") && !logging.contains("tui_tx"),
        "the dead in-process TUI log channel must not come back"
    );
}

#[test]
fn daemon_is_headless_and_client_is_separate() {
    let src = server_src();
    let main = std::fs::read_to_string(src.join("main.rs")).expect("read main.rs");
    assert!(
        !main.contains("local_transport"),
        "pmpd must not start the removed local control channel"
    );
    assert!(
        !main.contains("ConsoleMode"),
        "pmpd must not run an in-process TUI/line console"
    );
    assert!(
        !main.contains("CliHandler"),
        "pmpd must not start an in-process CLI handler"
    );
    assert!(
        !main.contains("ui_client"),
        "the daemon binary must not embed the TUI client"
    );
    let client = src.join("bin/pmp.rs");
    assert!(client.is_file(), "the pmp client binary source must exist");
    let client_src = std::fs::read_to_string(&client).expect("read pmp.rs");
    assert!(
        client_src.contains("OpenUdsClient"),
        "the pmp client must talk to OpenUDS"
    );
}

#[test]
fn client_catalogs_are_served_by_daemon_rpcs() {
    let src = server_src();
    let client = std::fs::read_to_string(src.join("bin/pmp.rs")).expect("read pmp.rs");
    assert!(
        client.contains("client.capabilities().await"),
        "pmp capabilities must query the daemon through the capabilities RPC"
    );
    assert!(
        !client.contains("catalog_json()") && !client.contains("catalog_text()"),
        "pmp must not render a local capability catalog without the daemon"
    );
    let tui = std::fs::read_to_string(src.join("ui_client/tui.rs")).expect("read tui.rs");
    assert!(
        tui.contains("client.commands().await"),
        "the TUI command palette must load the daemon command catalog"
    );
    assert!(
        !tui.contains("PALETTE_COMMANDS"),
        "the client must not keep a hardcoded command palette"
    );
}

#[test]
fn confirmation_commands_are_host_only_and_never_registered_as_plugin_capabilities() {
    let src = server_src();
    let capabilities =
        std::fs::read_to_string(src.join("capabilities/mod.rs")).expect("capabilities");
    assert!(
        !capabilities.contains("confirmation"),
        "confirmation.* must not become a plugin capability"
    );
    let wit = std::fs::read_to_string(workspace_root().join("wit").join("phira-plugin.wit"))
        .expect("read wit");
    assert!(
        !wit.contains("confirmation"),
        "confirmation.* must not enter the plugin WIT surface"
    );
    let openuds = std::fs::read_to_string(src.join("openuds/dispatch.rs")).expect("dispatch");
    assert!(
        openuds.contains("command.starts_with(\"confirmation.\")"),
        "confirmation commands must check the authenticated host session"
    );
    assert!(
        openuds.contains("session.is_authenticated()"),
        "confirmation commands must require an authenticated session"
    );
    let core = std::fs::read_to_string(src.join("core_service/openuds.rs")).expect("core");
    assert!(
        core.contains("\"confirmation.list\""),
        "confirmation.list is read-only"
    );
    let lib = std::fs::read_to_string(src.join("lib.rs")).expect("lib");
    assert!(
        lib.contains("pub mod confirmation;"),
        "the confirmation broker module must be part of the server crate"
    );
}

#[test]
fn cargo_defines_the_daemon_and_client_binaries() {
    let manifest =
        std::fs::read_to_string(workspace_root().join("phira-mp-plus-server/Cargo.toml"))
            .expect("read Cargo.toml");
    assert!(manifest.contains("name = \"pmpd\""));
    assert!(manifest.contains("name = \"pmp\""));
    assert!(manifest.contains("path = \"src/bin/pmp.rs\""));
}

#[test]
fn openuds_server_and_streams_are_not_unix_only() {
    let src = server_src();
    let init = std::fs::read_to_string(src.join("server/init.rs")).expect("read server/init.rs");
    assert!(
        init.contains("crate::openuds::server::start"),
        "the server must start the OpenUDS control listener"
    );
    assert!(
        !init.contains("#[cfg(unix)]\n        if state.config.openuds.enabled"),
        "the OpenUDS control server must start on Windows too"
    );
    let telemetry =
        std::fs::read_to_string(src.join("session_telemetry.rs")).expect("read telemetry");
    assert!(
        !telemetry
            .contains("#[cfg(unix)]\n    if let Some(mgr) = crate::openuds::get_stream_manager()"),
        "OpenUDS touches/judges stream delivery must not be Unix-only"
    );
}

#[test]
fn openuds_defaults_to_enabled() {
    let config = std::fs::read_to_string(server_src().join("server/config.rs")).expect("config");
    assert!(
        config.contains("enabled: default_openuds_enabled()"),
        "OpenUDS must default to enabled"
    );
    assert!(
        config.contains("fn default_openuds_enabled() -> bool {\n    true\n}"),
        "default_openuds_enabled must return true"
    );
}
