//! OpenUDS control client used by the `pmp` CLI/TUI.
//!
//! `pmp` never talks to the server in process: it connects to the OpenUDS
//! Unix socket, authenticates (token or direct same-user mode), sends
//! `command` requests and listens to event/log streams. The daemon side is
//! `pmpd`; the socket path follows the same priority as the server:
//! `--socket` → `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` →
//! `/run/pmp/pmp.sock`.

#[cfg(unix)]
mod client;

#[cfg(unix)]
pub use client::{ClientError, OpenUdsClient};

/// Resolve the control socket path for a client invocation.
#[cfg(unix)]
pub fn resolve_socket_path(explicit: Option<std::path::PathBuf>) -> std::path::PathBuf {
    match explicit {
        Some(path) => path,
        None => crate::openuds::socket::control_socket_path(""),
    }
}
