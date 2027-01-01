//! Core service adapter parity and drift checks.
//!
//! These tests pin the read-only method tables of the OpenUDS and WIT host
//! adapters against their registries and drive the public entry points against
//! a real in-memory server state. The engine-level parity checks (comparing
//! each adapter result with the legacy query/command implementation) live in
//! the `server::query` and `openuds::dispatch` unit test modules.

#![cfg(unix)]

use phira_mp_plus_server::benchmark::sandbox::BenchmarkSandbox;
use phira_mp_plus_server::capabilities;
use phira_mp_plus_server::command_registry::runtime_registry;
use phira_mp_plus_server::core_service::openuds;
use phira_mp_plus_server::core_service::state_query;
use phira_mp_plus_server::core_service::{CoreError, CoreService, MethodKind};
use phira_mp_plus_server::openuds::dispatch::{command_catalog_json, dispatch_command};
use phira_mp_plus_server::openuds::session::Session;
use phira_mp_plus_server::server::config::PlusConfig;
use phira_mp_plus_server::server::query::server_state_query_for_host;
use phira_mp_plus_server::server::PlusServerState;
use serde_json::{json, Value};
use std::sync::Arc;

async fn state_with_room() -> (BenchmarkSandbox, Arc<PlusServerState>) {
    let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
        .expect("benchmark sandbox for core service adapter tests");
    let state = Arc::clone(sandbox.state());
    state
        .create_empty_room("parity-room", None, false)
        .await
        .expect("create parity room");
    (sandbox, state)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openuds_readonly_registry_matches_the_dispatch_table() {
    let (_sandbox, state) = state_with_room().await;

    let registry = openuds::readonly_registry(Arc::clone(&state));
    let registered: Vec<(&str, MethodKind)> = registry.registered_methods().collect();
    let expected: Vec<(&str, MethodKind)> = openuds::READONLY_METHODS
        .iter()
        .map(|method| (*method, MethodKind::Query))
        .collect();
    assert_eq!(registered, expected);

    let (session, _rx) = Session::new(64);
    for method in openuds::READONLY_METHODS {
        let response =
            dispatch_command(&session, method, &json!({}), Some("req-table"), &state).await;
        let code = response
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str);
        assert_ne!(
            code,
            Some("UNKNOWN_COMMAND"),
            "{method} is registered but the dispatcher does not recognize it"
        );
    }

    let service: Arc<dyn CoreService> = Arc::new(registry);
    for command in [
        "room.create",
        "room.close",
        "room.kick",
        "player.ban",
        "admin.id_add",
        "ban.add",
        "server.shutdown",
        "cli.execute",
        "broadcast.all",
        "plugin.reload",
    ] {
        assert!(!openuds::is_readonly_method(command));
        let error = service
            .query(command, &[json!({})])
            .await
            .expect_err("mutating commands must not be registered as queries");
        assert!(matches!(error, CoreError::UnknownMethod { .. }));
    }
}

