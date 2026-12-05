//! Server state query dispatch — the sync query engine for CLI, WIT, and Web API.
//!
//! Extracted from the original `server.rs`. These functions are synchronous —
//! they use `spawn_on_runtime` for async operations and `read_lock!` for sync reads.

use crate::server::snapshot::build_snapshot;
use crate::server::PlusServerState;
use serde_json::Value;
use std::sync::Arc;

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

pub(crate) fn server_state_query_inner(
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
                    .await;
                let _ = tx.send(Ok(serde_json::json!(rows)));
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
                let rows = s.db_manager.query_room_snapshots(since, limit).await;
                let _ = tx.send(Ok(serde_json::json!(rows)));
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
                    .await;
                let _ = tx.send(Ok(serde_json::json!(rows)));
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
                    .await;
                let _ = tx.send(Ok(serde_json::json!(rows)));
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
        // TODO(Phase2-WorkD): send_room_chat bypasses mailbox — directly
        // reads state.rooms and calls room.send(). This is a message broadcast
        // rather than a state mutation, so routing through RoomActorCommand is
        // not strictly required, but mailbox serialization would improve lock
        // ordering. Consider adding a mailbox-based chat dispatch or deprecating
        // this method in favor of plugin-level send_chat.
        "send_room_chat" => {
            let room_id = args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "room_id required".to_string())?;
            let message = args
                .get(1)
                .and_then(|v| v.as_str())
                .ok_or_else(|| "message required".to_string())?;
            let rooms = crate::read_lock!(state.rooms);
            let room = rooms
                .values()
                .find(|r| r.id.to_string() == room_id)
                .ok_or_else(|| format!("room {room_id} not found"))?
                .clone();
            drop(rooms);
            let (tx, rx) = std::sync::mpsc::channel();
            let msg = message.to_string();
            spawn_on_runtime(async move {
                room.send(phira_mp_common::Message::Chat {
                    user: 0,
                    content: msg,
                })
                .await;
                let _ = tx.send(());
            });
            rx.recv_timeout(std::time::Duration::from_secs(5)).ok();
            Ok(serde_json::json!({"ok": true}))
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
                        let handler: phira_mp_plus_server_api::HttpHandler =
                            std::sync::Arc::new(move |body, params| {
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
                                        match val
                                            .get("http_status")
                                            .and_then(serde_json::Value::as_u64)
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
                        handle.register_route_for_plugin(
                            &route_owner,
                            &route_path,
                            method.as_deref(),
                            handler,
                        );
                        Ok(serde_json::json!({"ok": true, "path": &path}))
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
            let Some(handle) = state.plugin_manager.http_handle() else {
                tracing::error!(%path, "sse.register_stream: http not enabled");
                return Err("http not enabled".to_string());
            };
            tracing::info!(%path, plugin = %plugin_name, "sse.register_stream: registering");
            handle.register_sse_stream(&path, &plugin_name, &event_types);
            tracing::info!(%path, "sse.register_stream: done");
            Ok(serde_json::json!({"ok": true, "path": path}))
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
        // TODO(Phase2-WorkD): room.create_empty bypasses gateway — calls
        // s.create_empty_room() directly. No RoomActorCommand::CreateRoom
        // variant exists yet; room creation is fundamentally different from
        // room mutation. Consider adding a mailbox-based create flow once
        // the actor owns the full room lifecycle.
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
