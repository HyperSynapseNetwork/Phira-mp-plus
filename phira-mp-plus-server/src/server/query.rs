//! Server state query dispatch — the sync query engine for CLI, WIT, and Web API.
//!
//! Extracted from the original `server.rs`. These functions are synchronous —
//! they use `spawn_on_runtime` for async operations and `read_lock!` for sync reads.

use crate::server::snapshot::build_snapshot;
use crate::server::PlusServerState;
use phira_mp_plus_server_api as api;
use serde_json::Value;
use std::sync::Arc;

/// Register a plugin HTTP route and report the host's verdict to the caller.
/// Only an accepted registration may produce `{"ok": true}`.
fn register_http_route(
    handle: Option<&api::HttpHandle>,
    plugin: &str,
    path: &str,
    method: Option<&str>,
    handler: api::HttpHandler,
) -> Result<Value, String> {
    let handle = handle.ok_or_else(|| "http not enabled".to_string())?;
    handle
        .register_route_for_plugin(plugin, path, method, handler)
        .map(|()| serde_json::json!({"ok": true, "path": path}))
        .map_err(|err| format!("http.register_route rejected: {err}"))
}

/// Register a plugin SSE stream and report the host's verdict to the caller.
fn register_sse_stream(
    handle: Option<&api::HttpHandle>,
    path: &str,
    plugin: &str,
    event_types: &[String],
) -> Result<Value, String> {
    let handle = handle.ok_or_else(|| "http not enabled".to_string())?;
    handle
        .register_sse_stream(path, plugin, event_types)
        .map(|()| serde_json::json!({"ok": true, "path": path}))
        .map_err(|err| format!("sse.register_stream rejected: {err}"))
}

pub(crate) fn runtime_state_query_timeout() -> std::time::Duration {
    crate::runtime_diagnostics::RUNTIME_STATE_QUERY_TIMEOUT
}

pub(crate) fn spawn_on_runtime<F>(f: F) -> Option<tokio::task::JoinHandle<()>>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        Some(handle.spawn(f))
    } else {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build temp runtime");
            rt.block_on(f);
        });
        None
    }
}

fn parse_sse_stream_registration(args: &[Value]) -> Result<(String, String, Vec<String>), String> {
    if let Some(config) = args.first().and_then(Value::as_object) {
        let path = config
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "path required".to_string())?;
        let plugin = config
            .get("plugin")
            .and_then(Value::as_str)
            .ok_or_else(|| "plugin name required".to_string())?;
        let event_types = config
            .get("event_types")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        return Ok((path.to_string(), plugin.to_string(), event_types));
    }
    Err("sse.register_stream requires json object with path/plugin/event_types".to_string())
}

fn parse_http_route_registration(
    args: &[Value],
) -> Result<(String, String, Option<String>), String> {
    if let Some(config) = args.first().and_then(Value::as_object) {
        let path = config
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "path required".to_string())?;
        let plugin = config
            .get("plugin")
            .and_then(Value::as_str)
            .ok_or_else(|| "plugin name required".to_string())?;
        let method = normalize_http_method_arg(config.get("method"))?;
        return Ok((path.to_string(), plugin.to_string(), method));
    }

    let path = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| "path required".to_string())?;
    let plugin = args
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "plugin name required".to_string())?;
    let method = normalize_http_method_arg(args.get(2))?;
    Ok((path.to_string(), plugin.to_string(), method))
}

fn normalize_http_method_arg(value: Option<&Value>) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(method)) => normalize_http_method(Some(method.as_str())),
        Some(_) => Err("http.register_route method must be a string".to_string()),
    }
}

/// Normalize an optional HTTP method restriction. Empty values mean "any
/// method"; invalid tokens are rejected so a typo cannot silently turn a
/// method-specific route into one that accepts every method.
fn normalize_http_method(method: Option<&str>) -> Result<Option<String>, String> {
    let Some(method) = method.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let method = method.to_ascii_uppercase();
    axum::http::Method::from_bytes(method.as_bytes())
        .map(|parsed| Some(parsed.as_str().to_string()))
        .map_err(|_| format!("invalid HTTP method '{method}'"))
}

