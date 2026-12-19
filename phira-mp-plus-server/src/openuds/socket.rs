//! Local control transport for OpenUDS.
//!
//! OpenUDS is the only local control RPC of `pmpd`. The same frame protocol
//! runs over a platform-appropriate local endpoint:
//!
//! - **Unix**: a Unix domain socket. The socket lives in a `0700` directory,
//!   is created with mode `0600`, and every accepted connection is checked
//!   with `SO_PEERCRED` (same uid as the server process).
//! - **Windows**: a byte-mode named pipe `\\.\pipe\pmp-<user-sid>-<hash>`.
//!   The pipe uses the Windows default named-pipe security descriptor (the
//!   creating user, SYSTEM and Administrators) with `PIPE_REJECT_REMOTE_CLIENTS`;
//!   every accepted connection is additionally verified to belong to the same
//!   user or an Administrators member via the client process token.
//!
//! The public API is transport-neutral: [`control_socket_path`] resolves the
//! endpoint, [`bind`] creates a [`BoundListener`], [`BoundListener::accept`]
//! enforces the local trust boundary, and [`connect`] opens a client stream.
//!
//! Unix endpoint priority (first match wins):
//! 1. `openuds.socket_path` when configured explicitly;
//! 2. `$PMP_SOCKET` when set;
//! 3. `$XDG_RUNTIME_DIR/pmp/pmp.sock` when `XDG_RUNTIME_DIR` is absolute;
//! 4. `/run/pmp/pmp.sock`.
//!
//! Windows endpoint priority:
//! 1. `openuds.socket_path` when configured explicitly (pipe name or full
//!    `\\.\pipe\...` path; a bare name is prefixed with `\\.\pipe\`);
//! 2. `$PMP_SOCKET` when set (same normalization);
//! 3. `\\.\pipe\pmp-<current-user-sid>-<hash>`, where `<hash>` is the first 12
//!    lowercase hex chars of SHA-256 over the UTF-8 SID string.

#[cfg(unix)]
#[path = "socket_unix.rs"]
mod imp;

#[cfg(windows)]
#[path = "socket_windows.rs"]
mod imp;

#[cfg(any(unix, windows))]
pub use imp::*;
