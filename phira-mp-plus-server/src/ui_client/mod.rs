//! OpenUDS control client used by the `pmp` CLI/TUI.
//!
//! `pmp` never talks to the server in process: it connects to the OpenUDS
//! Unix socket, authenticates (token or direct same-user mode), sends
//! `command` requests and listens to event/log streams. The daemon side is
//! `pmpd`; the socket path follows the same priority as the server:
//! `--socket` → `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` →
//! `/run/pmp/pmp.sock`.

#[cfg(any(unix, windows))]
mod client;

#[cfg(any(unix, windows))]
pub mod tui;

#[cfg(any(unix, windows))]
pub use client::{ClientError, OpenUdsClient};

/// OpenUDS event types a viewer subscribes to when attaching.
///
/// Only events that can change the status/room snapshot are listed; high-rate
/// touches and judges stay on the dedicated streams so the viewer never
/// back-pressures gameplay.
pub const ATTACH_EVENTS: &[&str] = &[
    "user.online",
    "user.offline",
    "room.created",
    "room.joined",
    "room.left",
    "room.updated",
    "round.started",
    "round.completed",
];

/// Resolve the control endpoint for a client invocation.
#[cfg(any(unix, windows))]
pub fn resolve_socket_path(explicit: Option<std::path::PathBuf>) -> std::path::PathBuf {
    match explicit {
        Some(path) => path,
        None => crate::openuds::socket::control_socket_path(""),
    }
}