/// Existing synchronous query engine behind the state query methods.
///
/// Read-only methods are routed through the core service registry by
/// [`server_state_query_inner`]; the registry handlers call this engine so the
/// result JSON and error strings stay unchanged. Mutating and plugin fallback
/// methods are called here directly.
pub(crate) fn server_state_query_engine(
    state: &Arc<PlusServerState>,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    match method {
        "runtime.status" => {
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let persistence = s.persistence_worker.stats().await;
                let events = s
                    .event_bus
                    .stats(crate::runtime_diagnostics::BENCHMARK_REPORT_RECENT_DEFAULT);
                let commands = s.command_registry.iter().count();
                let room_commands = s.room_commands.stats();
                let phira_http = s.phira_client.stats();
                let _ = tx.send(Ok(serde_json::json!({
                    "runtime": true,
                    "note": "Runtime hardening is active: Session and Room management commands are mailbox-only, Room control state has coherent snapshots, and failed database writes are preserved in a local dead-letter journal. Full Room state ownership and enqueue-before crash-consistent WAL remain migration items.",
                    "commands": {"registered": commands},
                    "event_bus": events,
                    "persistence_worker": persistence, "room_command_gateway": room_commands,
                    "phira_http": phira_http,
                })));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("runtime.status timeout".to_string()))
        }
        "benchmark.reports" => Err("benchmark.reports is no longer available".to_string()),
        "benchmark.latest" => Err("benchmark.latest is no longer available".to_string()),
        "benchmark.history" => Err("benchmark.history is no longer available".to_string()),
        "rooms.history" => {
            let users = crate::read_lock!(state.rooms);
            let rooms_snapshot: Vec<Value> = users.iter().map(|(_, room)| {
                let rounds: Vec<Value> = room.play_history.recent_sync().iter().map(|r| {
                    let results: Vec<Value> = r.results.iter().map(|res| serde_json::json!({
                        "player": res.user_id, "user_name": res.user_name.clone(),
                        "score": res.score, "accuracy": res.accuracy,
                        "perfect": res.perfect, "good": res.good,
                        "bad": res.bad, "miss": res.miss,
                    })).collect();
                    serde_json::json!({"round_id": r.round_id.to_string(), "chart_id": r.chart_id, "chart_name": r.chart_name, "results": results})
                }).collect();
                serde_json::json!({"room_id": room.id.to_string(), "rounds": rounds})
            }).collect();
            Ok(serde_json::json!(rooms_snapshot))
        }
        "room.history" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let rooms = crate::read_lock!(state.rooms);
            let room = rooms
                .values()
                .find(|room| room.id.to_string() == room_id)
                .map(Arc::clone)
                .ok_or_else(|| format!("room {room_id} not found"))?;
            Ok(serde_json::json!({
                "room_id": room.id.to_string(),
                "rounds": crate::server::snapshot::room_history_json(&room),
            }))
        }
        "rooms.chat_history" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let rooms = crate::read_lock!(state.rooms);
            let room = rooms
                .values()
                .find(|room| room.id.to_string() == room_id)
                .map(Arc::clone)
                .ok_or_else(|| format!("room {room_id} not found"))?;
            let messages: Vec<Value> = match room.chat_history.try_read() {
                Ok(history) => history
                    .iter()
                    .filter_map(|msg| match msg {
                        phira_mp_common::Message::Chat { user, content } => {
                            Some(serde_json::json!({
                                "user": user,
                                "content": content,
                            }))
                        }
                        _ => None,
                    })
                    .collect(),
                Err(_) => return Err("chat_history busy".to_string()),
            };
            Ok(serde_json::json!({
                "room_id": room.id.to_string(),
                "messages": messages,
                "count": messages.len(),
            }))
        }
        "persist.events" => {
            let since = args.first().and_then(Value::as_i64).unwrap_or(0);
            let limit = args.get(1).and_then(Value::as_i64).unwrap_or(100);
            let kind = args.get(2).and_then(Value::as_str).map(str::to_string);
            let room_id = args.get(3).and_then(Value::as_str).map(str::to_string);
            let user_id = args
                .get(4)
                .and_then(Value::as_i64)
                .map(|value| value as i32);
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let rows = s
                    .db_manager
                    .query_events(since, limit, kind, room_id, user_id)
                    .await
                    .map(|rows| serde_json::json!(rows));
                let _ = tx.send(rows);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("persist.events timeout".to_string()))
        }
        "persist.rooms" => {
            let since = args.first().and_then(Value::as_i64).unwrap_or(0);
            let limit = args.get(1).and_then(Value::as_i64).unwrap_or(100);
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let rows = s
                    .db_manager
                    .query_room_snapshots(since, limit)
                    .await
                    .map(|rows| serde_json::json!(rows));
                let _ = tx.send(rows);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("persist.rooms timeout".to_string()))
        }
        "persist.touches" => {
            let since = args.first().and_then(Value::as_i64).unwrap_or(0);
            let limit = args.get(1).and_then(Value::as_i64).unwrap_or(100);
            let round = args.get(2).and_then(Value::as_str).map(str::to_string);
            let player = args
                .get(3)
                .and_then(Value::as_i64)
                .map(|value| value as i32);
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let rows = s
                    .db_manager
                    .query_touch_batches(since, limit, round, player)
                    .await
                    .map(|rows| serde_json::json!(rows));
                let _ = tx.send(rows);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("persist.touches timeout".to_string()))
        }
        "persist.judges" => {
            let since = args.first().and_then(Value::as_i64).unwrap_or(0);
            let limit = args.get(1).and_then(Value::as_i64).unwrap_or(100);
            let round = args.get(2).and_then(Value::as_str).map(str::to_string);
            let player = args
                .get(3)
                .and_then(Value::as_i64)
                .map(|value| value as i32);
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let rows = s
                    .db_manager
                    .query_judge_batches(since, limit, round, player)
                    .await
                    .map(|rows| serde_json::json!(rows));
                let _ = tx.send(rows);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("persist.judges timeout".to_string()))
        }
        "persist.playtime" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let row = s.db_manager.get_playtime(user_id).await;
                let value = row
                    .map(|row| {
                        serde_json::json!({
                            "user_id": user_id,
                            "total_secs": row.total_secs,
                            "session_start": row.session_start,
                        })
                    })
                    .unwrap_or(Value::Null);
                let _ = tx.send(Ok(value));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("persist.playtime timeout".to_string()))
        }
        "persist.top_playtime" => {
            let limit = args
                .first()
                .and_then(Value::as_i64)
                .unwrap_or(100)
                .clamp(1, 1000);
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let rows = s.db_manager.top_playtime(limit).await;
                let _ = tx.send(Ok(serde_json::json!(rows)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("persist.top_playtime timeout".to_string()))
        }
        "player.touches" | "player.judges" => {
            Err("player.touches/judges requires async context".to_string())
        }
        _ => server_state_query_dispatch(state, method, args),
    }
}

