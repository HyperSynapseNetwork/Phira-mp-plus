//! Read-only OpenUDS command adapter.
//!
//! OpenUDS read-only commands keep their command names, parameter objects and
//! response envelopes. The command implementations remain in
//! `openuds::dispatch`; this module registers each read-only command in a
//! [`CoreRegistry`] with [`MethodKind::Query`] handlers and gives the OpenUDS
//! dispatcher one entry point to route them through
//! [`CoreService`](crate::core_service::CoreService).
//!
//! Mutating commands (`room.create`, `player.ban`, `cli.execute`, ...) are not
//! registered here and stay on the OpenUDS command dispatcher directly.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::core_service::{handler_message, CoreHandler, CoreRegistry, CoreService, MethodKind};
use crate::server::PlusServerState;

/// Read-only OpenUDS commands served through the core service registry.
///
/// Every entry only reads live state, history caches, persistent history,
/// runtime statistics or the daemon's capability/command catalogs. Commands
/// that mutate server state are deliberately not listed.
pub const READONLY_METHODS: &[&str] = &[
    "admin.id_list",
    "capabilities",
    "commands",
    "confirmation.list",
    "logs.history",
    "logs.input",
    "persist.judges",
    "persist.rounds",
    "persist.touches",
    "player.banlist",
    "player.info",
    "player.ip_history",
    "plugin.info",
    "plugin.list",
    "room.banlist",
    "room.chat_history",
    "room.history",
    "room.info",
    "room.list",
    "room.round",
    "room.rounds",
    "room.uuid",
    "room.whitelist",
    "runtime.actors",
    "runtime.persistence",
    "runtime.phira",
    "runtime.status",
    "server.stats",
    "server.status",
    "users.list",
];

/// Whether `method` is a read-only OpenUDS command.
pub fn is_readonly_method(method: &str) -> bool {
    READONLY_METHODS.contains(&method)
}

/// Handler that forwards one read-only OpenUDS command to its implementation.
struct OpenUdsReadonlyHandler {
    state: Arc<PlusServerState>,
    method: &'static str,
}

#[async_trait]
impl CoreHandler for OpenUdsReadonlyHandler {
    async fn call(&self, args: &[Value]) -> Result<Value, String> {
        // OpenUDS commands carry one parameter object; an empty argument list
        // is treated like a `null` parameter object, matching the old
        // dispatcher's `params.get(..)` behavior.
        let params = args.first().cloned().unwrap_or(Value::Null);
        call_readonly_command(&self.state, self.method, &params).await
    }
}

/// Dispatch one read-only command to the existing OpenUDS implementation.
async fn call_readonly_command(
    state: &Arc<PlusServerState>,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    use crate::openuds::dispatch;
    match method {
        "admin.id_list" => dispatch::cmd_admin_id_list(state, params).await,
        "capabilities" => dispatch::cmd_capabilities().await,
        "commands" => dispatch::cmd_commands(state).await,
        "confirmation.list" => dispatch::cmd_confirmation_list(state).await,
        "logs.history" => dispatch::cmd_logs_history(state, params).await,
        "logs.input" => dispatch::cmd_logs_input(state, params).await,
        "persist.judges" => dispatch::cmd_persist_judges(state, params).await,
        "persist.rounds" => dispatch::cmd_persist_rounds(state, params).await,
        "persist.touches" => dispatch::cmd_persist_touches(state, params).await,
        "player.banlist" => dispatch::cmd_player_banlist(state).await,
        "player.info" => dispatch::cmd_player_info(state, params).await,
        "player.ip_history" => dispatch::cmd_player_ip_history(state, params).await,
        "plugin.info" => dispatch::cmd_plugin_info(state, params).await,
        "plugin.list" => dispatch::cmd_plugin_list(state).await,
        "room.banlist" => dispatch::cmd_room_banlist(state, params).await,
        "room.chat_history" => dispatch::cmd_room_chat_history(state, params).await,
        "room.history" => dispatch::cmd_room_history(state, params).await,
        "room.info" => dispatch::cmd_room_info(state, params).await,
        "room.list" => dispatch::cmd_room_list(state, params).await,
        "room.round" => dispatch::cmd_room_round(state, params).await,
        "room.rounds" => dispatch::cmd_room_rounds(state, params).await,
        "room.uuid" => dispatch::cmd_room_uuid(state, params).await,
        "room.whitelist" => dispatch::cmd_room_whitelist(state, params).await,
        "runtime.actors" => dispatch::cmd_runtime_actors(state).await,
        "runtime.persistence" => dispatch::cmd_runtime_persistence(state).await,
        "runtime.phira" => dispatch::cmd_runtime_phira(state).await,
        "runtime.status" => dispatch::cmd_runtime_status(state).await,
        "server.stats" => dispatch::cmd_server_stats(state).await,
        "server.status" => dispatch::cmd_server_status(state).await,
        "users.list" => dispatch::cmd_users_list(state, params).await,
        other => Err(format!("unknown command: {other}")),
    }
}

/// Build the read-only OpenUDS registry for `state`.
///
/// Registration cannot fail for distinct command names; the `expect` documents
/// that [`READONLY_METHODS`] contains no duplicates.
pub fn readonly_registry(state: Arc<PlusServerState>) -> CoreRegistry {
    let mut registry = CoreRegistry::new();
    for &method in READONLY_METHODS {
        registry
            .register(
                method,
                MethodKind::Query,
                Arc::new(OpenUdsReadonlyHandler {
                    state: Arc::clone(&state),
                    method,
                }),
            )
            .expect("read-only OpenUDS commands are unique");
    }
    registry
}

/// Live, state-bound core service for read-only OpenUDS commands.
pub fn readonly_service(state: Arc<PlusServerState>) -> Arc<dyn CoreService> {
    Arc::new(readonly_registry(state))
}

/// Dispatch a read-only OpenUDS command through the core service registry.
///
/// The command's parameter object is passed as the single positional argument,
/// matching the state query dispatcher convention.
pub(crate) async fn query_readonly(
    state: &Arc<PlusServerState>,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    let service = readonly_service(Arc::clone(state));
    match service.query(method, std::slice::from_ref(params)).await {
        Ok(value) => Ok(value),
        Err(error) => Err(handler_message(error)),
    }
}