#[tokio::test]
async fn openuds_readonly_commands_keep_their_response_shape() {
    let (_sandbox, state) = state_with_room().await;
    let (session, _rx) = Session::new(64);

    let list = dispatch_command(&session, "room.list", &json!({}), Some("req-list"), &state).await;
    assert_eq!(list["ok"], json!(true));
    assert_eq!(list["id"], json!("req-list"));
    let rooms = list["data"]["rooms"].as_array().expect("rooms array");
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0]["room_id"], json!("parity-room"));
    assert_eq!(list["data"]["total"], json!(1));

    let info = dispatch_command(
        &session,
        "room.info",
        &json!({"room_id": "parity-room"}),
        Some("req-info"),
        &state,
    )
    .await;
    assert_eq!(info["ok"], json!(true));
    assert_eq!(info["data"]["room_id"], json!("parity-room"));
    assert_eq!(info["data"]["hidden"], json!(false));

    let status = dispatch_command(
        &session,
        "server.status",
        &json!({}),
        Some("req-status"),
        &state,
    )
    .await;
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["data"]["server"], json!("Phira-mp+"));
    assert_eq!(status["data"]["running"], json!(true));

    let capabilities_rpc = dispatch_command(
        &session,
        "capabilities",
        &json!({}),
        Some("req-capabilities"),
        &state,
    )
    .await;
    assert_eq!(capabilities_rpc["ok"], json!(true));
    assert_eq!(capabilities_rpc["id"], json!("req-capabilities"));
    assert_eq!(capabilities_rpc["data"], capabilities::catalog_json());

    let commands_rpc = dispatch_command(
        &session,
        "commands",
        &json!({}),
        Some("req-commands"),
        &state,
    )
    .await;
    assert_eq!(commands_rpc["ok"], json!(true));
    assert_eq!(commands_rpc["id"], json!("req-commands"));
    // The benchmark sandbox has an empty command registry: the RPC still
    // returns the catalog envelope.
    assert_eq!(commands_rpc["data"], json!({"commands": []}));

    let error = dispatch_command(
        &session,
        "room.info",
        &json!({"room_id": "missing-room"}),
        Some("req-err"),
        &state,
    )
    .await;
    assert_eq!(error["ok"], json!(false));
    assert_eq!(error["error"]["code"], json!("COMMAND_ERROR"));
    assert_eq!(error["error"]["message"], json!("room not found"));

    let unknown = dispatch_command(
        &session,
        "no.such.command",
        &json!({}),
        Some("req-unknown"),
        &state,
    )
    .await;
    assert_eq!(unknown["ok"], json!(false));
    assert_eq!(unknown["error"]["code"], json!("UNKNOWN_COMMAND"));
}

#[tokio::test]
async fn confirmation_rpcs_are_host_scoped_and_keep_the_response_envelope() {
    use phira_mp_plus_server::confirmation::{
        ConfirmationKind, NewConfirmation, ORIGIN_HOST_ACTION,
    };

    let (_sandbox, state) = state_with_room().await;
    let (session, _rx) = Session::new(64);
    session.set_authenticated();

    let list = dispatch_command(
        &session,
        "confirmation.list",
        &json!({}),
        Some("req-cfm-list"),
        &state,
    )
    .await;
    assert_eq!(list["ok"], json!(true));
    assert_eq!(list["id"], json!("req-cfm-list"));
    assert_eq!(list["data"], json!({"confirmations": [], "count": 0}));

    let created = state
        .confirmations
        .create(NewConfirmation::new(
            ConfirmationKind::HostAction,
            ORIGIN_HOST_ACTION,
            "Host action",
            vec!["Body line".to_string()],
            false,
        ))
        .expect("create confirmation");
    let confirmation = created.confirmation().clone();

    let list = dispatch_command(
        &session,
        "confirmation.list",
        &json!({}),
        Some("req-2"),
        &state,
    )
    .await;
    assert_eq!(list["data"]["count"], json!(1));
    assert_eq!(
        list["data"]["confirmations"][0]["id"],
        json!(confirmation.id)
    );
    assert_eq!(
        list["data"]["confirmations"][0]["kind"],
        json!("host_action")
    );

    // Missing/unknown/expired answers use dedicated error codes, not the
    // generic COMMAND_ERROR.
    let no_id = dispatch_command(
        &session,
        "confirmation.respond",
        &json!({"choice": "confirm"}),
        Some("req-3"),
        &state,
    )
    .await;
    assert_eq!(no_id["ok"], json!(false));
    assert_eq!(no_id["error"]["code"], json!("CONFIRM_INVALID_INPUT"));
    let missing = dispatch_command(
        &session,
        "confirmation.respond",
        &json!({"id": "cfm-missing", "choice": "confirm"}),
        Some("req-4"),
        &state,
    )
    .await;
    assert_eq!(missing["error"]["code"], json!("CONFIRM_NOT_FOUND"));

    let answered = dispatch_command(
        &session,
        "confirmation.respond",
        &json!({"id": confirmation.id, "choice": "confirm"}),
        Some("req-5"),
        &state,
    )
    .await;
    assert_eq!(answered["ok"], json!(true));
    assert_eq!(answered["data"]["status"], json!("approved"));
    assert_eq!(answered["data"]["resolved"], json!(true));

    // The confirmation is listed through the read-only registry/parity path.
    let registry = openuds::readonly_registry(Arc::clone(&state));
    let listed = registry
        .query("confirmation.list", &[json!({})])
        .await
        .expect("confirmation.list must be a read-only query");
    assert_eq!(listed["count"], json!(0));

    // The mutating method must not be registered as a read query.
    let error = registry
        .query(
            "confirmation.respond",
            &[json!({"id": "x", "choice": "confirm"})],
        )
        .await
        .expect_err("confirmation.respond must not be a read-only query");
    assert!(matches!(error, CoreError::UnknownMethod { .. }));

    // An unauthenticated caller cannot list or answer host confirmations.
    let (unauthenticated, _rx) = Session::new(64);
    let denied = dispatch_command(
        &unauthenticated,
        "confirmation.list",
        &json!({}),
        Some("req-6"),
        &state,
    )
    .await;
    assert_eq!(denied["ok"], json!(false));
    assert_eq!(denied["error"]["code"], json!("COMMAND_ERROR"));
}