/// Dispatch a state query method from an inner caller.
///
/// Read-only methods go through the core service registry; mutating and
/// plugin fallback methods keep using the query engine directly.
pub(crate) fn server_state_query_inner(
    state: &Arc<PlusServerState>,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    if crate::core_service::state_query::is_readonly_method(method) {
        return crate::core_service::state_query::query_readonly_sync(state, method, args);
    }
    server_state_query_engine(state, method, args)
}

/// Public wrapper for WIT host feature — includes capability enforcement.
pub fn server_state_query_for_host(
    state: &Arc<PlusServerState>,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    if let Some(required) = crate::wasm_host_helpers::required_capability(method) {
        let defaults = crate::wasm_host_helpers::default_capabilities();
        if !defaults.contains(required) {
            return Err(format!("method '{method}' requires capability '{required}', which is not in default capabilities"));
        }
    }
    if crate::core_service::state_query::is_host_readonly_method(method) {
        return crate::core_service::state_query::query_readonly_sync(state, method, args);
    }
    server_state_query(state, method, args)
}

/// Web API state query dispatch stub.
fn server_state_query(
    state: &Arc<PlusServerState>,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    server_state_query_dispatch(state, method, args)
}

fn server_state_query_dispatch(
    state: &Arc<PlusServerState>,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    match method {
        "rooms.list" => {
            let rooms = crate::read_lock!(state.rooms);
            let list: Vec<Value> = rooms
                .iter()
                .filter(|(_, room)| !room.control_snapshot().hidden)
                .map(|(rid, room)| {
                    let ss = build_snapshot(state, &rid.to_string(), room);
                    serde_json::to_value(ss).unwrap_or_default()
                })
                .collect();
            Ok(serde_json::json!(list))
        }
        "auth.visited_count" | "auth.unique_visitor_count" => {
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let pool = match &s.db_manager {
                    crate::db::DbManager::Pg(p) => p.clone(),
                };
                match sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mp_users")
                    .fetch_one(&pool)
                    .await
                {
                    Ok(count) => {
                        let _ = tx.send(Ok(serde_json::json!(count)));
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("database error: {e}")));
                    }
                }
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("auth.visited_count timeout".to_string()))
        }
        "auth.total_visit_count" => {
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let pool = match &s.db_manager {
                    crate::db::DbManager::Pg(p) => p.clone(),
                };
                match sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mp_user_visits")
                    .fetch_one(&pool)
                    .await
                {
                    Ok(count) => {
                        let _ = tx.send(Ok(serde_json::json!(count)));
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("database error: {e}")));
                    }
                }
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("auth.total_visit_count timeout".to_string()))
        }
        "users.list" => {
            let users = crate::read_lock!(state.users);
            let list = users
                .iter()
                .filter_map(|(user_id, user)| {
                    let binding = user.binding.try_read().ok()?;
                    let session = binding.session.as_ref()?.upgrade()?;
                    Some(serde_json::json!({
                        "id": user_id,
                        "name": session.name(),
                        "online": true,
                    }))
                })
                .collect::<Vec<_>>();
            Ok(serde_json::json!(list))
        }
        "user.is_online" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let users = crate::read_lock!(state.users);
            let online = users.get(&user_id).is_some_and(|user| {
                user.binding
                    .try_read()
                    .ok()
                    .and_then(|binding| binding.session.as_ref().and_then(|weak| weak.upgrade()))
                    .is_some()
            });
            Ok(serde_json::json!(online))
        }
        "user_name" => {
            let user_id = args
                .first()
                .and_then(|v| v.as_i64())
                .map(|v| v as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let users = crate::read_lock!(state.users);
            let user = users.get(&user_id);
            match user {
                Some(user) => {
                    let name = user
                        .binding
                        .try_read()
                        .ok()
                        .and_then(|b| b.session.as_ref().and_then(|w| w.upgrade()))
                        .map(|s| s.name().to_string())
                        .unwrap_or_default();
                    Ok(serde_json::json!({"id": user_id, "name": name}))
                }
                None => Err(format!("user {user_id} not found")),
            }
        }
        "playtime.leaderboard" => {
            let (tx, rx) = std::sync::mpsc::channel();
            spawn_on_runtime(async move {
                let Some(db) = crate::internal_hooks::DB.get() else {
                    let _ = tx.send(Err("database not initialized".to_string()));
                    return;
                };
                let data = db.top_playtime(1000).await;
                let total = data.len();
                let _ = tx.send(Ok(serde_json::json!({
                    "success": true,
                    "data": data,
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                    "total_users": total,
                })));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("playtime.leaderboard timeout".to_string()))
        }
        // 聊天广播不修改房间状态，但通过与其它房间命令相同的 mailbox 串行化，
        // 避免与成员移除/关房交错。
        "send_room_chat" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let message = args
                .get(1)
                .and_then(|v| v.as_str())
                .ok_or_else(|| "message required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            let msg = message.to_string();
            spawn_on_runtime(async move {
                let result = s.room_commands.send_chat(&s, &rid, 0, msg).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|_| Err("send_room_chat timeout".to_string()))
        }
        "rooms.by_name" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let rooms = crate::read_lock!(state.rooms);
            let room = rooms
                .values()
                .find(|room| room.id.to_string() == room_id)
                .ok_or_else(|| format!("room {room_id} not found"))?;
            // Hidden rooms are not exposed through the query/plugin surface.
            if room.control_snapshot().hidden {
                return Err(format!("room {room_id} not found"));
            }
            let snapshot = build_snapshot(state, room_id, room);
            serde_json::to_value(snapshot)
                .map_err(|error| format!("serialize room snapshot: {error}"))
        }
        "rooms.by_user" => {
            let user_id = args
                .first()
                .and_then(|v| v.as_i64())
                .map(|v| v as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let users = crate::read_lock!(state.users);
            let user = users.get(&user_id);
            match user {
                Some(user) => {
                    let room_id = crate::read_lock!(user.room)
                        .as_ref()
                        .map(|r| r.id.to_string());
                    Ok(serde_json::json!({"user_id": user_id, "room_id": room_id}))
                }
                None => Err(format!("user {user_id} not found")),
            }
        }
        "http.register_route" => {
            let (path, plugin_name, method) = parse_http_route_registration(args)?;
            let s = Arc::clone(state);
            let (tx, rx) = std::sync::mpsc::channel();
            spawn_on_runtime(async move {
                let http_handle = s.plugin_manager.http_handle();
                let result = match http_handle {
                    Some(handle) => {
                        let pm = Arc::clone(&s.plugin_manager);
                        let pn = plugin_name.clone();
                        let route_owner = plugin_name;
                        let route_path = path.clone();
                        let route_path_for_closure = route_path.clone();
                        let handler: api::HttpHandler = std::sync::Arc::new(move |body, params| {
                            let mut args: Vec<serde_json::Value> =
                                params.into_iter().map(serde_json::Value::String).collect();
                            if let Some(json_body) = body {
                                args.push(json_body);
                            }
                            let call_result = match tokio::runtime::Handle::try_current() {
                                Ok(handle) => handle.block_on(pm.call_plugin_api(
                                    &pn,
                                    &route_path_for_closure,
                                    args,
                                )),
                                Err(_) => futures::executor::block_on(pm.call_plugin_api(
                                    &pn,
                                    &route_path_for_closure,
                                    args,
                                )),
                            };
                            match call_result {
                                Ok(val) => {
                                    // Plugins cannot set an HTTP status
                                    // directly. A result carrying
                                    // `{"http_status": 4xx|5xx, "error": ...}`
                                    // maps to that status instead of a 200
                                    // with an error body.
                                    // Require an accompanying `error`
                                    // key so business payloads that happen
                                    // to carry a status-like number are not
                                    // converted into HTTP failures.
                                    match val.get("http_status").and_then(serde_json::Value::as_u64)
                                    {
                                        Some(status)
                                            if (400..=599).contains(&status)
                                                && val.get("error").is_some() =>
                                        {
                                            let message = val
                                                .get("error")
                                                .and_then(serde_json::Value::as_str)
                                                .unwrap_or("plugin request failed")
                                                .to_string();
                                            Err((status as u16, message))
                                        }
                                        _ => Ok(val),
                                    }
                                }
                                Err(e) => Err((500, e)),
                            }
                        });
                        register_http_route(
                            Some(&handle),
                            &route_owner,
                            &route_path,
                            method.as_deref(),
                            handler,
                        )
                    }
                    None => Err("http not enabled".to_string()),
                };
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("http.register_route timeout".to_string()))
        }
        "sse.register_stream" => {
            let (path, plugin_name, event_types) = parse_sse_stream_registration(args)?;
            let handle = state.plugin_manager.http_handle();
            register_sse_stream(handle.as_ref(), &path, &plugin_name, &event_types)
        }
        "user.kick" => {
            let uid = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let reason = args
                .get(1)
                .and_then(|v| v.as_str())
                .unwrap_or("kicked by admin")
                .to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let result = crate::server::run_admin_kick_user(&s, uid, &reason).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("user.kick timeout".to_string()))
        }
        "room.kick" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let target_id = args
                .get(1)
                .and_then(|v| v.as_i64())
                .map(|v| v as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            spawn_on_runtime(async move {
                let result = s.room_commands.kick_user(&*s, &rid, target_id).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.kick timeout".to_string()))
        }
        "room.set_host" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let target_id = args.get(1).and_then(|v| v.as_i64()).map(|v| v as i32);
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            spawn_on_runtime(async move {
                let result = s.room_commands.set_host(&*s, &rid, target_id).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_host timeout".to_string()))
        }
        "room.set_lock" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let locked = args
                .get(1)
                .and_then(|v| v.as_bool())
                .ok_or_else(|| "locked (bool) required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            spawn_on_runtime(async move {
                let result = s.room_commands.set_lock(&*s, &rid, locked).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_lock timeout".to_string()))
        }
        "room.set_cycle" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let cycle = args
                .get(1)
                .and_then(|v| v.as_bool())
                .ok_or_else(|| "cycle (bool) required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            spawn_on_runtime(async move {
                let result = s.room_commands.set_cycle(&*s, &rid, cycle).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_cycle timeout".to_string()))
        }
        "room.close" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            spawn_on_runtime(async move {
                let result = s.room_commands.close_room(&*s, &rid).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.close timeout".to_string()))
        }
        // Room creation is the bootstrap path before a mailbox exists: the
        // broadcast bus is built and registered first, then initialized through
        // the gateway (`init_empty_room`). It does not mutate an existing room.
        "room.create_empty" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let endpoint = args.get(1).and_then(|v| v.as_str());
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let rid = room_id.to_string();
            let ep = endpoint.map(|e| e.to_string());
            spawn_on_runtime(async move {
                let result = s.create_empty_room(&rid, ep.clone(), false).await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.create_empty timeout".to_string()))
        }
        "admin.kick_user" => {
            let target_id = args
                .get(0)
                .and_then(|v| v.as_i64())
                .map(|v| v as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let result =
                    crate::server::run_admin_kick_user(&*s, target_id, "kicked via state query")
                        .await;
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("admin.kick_user timeout".to_string()))
        }
        "room.set_hidden" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let hidden = args
                .get(1)
                .and_then(Value::as_bool)
                .ok_or_else(|| "hidden (bool) required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let room_id = room_id.to_string();
            spawn_on_runtime(async move {
                let _ = tx.send(s.room_commands.set_hidden(&s, &room_id, hidden).await);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_hidden timeout".to_string()))
        }
        "room.set_tournament" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let tournament = args
                .get(1)
                .and_then(Value::as_bool)
                .ok_or_else(|| "tournament (bool) required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let room_id = room_id.to_string();
            spawn_on_runtime(async move {
                let _ = tx.send(
                    s.room_commands
                        .set_tournament(&s, &room_id, tournament)
                        .await,
                );
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_tournament timeout".to_string()))
        }
        "room.set_live" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let live = args
                .get(1)
                .and_then(Value::as_bool)
                .ok_or_else(|| "live (bool) required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let room_id = room_id.to_string();
            spawn_on_runtime(async move {
                let _ = tx.send(s.room_commands.set_live(&s, &room_id, live).await);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_live timeout".to_string()))
        }
        "room.set_chart" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let chart_id = args
                .get(1)
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .ok_or_else(|| "chart_id (int) required".to_string())?;
            let chart_name = args
                .get(2)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let room_id = room_id.to_string();
            spawn_on_runtime(async move {
                let chart_name = if chart_name.is_empty() {
                    let fetched = s
                        .phira_client
                        .get_json::<crate::server::Chart>(
                            &s.config.phira_api_endpoint,
                            None,
                            &format!("/chart/{chart_id}"),
                            None,
                            crate::phira_client::PhiraRetryNoticeTarget::Silent,
                            None,
                        )
                        .await;
                    match fetched {
                        Ok(chart) => chart.name,
                        Err(_) => format!("chart_{chart_id}"),
                    }
                } else {
                    chart_name
                };
                let _ = tx.send(
                    s.room_commands
                        .set_chart(&s, &room_id, chart_id, &chart_name, 0, None, None)
                        .await,
                );
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_chart timeout".to_string()))
        }
        "cli.execute" => {
            let command = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "command required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let command = command.to_string();
            spawn_on_runtime(async move {
                let _ = tx.send(crate::cli::execute_cli_once(s, command).await);
            });
            let lines = rx
                .recv_timeout(runtime_state_query_timeout())
                .map_err(|e| format!("cli.execute timeout: {e}"))?;
            Ok(serde_json::json!({ "output": lines }))
        }
        "room.get_phira_api_endpoint" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let room_id = room_id.to_string();
            spawn_on_runtime(async move {
                let _ = tx.send(s.get_room_phira_api_endpoint(&room_id).await);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.get_phira_api_endpoint timeout".to_string()))
        }
        "room.set_phira_api_endpoint" | "room.clear_phira_api_endpoint" => {
            let room_id = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "room_id required".to_string())?;
            let endpoint = if method == "room.clear_phira_api_endpoint" {
                None
            } else {
                args.get(1).and_then(Value::as_str).map(str::to_string)
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            let room_id = room_id.to_string();
            spawn_on_runtime(async move {
                let _ = tx.send(
                    s.room_commands
                        .set_phira_api_endpoint(&s, &room_id, endpoint)
                        .await,
                );
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("room.set_phira_api_endpoint timeout".to_string()))
        }
        "admin.list" => {
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let _ = tx.send(Ok(serde_json::json!(s.admin_id_list().await)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("admin.list timeout".to_string()))
        }
        "admin.check" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let _ = tx.send(Ok(serde_json::json!(s.is_admin_id(user_id).await)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("admin.check timeout".to_string()))
        }
        "admin.add" | "admin.remove" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let add = method == "admin.add";
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let ids = if add {
                    s.add_admin_id(user_id).await
                } else {
                    s.remove_admin_id(user_id).await
                };
                let _ = tx.send(Ok(serde_json::json!(ids)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("admin update timeout".to_string()))
        }
        "admin.set" => {
            let ids = args
                .first()
                .and_then(Value::as_array)
                .ok_or_else(|| "admin id array required".to_string())?
                .iter()
                .filter_map(Value::as_i64)
                .map(|value| value as i32)
                .collect::<Vec<_>>();
            let (tx, rx) = std::sync::mpsc::channel();
            let s = Arc::clone(state);
            spawn_on_runtime(async move {
                let _ = tx.send(Ok(serde_json::json!(s.set_admin_ids(ids).await)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("admin.set timeout".to_string()))
        }
        "ban.list" => {
            let (tx, rx) = std::sync::mpsc::channel();
            let manager = Arc::clone(&state.ban_manager);
            spawn_on_runtime(async move {
                let _ = tx.send(Ok(serde_json::json!(manager.list_banned().await)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("ban.list timeout".to_string()))
        }
        "ban.check" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let manager = Arc::clone(&state.ban_manager);
            spawn_on_runtime(async move {
                let _ = tx.send(Ok(serde_json::json!(manager.is_banned(user_id).await)));
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("ban.check timeout".to_string()))
        }
        "ban.add" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let reason = args
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or("banned by plugin")
                .to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            let manager = Arc::clone(&state.ban_manager);
            let server = Arc::clone(state);
            spawn_on_runtime(async move {
                let result = manager.ban_user(user_id, &reason).await;
                if let Ok(ref normalized) = result {
                    // A plugin ban must take effect immediately, not only on
                    // the next connection attempt.
                    let _ = server.disconnect_banned_user(user_id, normalized).await;
                }
                let result = result.map(
                    |reason| serde_json::json!({"ok": true, "user_id": user_id, "reason": reason}),
                );
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("ban.add timeout".to_string()))
        }
        "ban.remove" => {
            let user_id = args
                .first()
                .and_then(Value::as_i64)
                .map(|value| value as i32)
                .ok_or_else(|| "user_id required".to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let manager = Arc::clone(&state.ban_manager);
            spawn_on_runtime(async move {
                let result = manager
                    .unban_user(user_id)
                    .await
                    .map(|()| serde_json::json!({"ok": true, "user_id": user_id}));
                let _ = tx.send(result);
            });
            rx.recv_timeout(runtime_state_query_timeout())
                .unwrap_or(Err("ban.remove timeout".to_string()))
        }
        _ => {
            // Fall back to registered plugin handlers (unified gateway).
            // Dispatch asynchronously via spawn_on_runtime to avoid blocking
            // the calling thread with block_on on the tokio runtime.
            if let Some(handler) = state.plugin_manager.get_api_handler(method) {
                let handler = handler.clone();
                let method = method.to_string();
                let args = args.to_vec();
                let (tx, rx) = std::sync::mpsc::channel();
                spawn_on_runtime(async move {
                    let _ = tx.send(handler(method, args).await);
                });
                return rx
                    .recv_timeout(runtime_state_query_timeout())
                    .unwrap_or(Err("handler dispatch timeout".to_string()));
            }
            Err(format!("unknown method: {method}"))
        }
    }
}

#[cfg(test)]
mod registration_tests {
    use super::parse_http_route_registration;
    use serde_json::json;

    #[test]
    fn parses_documented_object_form() {
        let args = vec![json!({"path": "/api/hello", "plugin": "my-plugin"})];
        assert_eq!(
            parse_http_route_registration(&args).unwrap(),
            ("/api/hello".to_string(), "my-plugin".to_string(), None)
        );
    }

    #[test]
    fn keeps_positional_form_compatible() {
        let args = vec![json!("/api/hello"), json!("my-plugin")];
        assert_eq!(
            parse_http_route_registration(&args).unwrap(),
            ("/api/hello".to_string(), "my-plugin".to_string(), None)
        );
    }

    #[test]
    fn reads_and_normalizes_object_method() {
        let args = vec![json!({
            "path": "/api/hello",
            "plugin": "my-plugin",
            "method": "post",
        })];
        let (_, _, method) = parse_http_route_registration(&args).unwrap();
        assert_eq!(method.as_deref(), Some("POST"));
    }

    #[test]
    fn reads_legacy_positional_method() {
        let args = vec![json!("/api/hello"), json!("my-plugin"), json!("get")];
        let (_, _, method) = parse_http_route_registration(&args).unwrap();
        assert_eq!(method.as_deref(), Some("GET"));
    }

    #[test]
    fn rejects_invalid_or_non_string_methods() {
        assert!(parse_http_route_registration(&[json!({
            "path": "/api/hello",
            "plugin": "my-plugin",
            "method": "BAD METHOD",
        })])
        .is_err());
        assert!(parse_http_route_registration(&[json!({
            "path": "/api/hello",
            "plugin": "my-plugin",
            "method": 42,
        })])
        .is_err());
    }
}

#[cfg(test)]
mod registration_dispatch_tests {
    use super::{register_http_route, register_sse_stream};
    use crate::plugin_http::{HttpHandleBridge, PluginHttpServer, SseHub};
    use phira_mp_plus_server_api as api;
    use serde_json::json;
    use std::sync::Arc;

    fn server_and_handle() -> (Arc<PluginHttpServer>, api::HttpHandle) {
        let server = Arc::new(PluginHttpServer::new(
            0,
            "127.0.0.1",
            0,
            Arc::new(SseHub::new()),
        ));
        let handle = api::HttpHandle::new(HttpHandleBridge(Arc::clone(&server)));
        (server, handle)
    }

    fn handler() -> api::HttpHandler {
        Arc::new(|_, _| Ok(json!({"ok": true})))
    }

    #[test]
    fn invalid_method_is_returned_as_err_and_installs_no_route() {
        let (server, handle) = server_and_handle();

        let error = register_http_route(
            Some(&handle),
            "plugin-a",
            "/api/x",
            Some("BAD METHOD"),
            handler(),
        )
        .unwrap_err();

        assert!(error.contains("invalid HTTP method"), "{error}");
        assert_eq!(server.route_count(), 0);
    }

    #[test]
    fn successful_route_registration_reports_ok() {
        let (server, handle) = server_and_handle();

        let value =
            register_http_route(Some(&handle), "plugin-a", "/api/x", Some("GET"), handler())
                .unwrap();

        assert_eq!(value, json!({"ok": true, "path": "/api/x"}));
        assert_eq!(server.route_count(), 1);
    }

    #[tokio::test]
    async fn rejected_sse_registration_is_returned_as_err() {
        let (server, handle) = server_and_handle();

        let error = register_sse_stream(Some(&handle), "/api/events", "plugin-a", &[]).unwrap_err();

        assert!(error.contains("reserved"), "{error}");
        assert_eq!(server.sse_stream_count().await, 0);
    }

    #[tokio::test]
    async fn successful_sse_registration_reports_ok() {
        let (server, handle) = server_and_handle();

        let value =
            register_sse_stream(Some(&handle), "/api/rooms/listen", "plugin-a", &[]).unwrap();

        assert_eq!(value, json!({"ok": true, "path": "/api/rooms/listen"}));
        assert_eq!(server.sse_stream_count().await, 1);
    }
}

#[cfg(test)]
mod core_service_query_tests {
    use super::{server_state_query_engine, server_state_query_for_host, server_state_query_inner};
    use crate::benchmark::sandbox::BenchmarkSandbox;
    use crate::core_service::state_query::{
        is_host_readonly_method, is_readonly_method, readonly_registry, readonly_service,
        HOST_READONLY_METHODS, READONLY_METHODS,
    };
    use crate::core_service::{CoreError, CoreRequest, CoreService, MethodKind};
    use crate::server::config::PlusConfig;
    use crate::server::PlusServerState;
    use serde_json::{json, Value};
    use std::sync::Arc;

    async fn state_with_room() -> (BenchmarkSandbox, Arc<PlusServerState>) {
        let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
            .expect("benchmark sandbox for state query tests");
        let state = Arc::clone(sandbox.state());
        state
            .create_empty_room("parity-room", None, false)
            .await
            .expect("create parity room");
        state.admin_ids.write().await.insert(4242);
        (sandbox, state)
    }

    /// Run a query on a plain thread, matching the WIT host's
    /// `ServerStateQuery::call`, which executes outside any Tokio runtime.
    fn run_inner(
        state: &Arc<PlusServerState>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        let state = Arc::clone(state);
        let method = method.to_string();
        let args = args.to_vec();
        std::thread::spawn(move || server_state_query_inner(&state, &method, &args))
            .join()
            .expect("state query thread must finish")
    }

    fn run_engine(
        state: &Arc<PlusServerState>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        let state = Arc::clone(state);
        let method = method.to_string();
        let args = args.to_vec();
        std::thread::spawn(move || server_state_query_engine(&state, &method, &args))
            .join()
            .expect("state query thread must finish")
    }

    fn run_registry(
        state: &Arc<PlusServerState>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        let state = Arc::clone(state);
        let method = method.to_string();
        let args = args.to_vec();
        std::thread::spawn(move || {
            let service = readonly_service(state);
            match futures::executor::block_on(service.query(&method, &args)) {
                Ok(value) => Ok(value),
                Err(error) => Err(crate::core_service::handler_message(error)),
            }
        })
        .join()
        .expect("state query thread must finish")
    }

    #[tokio::test]
    async fn readonly_registry_matches_the_declared_readonly_table() {
        let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
            .expect("benchmark sandbox for state query tests");
        let state = Arc::clone(sandbox.state());

        let registry = readonly_registry(Arc::clone(&state));
        let registered: Vec<(&str, MethodKind)> = registry.registered_methods().collect();
        let expected: Vec<(&str, MethodKind)> = READONLY_METHODS
            .iter()
            .map(|method| (*method, MethodKind::Query))
            .collect();
        assert_eq!(registered, expected);

        for method in HOST_READONLY_METHODS {
            assert!(
                READONLY_METHODS.contains(method),
                "{method} is a host-read-only method but missing from the registry table"
            );
            assert!(is_host_readonly_method(method));
        }
        assert!(is_readonly_method("runtime.status"));
        assert!(!is_host_readonly_method("runtime.status"));

        let service: Arc<dyn CoreService> = Arc::new(registry);
        for method in [
            "room.kick",
            "room.close",
            "room.create_empty",
            "room.set_hidden",
            "admin.add",
            "admin.remove",
            "admin.set",
            "ban.add",
            "ban.remove",
            "cli.execute",
            "send_room_chat",
            "http.register_route",
            "sse.register_stream",
            "user.kick",
        ] {
            assert!(
                !is_readonly_method(method),
                "{method} must stay outside the read-only table"
            );
            let error = service
                .query(method, &[])
                .await
                .expect_err("mutating methods must not be registered as queries");
            assert!(
                matches!(error, CoreError::UnknownMethod { .. }),
                "{method} unexpectedly registered as a query: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn core_registry_and_engine_produce_identical_results() {
        let (_sandbox, state) = state_with_room().await;
        let cases: Vec<(&str, Vec<Value>)> = vec![
            ("rooms.list", vec![]),
            ("rooms.by_name", vec![json!("parity-room")]),
            ("rooms.by_name", vec![json!("missing-room")]),
            ("rooms.by_user", vec![json!(7)]),
            ("rooms.history", vec![]),
            ("room.history", vec![json!("parity-room")]),
            ("rooms.chat_history", vec![json!("parity-room")]),
            ("room.get_phira_api_endpoint", vec![json!("parity-room")]),
            ("users.list", vec![]),
            ("user.is_online", vec![json!(7)]),
            ("user_name", vec![json!(7)]),
            ("admin.list", vec![]),
            ("admin.check", vec![json!(4242)]),
            ("ban.list", vec![]),
            ("ban.check", vec![json!(7)]),
            ("benchmark.reports", vec![]),
            ("benchmark.latest", vec![]),
            ("benchmark.history", vec![]),
            ("player.touches", vec![]),
            ("player.judges", vec![]),
        ];

        for (method, args) in cases {
            let engine = run_engine(&state, method, &args);
            let inner = run_inner(&state, method, &args);
            let registry = run_registry(&state, method, &args);
            assert_eq!(
                inner, engine,
                "inner routing diverged from the engine for {method}"
            );
            assert_eq!(
                registry, engine,
                "registry dispatch diverged from the engine for {method}"
            );
        }

        // Unknown methods keep the engine fallback (including plugin lookup),
        // while the read-only registry itself rejects anything unregistered.
        let engine = run_engine(&state, "no.such.method", &[]);
        assert_eq!(run_inner(&state, "no.such.method", &[]), engine);
        let service = readonly_service(Arc::clone(&state));
        let error = service
            .query("no.such.method", &[])
            .await
            .expect_err("unregistered methods are not served by the registry");
        assert!(matches!(error, CoreError::UnknownMethod { .. }));
    }

    #[tokio::test]
    async fn host_wrapper_keeps_capability_checks_and_accepted_methods() {
        let (_sandbox, state) = state_with_room().await;

        let rooms = server_state_query_for_host(&state, "rooms.list", &[])
            .expect("rooms.list is allowed by default capabilities");
        let list = rooms.as_array().expect("rooms.list returns an array");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["data"]["id"], json!("parity-room"));

        assert_eq!(
            server_state_query_for_host(&state, "users.list", &[]).expect("users.list allowed"),
            json!([])
        );

        let error = server_state_query_for_host(&state, "admin.list", &[])
            .expect_err("admin.list requires capability 'admin'");
        assert_eq!(
            error,
            "method 'admin.list' requires capability 'admin', which is not in default capabilities"
        );

        // Inner-only read-only methods keep the wrapper's historical set.
        let error = server_state_query_for_host(&state, "runtime.status", &[])
            .expect_err("runtime.status was not reachable through the host wrapper");
        assert_eq!(error, "unknown method: runtime.status");

        let error =
            server_state_query_for_host(&state, "room.kick", &[json!("parity-room"), json!(1)])
                .expect_err("room.kick requires capability 'room.manage'");
        assert_eq!(
            error,
            "method 'room.kick' requires capability 'room.manage', which is not in default capabilities"
        );
    }

    #[tokio::test]
    async fn readonly_service_answers_concurrent_queries_through_shared_arc() {
        let (_sandbox, state) = state_with_room().await;
        let service: Arc<dyn CoreService> = readonly_service(Arc::clone(&state));
        let first = Arc::clone(&service);
        let second = Arc::clone(&service);

        let list = tokio::spawn(async move {
            first
                .dispatch(CoreRequest::new("rooms.list", Vec::new()))
                .await
                .expect("shared service dispatches")
                .result
        });
        let users = second
            .query("users.list", &[])
            .await
            .expect("shared service answers queries");
        let list = list.await.expect("dispatch task");

        assert_eq!(list.as_array().map(|rooms| rooms.len()), Some(1));
        assert_eq!(users, json!([]));
    }
}
