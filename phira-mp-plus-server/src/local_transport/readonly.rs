//! Read-only methods exposed on the local control channel.
//!
//! Only [`MethodKind::Query`](crate::core_service::MethodKind) methods are
//! registered here, and [`super::server::serve_control`] dispatches through
//! [`CoreService::query`](crate::core_service::CoreService::query), so a
//! connection to this channel can never change server state.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use serde_json::Value;

use crate::core_service::{CoreHandler, CoreRegistry, MethodKind};
use crate::server::PlusServerState;

/// `server.status` — version, uptime and read-only live counts.
struct ServerStatusHandler {
    state: Arc<PlusServerState>,
}

#[async_trait]
impl CoreHandler for ServerStatusHandler {
    async fn call(&self, _args: &[Value]) -> Result<Value, String> {
        let shutting_down = self.state.shutting_down.load(Ordering::Acquire);
        let accept_new_connections = self.state.accept_new_connections.load(Ordering::Acquire);
        // Both locks are released before the next await point.
        let rooms = self.state.rooms.read().await.len();
        let sessions = self.state.sessions.read().await.len();
        Ok(serde_json::json!({
            "server": "Phira-mp+",
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": self.state.started_at.elapsed().as_secs(),
            "rooms": rooms,
            "sessions": sessions,
            "running": !shutting_down,
            "ready": !shutting_down && accept_new_connections,
        }))
    }
}

/// `rooms.list` — room snapshots from the existing read-only query engine.
struct RoomsListHandler {
    state: Arc<PlusServerState>,
}

#[async_trait]
impl CoreHandler for RoomsListHandler {
    async fn call(&self, args: &[Value]) -> Result<Value, String> {
        crate::server::query::server_state_query_inner(&self.state, "rooms.list", args)
    }
}

/// Build the read-only method registry for the control channel.
///
/// Handler construction cannot fail for distinct method names; the `expect`
/// calls document that these names are unique within this function.
pub fn readonly_registry(state: Arc<PlusServerState>) -> CoreRegistry {
    let mut registry = CoreRegistry::new();
    registry
        .register(
            "server.status",
            MethodKind::Query,
            Arc::new(ServerStatusHandler {
                state: Arc::clone(&state),
            }),
        )
        .expect("server.status is registered once");
    registry
        .register(
            "rooms.list",
            MethodKind::Query,
            Arc::new(RoomsListHandler { state }),
        )
        .expect("rooms.list is registered once");
    registry
}