#[test]
fn commands_catalog_matches_the_runtime_registry() {
    let registry = runtime_registry();
    let catalog = command_catalog_json(&registry);
    let commands = catalog["commands"].as_array().expect("commands array");
    let expected: Vec<&str> = registry.iter().map(|spec| spec.name.as_str()).collect();
    let names: Vec<&str> = commands
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert_eq!(names, expected);
    assert!(
        names.len() >= 50,
        "unexpected command count: {}",
        names.len()
    );
    for command in commands {
        assert!(command["group"].is_string());
        assert!(command["description"].is_string());
        assert!(command["usage"].is_string());
        let audience = command["audience"].as_str().expect("audience string");
        assert!(
            matches!(audience, "primary" | "advanced" | "developer"),
            "unexpected audience: {audience}"
        );
        // `dangerous` is additive: every entry carries a boolean and the
        // original five fields are unchanged.
        assert!(
            command["dangerous"].is_boolean(),
            "missing dangerous flag on {}",
            command["name"]
        );
        let mut keys: Vec<&str> = command
            .as_object()
            .expect("command object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "audience",
                "dangerous",
                "description",
                "group",
                "name",
                "usage"
            ]
        );
    }
    let banlist = commands
        .iter()
        .find(|command| command["name"].as_str() == Some("banlist"))
        .expect("banlist command");
    assert_eq!(banlist["group"], json!("security"));
    assert_eq!(banlist["audience"], json!("primary"));
    assert_eq!(banlist["dangerous"], json!(false));
    let exit = commands
        .iter()
        .find(|command| command["name"].as_str() == Some("exit"))
        .expect("exit command");
    assert_eq!(exit["dangerous"], json!(true));
    let broadcast_user = commands
        .iter()
        .find(|command| command["name"].as_str() == Some("broadcast user"))
        .expect("broadcast user command");
    assert_eq!(broadcast_user["dangerous"], json!(false));
    // The catalog envelope keeps its single `commands` key.
    assert_eq!(
        catalog.as_object().map(|object| object.keys().count()),
        Some(1)
    );
}

