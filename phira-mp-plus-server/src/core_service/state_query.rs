//! Read-only state query adapter for the WIT host and other query callers.
//!
//! The state query engine (`server::query`) remains the single implementation
//! of every query. This adapter registers the engine's read-only methods in a
//! [`CoreRegistry`] with [`MethodKind::Query`] handlers, so the WIT host and
//! the local control channel reach the same handlers through
//! [`CoreService`](crate::core_service::CoreService) without changing method
//! names, result JSON or error strings.
//!
//! Mutating state query methods (`room.kick`, `admin.add`, ...) and plugin
//! fallback handlers stay on the query engine directly; they are commands and
//! are intentionally absent from this registry.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::core_service::{CoreError, CoreHandler, CoreRegistry, CoreService, MethodKind};
use crate::server::PlusServerState;

/// Read-only methods served by the state query engine.
///
/// Every entry only reads live state, persistence history or runtime
/// statistics. Methods that mutate server state are deliberately not listed.
pub const READONLY_METHODS: &[&str] = &[
    "admin.check",
    "admin.list",
    "auth.total_visit_count",
    "auth.unique_visitor_count",
    "auth.visited_count",
    "ban.check",
    "ban.list",
    "benchmark.history",
    "benchmark.latest",
    "benchmark.reports",
    "persist.events",
    "persist.judges",
    "persist.playtime",
    "persist.rooms",
    "persist.top_playtime",
    "persist.touches",
    "player.judges",
    "player.touches",
    "playtime.leaderboard",
    "room.get_phira_api_endpoint",
    "room.history",
    "rooms.by_name",
    "rooms.by_user",
    "rooms.chat_history",
    "rooms.history",
    "rooms.list",
    "runtime.status",
    "user.is_online",
    "user_name",
    "users.list",
];

/// Read-only methods that the legacy host wrapper
/// (`server_state_query_for_host`) served through the dispatch table.
///
/// The wrapper's accepted method set is kept unchanged: read-only methods
/// that only exist on the inner entry point still fall through to that
/// entry's legacy "unknown method" behavior when called through the wrapper.
pub const HOST_READONLY_METHODS: &[&str] = &[
    "admin.check",
    "admin.list",
    "auth.total_visit_count",
    "auth.unique_visitor_count",
    "auth.visited_count",
    "ban.check",
    "ban.list",
    "playtime.leaderboard",
    "room.get_phira_api_endpoint",
    "rooms.by_name",
    "rooms.by_user",
    "rooms.list",
    "user.is_online",
    "user_name",
    "users.list",
];

/// Whether `method` is a read-only state query.
pub fn is_readonly_method(method: &str) -> bool {
    READONLY_METHODS.contains(&method)
}

/// Whether `method` was reachable through the host wrapper's read-only path.
pub fn is_host_readonly_method(method: &str) -> bool {
    HOST_READONLY_METHODS.contains(&method)
}

/// Handler that forwards one read-only method to the state query engine.
struct StateQueryHandler {
    state: Arc<PlusServerState>,
    method: &'static str,
}

#[async_trait]
impl CoreHandler for StateQueryHandler {
    async fn call(&self, args: &[Value]) -> Result<Value, String> {
        // The engine is synchronous: this future never yields, so the
        // synchronous bridge below cannot park a runtime worker.
        crate::server::query::server_state_query_engine(&self.state, self.method, args)
    }
}

/// Build the read-only state query registry for `state`.
///
/// Registration cannot fail for distinct method names; the `expect` documents
/// that [`READONLY_METHODS`] contains no duplicates.
pub fn readonly_registry(state: Arc<PlusServerState>) -> CoreRegistry {
    let mut registry = CoreRegistry::new();
    for &method in READONLY_METHODS {
        registry
            .register(
                method,
                MethodKind::Query,
                Arc::new(StateQueryHandler {
                    state: Arc::clone(&state),
                    method,
                }),
            )
            .expect("read-only state query methods are unique");
    }
    registry
}

/// Live, state-bound core service for read-only state queries.
pub fn readonly_service(state: Arc<PlusServerState>) -> Arc<dyn CoreService> {
    Arc::new(readonly_registry(state))
}

/// Dispatch a read-only state query through the core service registry.
///
/// This is the synchronous bridge used by the WIT host and other callers that
/// never run inside an async context. Registered handlers only call the
/// synchronous query engine, so polling the returned future cannot block on an
/// I/O reactor.
pub(crate) fn query_readonly_sync(
    state: &Arc<PlusServerState>,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    let service = readonly_service(Arc::clone(state));
    match futures::executor::block_on(service.query(method, args)) {
        Ok(value) => Ok(value),
        Err(error) => Err(core_error_message(error)),
    }
}

/// Map a core service error back to the plain message the legacy query entry
/// points returned, so callers observe byte-identical errors.
pub(crate) fn core_error_message(error: CoreError) -> String {
    match error {
        CoreError::Handler { message, .. } => message,
        other => other.to_string(),
    }
}
