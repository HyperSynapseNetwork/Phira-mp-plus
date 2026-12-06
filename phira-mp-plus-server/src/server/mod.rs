//! Phira-mp+ server — orchestration layer and public re-exports.
//!
//! This module has been decomposed from the original 4351-line `server.rs`
//! into focused sub-modules.
//!
//! **Current layout:**
//!
//! | Module        | Responsibility                              |
//! |---------------|---------------------------------------------|
//! | `accept`      | PlusServer::accept() — TCP listener accept  |
//! | `config`      | PlusConfig, LiveConfig, RuntimeConfig, … |
//! | `disconnect`  | disconnect_banned_user, run_admin_kick_user |
//! | `events`      | Event subscribers, publishers, monitor routing |
//! | `init`        | PlusServer::new() — full server initialization |
//! | `query`       | State query dispatch (sync engine for CLI/WIT/Web) |
//! | `reload`      | Shared CLI/OpenUDS config hot-reload pipeline |
//! | `rooms`       | Room management methods on PlusServerState  |
//! | `snapshot`    | RoomSnapshot, UserSnapshot, build_snapshot, room_snapshot |
//! | `state`       | PlusServerState, 7 narrow capability handles, PlusServer |
//!
//! **Layer contract (L0 → L3, target for the ongoing split):**
//!
//! | Layer | Contents |
//! |-------|----------|
//! | L0    | config values, `rate_limiter`, `db`, `wal` |
//! | L1    | `session`, `room_actor`, `plugin`, `persistence`, `openuds` |
//! | L2    | this module: `ServerHandles` façade, `init`, `rooms`, `events`, `query` |
//! | L3    | `cli`, `plugin_http`, `main` |
//!
//! `PlusServerState::handles()` already exposes the seven capability areas,
//! but the flat fields stay public for backward compatibility, so the DAG is
//! a review convention today, not yet a compiler-enforced boundary. New
//! subsystem code should take the matching handle instead of the container.
//!
//! **Compatibility:** All `crate::server::*` items are re-exported so
//! existing callers keep working unchanged during the migration.

pub mod accept;
pub mod config;
pub mod disconnect;
pub mod events;
pub mod init;
pub mod proxy_protocol;
pub mod query;
pub mod recovery;
pub mod reload;
pub mod rooms;
pub mod snapshot;
pub mod state;

// ── Re-exports for backward compatibility ──
pub use config::*;
pub(crate) use disconnect::*;
pub use events::*;
pub use query::*;
pub use state::*;
