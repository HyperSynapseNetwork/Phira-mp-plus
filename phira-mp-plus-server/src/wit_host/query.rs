//! Room state query helpers for the phira-room-state WIT interface.
//!
//! The query functions call the host state query entry point, which enforces
//! the plugin capability first and then routes read-only methods through the
//! core service registry (`core_service::state_query`). The remaining helpers
//! extract structured data from the returned room snapshots.

use serde_json;

use phira_mp_plus_server_api as api;

/// Query one room snapshot through the host state query entry point.
///
/// The host entry point enforces `room-state`/`state.read` capabilities and
/// dispatches the read-only `rooms.by_name` method through the core service
/// registry, so WIT callers and the control channel share the same handler.
pub(crate) fn query_room_snapshot(
    state_query: &api::ServerStateQuery,
    room_id: &str,
) -> Result<serde_json::Value, String> {
    state_query.call("rooms.by_name", &[serde_json::json!(room_id)])
}

/// List visible room snapshots through the host state query entry point.
///
/// Hidden rooms are filtered by the `rooms.list` engine method; see
/// [`query_room_snapshot`] for the shared dispatch path.
pub(crate) fn query_room_list(
    state_query: &api::ServerStateQuery,
) -> Result<serde_json::Value, String> {
    state_query.call("rooms.list", &[])
}

/// Extract the `data` sub-object from a room snapshot.
pub(crate) fn extract_snapshot_data(v: &serde_json::Value) -> Result<&serde_json::Value, String> {
    v.get("data")
        .ok_or_else(|| "snapshot missing 'data' field".to_string())
}

/// Build a `RoomPlayer` vector from room snapshot data.
pub(crate) fn build_room_players(
    data: &serde_json::Value,
) -> Vec<crate::plugin_abi::wit_abi::phira::plugin::phira_room_state::RoomPlayer> {
    use crate::plugin_abi::wit_abi::phira::plugin::phira_room_state::RoomPlayer;

    let ready: Vec<i32> = data
        .get("ready_users")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let finished: Vec<i32> = data
        .get("finished_users")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let mut players = Vec::new();

    // Users (non-monitor players)
    if let Some(users_info) = data.get("users_info").and_then(|v| v.as_array()) {
        for u in users_info {
            let uid = u.get("id").and_then(|v| v.as_i64()).unwrap_or(0) as u32;
            players.push(RoomPlayer {
                user_id: uid,
                display_name: u
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                is_monitor: false,
                is_ready: ready.contains(&(uid as i32)),
                is_host: u.get("is_host").and_then(|v| v.as_bool()).unwrap_or(false),
                is_finished: finished.contains(&(uid as i32)),
                score: None,
                accuracy: None,
            });
        }
    }

    // Monitors
    if let Some(monitors_info) = data.get("monitors_info").and_then(|v| v.as_array()) {
        for m in monitors_info {
            let uid = m.get("id").and_then(|v| v.as_i64()).unwrap_or(0) as u32;
            players.push(RoomPlayer {
                user_id: uid,
                display_name: m
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                is_monitor: true,
                is_ready: ready.contains(&(uid as i32)),
                is_host: m.get("is_host").and_then(|v| v.as_bool()).unwrap_or(false),
                is_finished: finished.contains(&(uid as i32)),
                score: None,
                accuracy: None,
            });
        }
    }

    players
}