#[tokio::test]
async fn wit_state_query_registry_matches_the_readonly_table() {
    let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
        .expect("benchmark sandbox for state query adapter tests");
    let state = Arc::clone(sandbox.state());

    let registry = state_query::readonly_registry(Arc::clone(&state));
    let registered: Vec<(&str, MethodKind)> = registry.registered_methods().collect();
    let expected: Vec<(&str, MethodKind)> = state_query::READONLY_METHODS
        .iter()
        .map(|method| (*method, MethodKind::Query))
        .collect();
    assert_eq!(registered, expected);

    for method in state_query::HOST_READONLY_METHODS {
        assert!(state_query::READONLY_METHODS.contains(method));
        assert!(state_query::is_readonly_method(method));
        assert!(state_query::is_host_readonly_method(method));
    }
    assert!(state_query::is_readonly_method("runtime.status"));
    assert!(!state_query::is_host_readonly_method("runtime.status"));

    let service: Arc<dyn CoreService> = Arc::new(registry);
    for method in [
        "room.kick",
        "room.close",
        "room.create_empty",
        "admin.add",
        "ban.add",
        "cli.execute",
        "send_room_chat",
    ] {
        assert!(!state_query::is_readonly_method(method));
        let error = service
            .query(method, &[])
            .await
            .expect_err("mutating methods must not be registered as queries");
        assert!(matches!(error, CoreError::UnknownMethod { .. }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wit_state_query_registry_serves_every_declared_method() {
    let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
        .expect("benchmark sandbox for state query adapter tests");
    let state = Arc::clone(sandbox.state());
    let service: Arc<dyn CoreService> = state_query::readonly_service(Arc::clone(&state));

    for method in state_query::READONLY_METHODS {
        if let Err(error) = service.query(method, &[]).await {
            let message = error.to_string();
            assert!(
                !message.contains("unknown core service method"),
                "{method} is registered but missing from the registry: {message}"
            );
            assert!(
                !message.contains(&format!("unknown method: {method}")),
                "{method} is registered but the query engine does not handle it: {message}"
            );
        }
    }
}

#[tokio::test]
async fn wit_host_entry_point_routes_readonly_methods_through_the_registry() {
    let (_sandbox, state) = state_with_room().await;

    let rooms = server_state_query_for_host(&state, "rooms.list", &[])
        .expect("rooms.list is allowed by default capabilities");
    let list = rooms.as_array().expect("rooms.list returns an array");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["data"]["id"], json!("parity-room"));

    let snapshot = server_state_query_for_host(&state, "rooms.by_name", &[json!("parity-room")])
        .expect("room snapshot");
    assert_eq!(snapshot["data"]["id"], json!("parity-room"));

    let users = server_state_query_for_host(&state, "users.list", &[]).expect("users.list allowed");
    assert_eq!(users, json!([]));

    let missing = server_state_query_for_host(&state, "rooms.by_name", &[json!("missing-room")])
        .expect_err("missing rooms keep the engine error");
    assert_eq!(missing, "room missing-room not found");

    let denied = server_state_query_for_host(&state, "admin.list", &[])
        .expect_err("admin.list requires capability 'admin'");
    assert_eq!(
        denied,
        "method 'admin.list' requires capability 'admin', which is not in default capabilities"
    );

    let unsupported = server_state_query_for_host(&state, "runtime.status", &[])
        .expect_err("runtime.status is outside the wrapper's read-only set");
    assert_eq!(unsupported, "unknown method: runtime.status");
}

#[tokio::test]
async fn shared_core_service_answers_queries_through_arc() {
    let (_sandbox, state) = state_with_room().await;
    let service: Arc<dyn CoreService> = state_query::readonly_service(Arc::clone(&state));
    let first = Arc::clone(&service);
    let second = Arc::clone(&service);

    let rooms = first.query("rooms.list", &[]).await.expect("rooms.list");
    let users = tokio::spawn(async move { second.query("users.list", &[]).await })
        .await
        .expect("query task")
        .expect("users.list");
    assert_eq!(rooms.as_array().map(|rooms| rooms.len()), Some(1));
    assert_eq!(users, json!([]));
}
