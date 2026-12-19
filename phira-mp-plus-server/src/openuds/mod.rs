//! OpenUDS API module — local control interface for external tools and `pmp`.
//!
//! Exposes ALL CLI capabilities (room management, player management, server
//! control, broadcasts, plugin control, runtime diagnostics) plus event
//! subscriptions and high-frequency data streams to external tools such as
//! PPB, bots, and admin tools.
//!
//! # Architecture
//!
//! ```text
//!                    PMP Existing Modules
//!   room_commands / ban_manager / plugin_manager / CLI / ...
//!            │                        │
//!       dispatch                    events
//!            ▼                        ▼
//!     ┌─────────────────────────────────────┐
//!     │          OpenUDS API Module          │
//!     │  dispatch.rs   events.rs  streams.rs │
//!     │             session.rs              │
//!     │    protocol.rs  auth.rs  socket.rs  │
//!     │             server.rs               │
//!     └─────────────────┬───────────────────┘
//!                       │ UDS
//!     ┌─────────────────▼───────────────────┐
//!     │          External Tools              │
//!     └─────────────────────────────────────┘
//! ```
//!
//! # Transport
//!
//! - Unix: Unix domain socket (`$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock`
//!   → `/run/pmp/pmp.sock`), directory `0700`, socket `0600`, `SO_PEERCRED`
//!   same-uid check.
//! - Windows: byte-mode named pipe `\\.\pipe\pmp-<user-sid>-<hash>` with the
//!   default same-user/Administrators ACL, `PIPE_REJECT_REMOTE_CLIENTS`, and
//!   a client process token check (same user or Administrators).
//! - Frame format: length prefix (u32 LE) + JSON (UTF-8 payload)
//! - Max payload: 16 MiB
//!
//! # Authentication
//!
//! Two modes:
//! 1. **Token mode** (auth_token set in config): Client sends
//!    `{"type":"authenticate","token":"xxx"}` → validated → `authenticated`
//! 2. **Direct mode** (auth_token empty): the Unix socket's filesystem
//!    permissions isolate access, so any `authenticate` frame → `authenticated`
//!
//! In both modes the accepted connection must come from the same effective uid
//! as the daemon (`SO_PEERCRED`); the socket is `0600` inside a `0700`
//! directory and is the only local control RPC.

pub mod auth;
pub mod dispatch;
pub mod events;
pub mod protocol;
pub mod server;
pub mod session;
pub mod socket;
pub mod streams;

use crate::openuds::streams::StreamManager;
use std::sync::Arc;
use std::sync::OnceLock;

/// Global StreamManager, set when the OpenUDS server starts. Lets the
/// production touch/judge telemetry path deliver high-frequency frames to
/// OpenUDS sessions subscribed to "touches"/"judges" streams.
static STREAM_MANAGER: OnceLock<Arc<StreamManager>> = OnceLock::new();

/// Set the global stream manager (called from server::start).
pub fn set_stream_manager(mgr: Arc<StreamManager>) {
    let _ = STREAM_MANAGER.set(mgr);
}

/// Get the global stream manager reference (None until OpenUDS starts).
pub fn get_stream_manager() -> Option<&'static Arc<StreamManager>> {
    STREAM_MANAGER.get()
}
