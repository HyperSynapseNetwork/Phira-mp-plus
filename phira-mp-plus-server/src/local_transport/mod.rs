//! Local control channel for `pmp serve` / `pmp ui` (Unix domain socket).
//!
//! `pmp serve` starts the normal server plus a local control channel. `pmp ui`
//! connects to that channel and prints a read-only dashboard. Running without a
//! subcommand keeps the previous behavior and never opens this channel.
//!
//! # Security boundary
//!
//! The channel is reachable only by the user that runs the server:
//!
//! - the socket directory must be `0700` and owned by the current euid;
//! - the socket file is created `0600`;
//! - every connection is checked with `SO_PEERCRED` and a different uid is
//!   rejected (and logged);
//! - a stale socket from a previous process is only removed when the path is a
//!   real socket, owned by the current euid and not a symlink.
//!
//! A compromised local process running as the same user can use the channel by
//! design: the uid is the trust boundary, not an additional token.
//!
//! # Protocol
//!
//! Length-prefixed JSON frames (`u32` big-endian length + UTF-8 JSON), maximum
//! 256 KiB per frame. Only read-only queries are dispatched, so no method on
//! this channel can mutate server state.

pub mod client;
pub mod protocol;
pub mod readonly;
pub mod server;
pub mod socket;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::core_service::CoreService;
use crate::server::PlusServerState;

pub use client::{ClientError, ControlClient};
pub use protocol::{MAX_FRAME_SIZE, Request, Response, ResponseError};
pub use server::{serve_control, ControlListener};

/// A spawned local control channel, shut down explicitly by the server.
pub struct ControlChannelHandle {
    socket_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<io::Result<()>>,
}

impl ControlChannelHandle {
    /// Path of the bound control socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stop accepting connections, remove the socket file and wait for the
    /// channel task to finish.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        match self.task.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "local control channel stopped with an error"),
            Err(error) => warn!(%error, "local control channel task failed"),
        }
    }
}

/// Bind the control socket, register the read-only methods and spawn the
/// channel.
///
/// Must be called from inside a Tokio runtime. Returning an error means the
/// channel could not be created, for example because the socket directory is
/// not private or the path is not a socket.
pub async fn start_control_channel(
    socket_path: &Path,
    state: Arc<PlusServerState>,
) -> io::Result<ControlChannelHandle> {
    let listener = ControlListener::bind(socket_path)?;
    let path = listener.socket_path().to_path_buf();
    let service: Arc<dyn CoreService> = Arc::new(readonly::readonly_registry(Arc::clone(&state)));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(server::serve_control(listener, service, shutdown_rx));
    Ok(ControlChannelHandle {
        socket_path: path,
        shutdown_tx,
        task,
    })
}