/// Extract the current round info from room snapshot data.
pub(crate) fn extract_current_round(
    data: &serde_json::Value,
) -> Option<crate::plugin_abi::wit_abi::phira::plugin::phira_room_state::RoundInfo> {
    use crate::plugin_abi::wit_abi::phira::plugin::phira_room_state::RoundInfo;

    // Try current_round_id first, then fall back to the last round in
    // round_history when the room state indicates an active round.
    if let Some(rid) = data.get("current_round_id").and_then(|v| v.as_str()) {
        if !rid.is_empty() {
            let phase = data
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return Some(RoundInfo {
                round_id: rid.to_string(),
                chart_id: data.get("chart").and_then(|v| v.as_i64()).map(|n| n as u32),
                chart_name: data
                    .get("chart_name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                phase,
            });
        }
    }
    // Fall back to the last round in round_history
    if let Some(rounds) = data.get("round_history").and_then(|v| v.as_array()) {
        if let Some(last) = rounds.last() {
            let round_id = last
                .get("round_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !round_id.is_empty() {
                let phase = data
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                return Some(RoundInfo {
                    round_id,
                    chart_id: last
                        .get("chart_id")
                        .and_then(|v| v.as_i64())
                        .map(|n| n as u32),
                    chart_name: last
                        .get("chart_name")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    phase,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::benchmark::sandbox::BenchmarkSandbox;
    use crate::plugin_abi::wit_abi::phira::plugin::phira_room_state::Host as RoomStateHost;
    use crate::server::config::PlusConfig;
    use crate::server::PlusServerState;
    use crate::wit_host::{WitHostContext, WitPluginHost};
    use std::collections::HashSet;
    use std::sync::Arc;

    fn context(state: &Arc<PlusServerState>, capabilities: HashSet<String>) -> Arc<WitHostContext> {
        let query_state = Arc::clone(state);
        let state_query =
            api::ServerStateQuery::new(move |method: &str, args: &[serde_json::Value]| {
                crate::server::query::server_state_query_for_host(&query_state, method, args)
            });
        let extensions = Arc::new(crate::extensions::ExtensionManager::new_in_memory());
        Arc::new(WitHostContext {
            state_query,
            extensions: Arc::clone(&extensions),
            ban_manager: Arc::new(crate::ban::BanManager::new(extensions)),
            event_bus: Arc::new(crate::event_bus::EventBus::new(1024)),
            capabilities: Arc::new(capabilities),
            send_chat: None,
            http_timeout_secs: 10,
            http_max_body: 1024 * 1024,
            http_allow_private_network: false,
            node_key: Arc::new(crate::crypto::NodeKey::from_secret(b"wit-query-test")),
            timers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            timer_callback: None,
            tcp: None,
            tcp_callback: None,
            room_state_query: None,
            api_handlers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            services_handlers: None,
            handler_owners: None,
            api_forward: None,
        })
    }

    fn error_message<T>(result: Result<T, String>, context: &str) -> String {
        match result {
            Ok(_) => panic!("{context}"),
            Err(error) => error,
        }
    }

    async fn state_with_room() -> (BenchmarkSandbox, Arc<PlusServerState>) {
        let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
            .expect("benchmark sandbox for WIT query tests");
        let state = Arc::clone(sandbox.state());
        state
            .create_empty_room("wit-room", None, false)
            .await
            .expect("create WIT test room");
        (sandbox, state)
    }

    #[tokio::test]
    async fn room_state_queries_use_the_capability_checked_core_path() {
        let (_sandbox, state) = state_with_room().await;

        let allowed = context(&state, crate::wasm_host_helpers::default_capabilities());
        let mut host = WitPluginHost::new(
            allowed,
            "allowed-plugin".to_string(),
            "instance-1".to_string(),
        );

        let room_state = RoomStateHost::get_room_state(&mut host, "wit-room".to_string())
            .expect("room-state query succeeds");
        assert_eq!(room_state.room_id, "wit-room");
        assert!(!room_state.locked);
        assert!(!room_state.hidden);
        assert_eq!(room_state.player_count, 0);
        assert_eq!(room_state.monitor_count, 0);
        assert!(room_state.players.is_empty());

        let players = RoomStateHost::get_room_players(&mut host, "wit-room".to_string())
            .expect("room player query succeeds");
        assert!(players.is_empty());

        let rooms = RoomStateHost::list_rooms(&mut host).expect("list rooms succeeds");
        assert_eq!(rooms, vec!["wit-room".to_string()]);

        let error = error_message(
            RoomStateHost::get_room_state(&mut host, "missing-room".to_string()),
            "missing rooms keep the engine error string",
        );
        assert_eq!(error, "room missing-room not found");

        let denied = context(&state, HashSet::new());
        let mut denied_host = WitPluginHost::new(
            denied,
            "denied-plugin".to_string(),
            "instance-2".to_string(),
        );
        let error = error_message(
            RoomStateHost::get_room_state(&mut denied_host, "wit-room".to_string()),
            "room-state capability is required",
        );
        assert_eq!(
            error,
            "plugin 'denied-plugin' lacks capability 'room-state'"
        );
    }
}
