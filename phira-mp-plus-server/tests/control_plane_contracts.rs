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
fn cargo_defines_the_daemon_and_client_binaries() {
    let manifest =
        std::fs::read_to_string(workspace_root().join("phira-mp-plus-server/Cargo.toml"))
            .expect("read Cargo.toml");
    assert!(manifest.contains("name = \"pmpd\""));
    assert!(manifest.contains("name = \"pmp\""));
    assert!(manifest.contains("path = \"src/bin/pmp.rs\""));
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
