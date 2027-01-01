//! Command dispatch for the OpenUDS API.
//!
//! Receives JSON commands from authenticated sessions and routes them to
//! existing PMP handlers. All commands return a standardized response:
//!
//! ```json
//! {"type":"response","id":"req-uuid","ok":true,"data":{...}}
//! {"type":"response","id":"req-uuid","ok":false,"error":{"code":"ERR_CODE","message":"..."}}
//! ```

use crate::openuds::session::Session;
use crate::server::PlusServerState;
use phira_mp_common::RoomId;
use serde_json::Value;
use std::sync::Arc;

/// Dispatch a parsed command to the appropriate handler.
///
/// `session` is the authenticated session making the request.
/// `command` is the command name (e.g., "room.create", "player.ban").
/// `params` is the parsed parameters object.
/// `req_id` is the optional request ID for correlating responses.
/// `state` is the PMP server state.
pub async fn dispatch_command(
    session: &Session,
    command: &str,
    params: &Value,
    req_id: Option<&str>,
    state: &Arc<PlusServerState>,
) -> Value {
    // 记录 OpenUDS 输入到历史（供面板 `logs.input` 查询；只记方法名，避免泄露参数）。
    crate::history::record_input("openuds", command);
    // Host confirmations are only reachable from an authenticated host
    // session. The OpenUDS server already authenticates before dispatch; this
    // guard keeps direct/in-process callers on the same boundary.
    if command.starts_with("confirmation.") && !session.is_authenticated() {
        return Session::error_response(
            req_id,
            "COMMAND_ERROR",
            "authentication required for confirmation commands",
        );
    }
    if command == "confirmation.respond" {
        return match cmd_confirmation_respond(state, params).await {
            Ok(data) => Session::success_response(req_id, data),
            Err(error) => Session::error_response(req_id, error.code(), &error.to_string()),
        };
    }
    // Read-only commands are served by the core service registry; mutating
    // commands keep the direct command dispatch below.
    let result = if crate::core_service::openuds::is_readonly_method(command) {
        crate::core_service::openuds::query_readonly(state, command, params).await
    } else {
        match command {
            // ── Room commands ──────────────────────────────────────────
            "room.create" => cmd_room_create(state, params).await,
            "room.close" => cmd_room_close(state, params).await,
            "room.start" => cmd_room_start(state, params).await,
            "room.cancel_start" => cmd_room_cancel_start(state, params).await,
            "room.ready" => cmd_room_ready(state, params).await,
            "room.lock" => cmd_room_lock(state, params).await,
            "room.cycle" => cmd_room_cycle(state, params).await,
            "room.set_host" => cmd_room_set_host(state, params).await,
            "room.set_tournament" => cmd_room_set_tournament(state, params).await,
            "room.set_live" => cmd_room_set_live(state, params).await,
            "room.set_chart" => cmd_room_set_chart(state, params).await,
            "room.kick" => cmd_room_kick(state, params).await,
            "room.force_move" => cmd_room_force_move(state, params).await,
            "room.chat_send" => cmd_room_chat_send(state, params).await,
            "room.set_hidden" => cmd_room_set_hidden(state, params).await,
            "room.set_persistent" => cmd_room_set_persistent(state, params).await,
            "room.set_degraded" => cmd_room_set_degraded(state, params).await,
            "room.set_api_endpoint" => cmd_room_set_api_endpoint(state, params).await,
            "room.ban" => cmd_room_ban(state, params).await,
            "room.unban" => cmd_room_unban(state, params).await,
            "room.whitelist_add" => cmd_room_whitelist_add(state, params).await,
            "room.whitelist_remove" => cmd_room_whitelist_remove(state, params).await,

            // ── Player commands ────────────────────────────────────────
            "player.ban" => cmd_player_ban(state, params).await,
            "player.unban" => cmd_player_unban(state, params).await,
            "player.ban_ip" => cmd_player_ban_ip(state, params).await,
            "player.unban_ip" => cmd_player_unban_ip(state, params).await,
            "player.kick" => cmd_player_kick(state, params).await,

            // ── Admin / users ─────────────────────────────────────────
            "admin.id_add" => cmd_admin_id_add(state, params).await,
            "admin.id_remove" => cmd_admin_id_remove(state, params).await,
            "admin.id_set" => cmd_admin_id_set(state, params).await,

            // ── Server commands ────────────────────────────────────────
            "server.config_reload" => cmd_server_config_reload(state).await,
            "server.shutdown" => cmd_server_shutdown(state).await,
            "server.roomcreation" => cmd_server_roomcreation(state, params).await,
            "cli.execute" => cmd_cli_execute(state, params).await,

            // ── Broadcast commands ─────────────────────────────────────
            "broadcast.all" => cmd_broadcast_all(state, params).await,
            "broadcast.room" => cmd_broadcast_room(state, params).await,
            "broadcast.user" => cmd_broadcast_user(state, params).await,

            // ── Plugin commands ────────────────────────────────────────
            "plugin.enable" => cmd_plugin_enable(state, params).await,
            "plugin.disable" => cmd_plugin_disable(state, params).await,
            "plugin.reload" => cmd_plugin_reload(state).await,
            "plugin.remove" => cmd_plugin_remove(state, params).await,
            "plugin.call" => cmd_plugin_call(state, params).await,

            // ── Subscription commands (handled by session) ────────────
            "subscribe" | "unsubscribe" | "subscribe_stream" => {
                // These are handled in the session reader loop, not here.
                Ok(Value::Null)
            }

            _ => {
                return Session::error_response(
                    req_id,
                    "UNKNOWN_COMMAND",
                    &format!("unknown command: {command}"),
                );
            }
        }
    };

    match result {
        Ok(data) => Session::success_response(req_id, data),
        Err(e) => Session::error_response(req_id, "COMMAND_ERROR", &e),
    }
}

/// Read a required integer parameter that must fit in `i32`.
///
/// JSON numbers arrive as `i64`/`u64`; casting them with `as i32` silently
/// wraps out-of-range values into a different id. Parameter parsing therefore
/// rejects anything that does not fit instead of truncating.
fn param_i32(params: &Value, key: &str) -> Result<i32, String> {
    let value = params.get(key).ok_or_else(|| format!("{key} required"))?;
    let raw = value
        .as_i64()
        .ok_or_else(|| format!("{key} must be an integer"))?;
    i32::try_from(raw).map_err(|_| format!("{key} is out of range: {raw}"))
}

/// Read an optional integer parameter. `null` or an absent key means "not
/// provided"; a present but non-integer or out-of-range value is a parameter
/// error rather than a silent fallback.
fn param_i32_opt(params: &Value, key: &str) -> Result<Option<i32>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => param_i32(params, key).map(Some),
    }
}

/// Read an optional list of `i32` parameters, rejecting out-of-range entries.
fn param_i32_list(params: &Value, key: &str) -> Result<Vec<i32>, String> {
    let Some(values) = params.get(key).and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    values
        .iter()
        .map(|value| {
            let raw = value
                .as_i64()
                .ok_or_else(|| format!("{key} entries must be integers"))?;
            i32::try_from(raw).map_err(|_| format!("{key} entry is out of range: {raw}"))
        })
        .collect()
}

// ════════════════════════════════════════════════════════════════════
// Room Commands
// ════════════════════════════════════════════════════════════════════

async fn cmd_room_create(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let endpoint = params.get("endpoint").and_then(Value::as_str);
    let persistent_empty = params
        .get("persistent_empty")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    state
        .create_empty_room(room_id, endpoint.map(String::from), persistent_empty)
        .await
}

async fn cmd_room_close(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    state.room_commands.close_room(state, room_id).await
}

async fn cmd_room_start(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    state.room_commands.start_room(state, room_id).await
}

async fn cmd_room_cancel_start(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    state.room_commands.cancel_start(state, room_id).await
}

async fn cmd_room_ready(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let admin_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    state
        .room_commands
        .set_ready(state, room_id, user_id, admin_deadline, None)
        .await
}

async fn cmd_room_lock(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let locked = params
        .get("locked")
        .and_then(Value::as_bool)
        .ok_or_else(|| "locked (bool) required".to_string())?;
    state.room_commands.set_lock(state, room_id, locked).await
}

async fn cmd_room_cycle(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let cycle = params
        .get("cycle")
        .and_then(Value::as_bool)
        .ok_or_else(|| "cycle (bool) required".to_string())?;
    state.room_commands.set_cycle(state, room_id, cycle).await
}

async fn cmd_room_set_tournament(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let tournament = params
        .get("tournament")
        .and_then(Value::as_bool)
        .ok_or_else(|| "tournament (bool) required".to_string())?;
    state
        .room_commands
        .set_tournament(state, room_id, tournament)
        .await
}

async fn cmd_room_set_live(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let live = params
        .get("live")
        .and_then(Value::as_bool)
        .ok_or_else(|| "live (bool) required".to_string())?;
    state.room_commands.set_live(state, room_id, live).await
}

async fn cmd_room_set_chart(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let chart_id = param_i32(params, "chart_id")?;
    // chart_name 可选；缺省时从 Phira API 拉取（与 CLI room set chart-id 一致）。
    let chart_name = match params.get("chart_name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => {
            let fetched = state
                .phira_client
                .get_json::<crate::server::Chart>(
                    &state.config.phira_api_endpoint,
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
        }
    };
    state
        .room_commands
        .set_chart(state, room_id, chart_id, &chart_name, 0, None, None)
        .await
}

async fn cmd_room_set_host(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let host_id = param_i32_opt(params, "host_id")?;
    state.room_commands.set_host(state, room_id, host_id).await
}

async fn cmd_room_kick(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    state.room_commands.kick_user(state, room_id, user_id).await
}

async fn cmd_room_force_move(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let monitor = params
        .get("monitor")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    state
        .force_move_user_to_room(room_id, user_id, monitor)
        .await
}

pub(crate) async fn cmd_room_info(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let room = resolve_room(state, room_id).await?;
    let rid = room.id.to_string();

    let control = room.control_snapshot();
    let actor_snap = state.room_snapshot(&rid);
    let (users_data, monitors_data) = {
        let users: Vec<_> = room
            .users()
            .await
            .into_iter()
            .map(|u| {
                serde_json::json!({
                    "id": u.id,
                    "name": u.name,
                    "online": true,
                })
            })
            .collect();
        let monitors: Vec<_> = room
            .monitors()
            .await
            .into_iter()
            .map(|u| {
                serde_json::json!({
                    "id": u.id,
                    "name": u.name,
                })
            })
            .collect();
        (users, monitors)
    };

    let chart_info = actor_snap.as_ref().and_then(|s| s.chart);
    let chart_duration_state = actor_snap
        .as_ref()
        .map(|s| s.chart_duration_state.as_str())
        .unwrap_or("pending");
    let chart_duration_secs = actor_snap.as_ref().and_then(|s| s.chart_duration_secs);
    let state_str = actor_snap
        .as_ref()
        .map(|s| format!("{:?}", s.stripped))
        .unwrap_or_else(|| "unknown".to_string());

    Ok(serde_json::json!({
        "room_id": rid,
        "uuid": room.uuid.to_string(),
        "created_at": room.created_at,
        "locked": control.locked,
        "cycle": control.cycle,
        "tournament": control.tournament,
        "hidden": control.hidden,
        "live": room.is_live(),
        "persistent_empty": control.persistent_empty,
        "host_id": control.host_id,
        "system_host": control.system_host,
        "max_users": control.max_users,
        "chart_id": chart_info,
        "chart_duration_secs": chart_duration_secs,
        "chart_duration_state": chart_duration_state,
        "state": state_str,
        "phira_api_endpoint_override": control.phira_api_endpoint,
        "users": users_data,
        "monitors": monitors_data,
        "player_count": users_data.len(),
        "monitor_count": monitors_data.len(),
    }))
}

pub(crate) async fn cmd_room_history(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let rid: RoomId = room_id
        .to_string()
        .try_into()
        .map_err(|_| "invalid room_id".to_string())?;

    let room = {
        let rooms = state.rooms.read().await;
        rooms
            .get(&rid)
            .map(Arc::clone)
            .ok_or_else(|| "room not found".to_string())?
    };

    Ok(serde_json::json!({
        "room_id": rid.to_string(),
        "rounds": crate::server::snapshot::room_history_json(&room),
    }))
}

/// `room.chat_history` — 读取房间聊天历史缓存（最近 `chat_history_limit` 条 Chat 消息）。
pub(crate) async fn cmd_room_chat_history(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let rid: RoomId = room_id
        .to_string()
        .try_into()
        .map_err(|_| "invalid room_id".to_string())?;

    let room = {
        let rooms = state.rooms.read().await;
        rooms
            .get(&rid)
            .map(Arc::clone)
            .ok_or_else(|| "room not found".to_string())?
    };

    let history = room.chat_history.read().await;
    let messages: Vec<Value> = history
        .iter()
        .filter_map(|msg| match msg {
            phira_mp_common::Message::Chat { user, content } => Some(serde_json::json!({
                "user": user,
                "content": content,
            })),
            _ => None,
        })
        .collect();

    Ok(serde_json::json!({
        "room_id": rid.to_string(),
        "messages": messages,
        "count": messages.len(),
    }))
}

/// `room.chat_send` — 以房间内真实玩家身份发送聊天（复用 `Room::send_as`）。
///
/// `user_id` 必须是该房间**当前在线**的真实玩家：从 `room.users()`（在线玩家，
/// 不含观战/离线/跨房）解析，伪造者不在名单内即拒绝——禁止跨房/离线伪造。
/// 发送行为与真实玩家聊天一致：持久化 + `send_as` 广播 + 运行时事件。
async fn cmd_room_chat_send(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| "content required".to_string())?;

    let room = resolve_room(state, room_id).await?;

    // 真实玩家校验：必须是该房间当前在线的玩家（非观战、非跨房、非离线）。
    let user = room
        .users()
        .await
        .into_iter()
        .find(|u| u.id == user_id)
        .ok_or_else(|| "user_id is not a real player in this room".to_string())?;

    // 与真实玩家聊天路径一致：best-effort 持久化 + send_as 广播 + 运行时事件。
    if let Err(e) = state
        .persistence_worker
        .enqueue(crate::persistence::message::PersistenceEvent::server_event(
            "chat.message",
            serde_json::json!({
                "room_id": room.id.to_string(),
                "user_id": user.id,
                "user_name": user.name.clone(),
                "message": content,
            }),
        ))
        .await
    {
        tracing::warn!(user = user.id, kind = %e.kind(), "room.chat_send persistence enqueue failed");
    }
    room.send_as(&user, content.to_string()).await;
    state.publish_runtime_event(crate::event_bus::MpEvent::ChatMessage {
        room_id: Some(room.id.clone()),
        user_id: user.id,
    });

    Ok(serde_json::json!({ "ok": true, "room_id": room_id, "user_id": user_id }))
}

/// 解析 `room_id` 并克隆房间 Arc。
async fn resolve_room(
    state: &Arc<PlusServerState>,
    room_id: &str,
) -> Result<Arc<crate::room::Room>, String> {
    // 1. Exact short `RoomId` lookup first (OpenUDS commands use the short id).
    if let Ok(rid) = RoomId::try_from(room_id.to_string()) {
        let rooms = state.rooms.read().await;
        if let Some(room) = rooms.get(&rid) {
            return Ok(Arc::clone(room));
        }
    }
    // 2. Fallback: Panel navigates with the room UUID, so resolve by uuid too.
    let rooms = state.rooms.read().await;
    for room in rooms.values() {
        if room.uuid.to_string() == room_id {
            return Ok(Arc::clone(room));
        }
    }
    Err("room not found".to_string())
}

/// `room.uuid` — 房间 UUID。
pub(crate) async fn cmd_room_uuid(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let room = resolve_room(state, room_id).await?;
    Ok(serde_json::json!({"room_id": room.id.to_string(), "uuid": room.uuid.to_string()}))
}

/// `room.rounds` — 房间轮次列表（含轮次 UUID）。
pub(crate) async fn cmd_room_rounds(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let room = resolve_room(state, room_id).await?;
    let rounds: Vec<Value> = room
        .play_history
        .recent_sync()
        .iter()
        .map(|r| {
            serde_json::json!({
                "round_id": r.round_id.to_string(),
                "chart_id": r.chart_id,
                "chart_name": r.chart_name,
            })
        })
        .collect();
    Ok(serde_json::json!({"room_id": room.id.to_string(), "rounds": rounds}))
}

/// `room.round` — 按轮次 UUID 查单轮详情。
pub(crate) async fn cmd_room_round(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let round_id = params
        .get("round_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "round_id required".to_string())?;
    let room = resolve_room(state, room_id).await?;
    let round = room
        .play_history
        .recent_sync()
        .into_iter()
        .find(|r| r.round_id.to_string() == round_id)
        .ok_or_else(|| format!("round {round_id} not found"))?;
    let results: Vec<Value> = round
        .results
        .iter()
        .map(|res| {
            serde_json::json!({
                "player": res.user_id,
                "user_name": res.user_name,
                "score": res.score,
                "accuracy": res.accuracy,
                "perfect": res.perfect, "good": res.good, "bad": res.bad, "miss": res.miss,
                "max_combo": res.max_combo,
                "full_combo": res.full_combo,
                "aborted": res.aborted,
            })
        })
        .collect();
    Ok(serde_json::json!({
        "room_id": room.id.to_string(),
        "round_id": round.round_id.to_string(),
        "chart_id": round.chart_id,
        "chart_name": round.chart_name,
        "results": results,
    }))
}

/// `room.set_hidden` — 隐藏/公开房间。
async fn cmd_room_set_hidden(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let hidden = params
        .get("hidden")
        .and_then(Value::as_bool)
        .ok_or_else(|| "hidden (bool) required".to_string())?;
    state.room_commands.set_hidden(state, room_id, hidden).await
}

/// `room.set_persistent` — 持久空房间开关。
async fn cmd_room_set_persistent(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let persistent = params
        .get("persistent")
        .and_then(Value::as_bool)
        .ok_or_else(|| "persistent (bool) required".to_string())?;
    state
        .room_commands
        .set_persistent_empty(state, room_id, persistent)
        .await
}

/// `room.set_degraded` — 清除房间持久化降级标志。
async fn cmd_room_set_degraded(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let degraded = params
        .get("degraded")
        .and_then(Value::as_bool)
        .ok_or_else(|| "degraded (bool) required".to_string())?;
    state
        .room_commands
        .set_degraded(state, room_id, degraded)
        .await
}

/// `room.set_api_endpoint` — 设置房间 Phira API 端点。
async fn cmd_room_set_api_endpoint(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let endpoint = params
        .get("endpoint")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    state
        .room_commands
        .set_phira_api_endpoint(state, room_id, endpoint)
        .await
}

/// `room.ban` — 房间黑名单封禁（按房间名解析 UUID）。
async fn cmd_room_ban(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let room = resolve_room(state, room_id).await?;
    state
        .ban_manager
        .room_ban_user(&room.uuid.to_string(), user_id, &reason)
        .await?;
    // A room ban must take effect immediately: remove the user from the room
    // (the session stays connected and may join other rooms).
    let _ = state
        .room_commands
        .remove_user(state, &room.id.to_string(), user_id, None, None)
        .await;
    Ok(serde_json::json!({"ok": true, "room_id": room_id, "user_id": user_id}))
}

/// `room.unban` — 房间黑名单解封。
async fn cmd_room_unban(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let room = resolve_room(state, room_id).await?;
    state
        .ban_manager
        .room_unban_user(&room.uuid.to_string(), user_id)
        .await?;
    Ok(serde_json::json!({"ok": true, "room_id": room_id, "user_id": user_id}))
}

/// `room.banlist` — 房间黑名单列表。
pub(crate) async fn cmd_room_banlist(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let room = resolve_room(state, room_id).await?;
    let bans: Vec<Value> = state
        .ban_manager
        .list_room_bans(&room.uuid.to_string())
        .await
        .iter()
        .map(|b| {
            serde_json::json!({
                "user_id": b.user_id, "reason": b.reason, "banned_at": b.banned_at,
            })
        })
        .collect();
    Ok(serde_json::json!({"room_id": room_id, "bans": bans}))
}

/// `room.whitelist` — 房间白名单列表。
pub(crate) async fn cmd_room_whitelist(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let room = resolve_room(state, room_id).await?;
    let list = state
        .ban_manager
        .room_whitelist(&room.uuid.to_string())
        .await;
    Ok(serde_json::json!({"room_id": room_id, "whitelist": list}))
}

/// `room.whitelist_add` — 白名单添加用户。
async fn cmd_room_whitelist_add(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let room = resolve_room(state, room_id).await?;
    state
        .ban_manager
        .whitelist_add_user(&room.uuid.to_string(), user_id)
        .await?;
    Ok(serde_json::json!({"ok": true, "room_id": room_id, "user_id": user_id}))
}

/// `room.whitelist_remove` — 白名单移除用户。
async fn cmd_room_whitelist_remove(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let user_id = param_i32(params, "user_id")?;
    let room = resolve_room(state, room_id).await?;
    state
        .ban_manager
        .whitelist_remove_user(&room.uuid.to_string(), user_id)
        .await?;
    Ok(serde_json::json!({"ok": true, "room_id": room_id, "user_id": user_id}))
}

pub(crate) async fn cmd_room_list(
    state: &Arc<PlusServerState>,
    _params: &Value,
) -> Result<Value, String> {
    // Collect room references first, then query each outside the lock
    let rooms: Vec<Arc<crate::room::Room>> = {
        let rooms_guard = state.rooms.read().await;
        rooms_guard.values().map(Arc::clone).collect()
    };

    let mut list = Vec::with_capacity(rooms.len());
    for room in &rooms {
        let control = room.control_snapshot();
        let actor = state.room_snapshot(&room.id.to_string());
        let chart_duration_state = actor
            .as_ref()
            .map(|snapshot| snapshot.chart_duration_state.as_str())
            .unwrap_or("pending");
        let chart_duration_secs = actor
            .as_ref()
            .and_then(|snapshot| snapshot.chart_duration_secs);
        let user_count = room.users().await.len();
        let monitor_count = room.monitors().await.len();
        list.push(serde_json::json!({
            "room_id": room.id.to_string(),
            "uuid": room.uuid.to_string(),
            "host_id": control.host_id,
            "chart_id": actor.as_ref().and_then(|snapshot| snapshot.chart),
            "chart_name": actor.as_ref().and_then(|snapshot| snapshot.chart_name.clone()),
            "chart_duration_secs": chart_duration_secs,
            "chart_duration_state": chart_duration_state,
            "state": actor.as_ref().map(|snapshot| snapshot.stripped),
            "max_users": control.max_users,
            "locked": control.locked,
            "cycle": control.cycle,
            "hidden": control.hidden,
            "player_count": user_count,
            "monitor_count": monitor_count,
            "persistent_empty": control.persistent_empty,
            "live": room.is_live(),
        }));
    }
    Ok(serde_json::json!({"rooms": list, "total": list.len()}))
}

// ════════════════════════════════════════════════════════════════════
// Player Commands
// ════════════════════════════════════════════════════════════════════

async fn cmd_player_ban(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("banned via OpenUDS");
    let reason_str = state.ban_manager.ban_user(user_id, reason).await?;
    let _ = state.disconnect_banned_user(user_id, &reason_str).await;
    Ok(serde_json::json!({"user_id": user_id, "reason": reason_str}))
}

async fn cmd_player_unban(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    state.ban_manager.unban_user(user_id).await?;
    Ok(serde_json::json!({"user_id": user_id}))
}

pub(crate) async fn cmd_player_banlist(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let bans = state.ban_manager.list_banned().await;
    Ok(serde_json::json!({"bans": bans}))
}

async fn cmd_player_ban_ip(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let target = params
        .get("target")
        .or_else(|| params.get("user_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| "target (user_id or IP) required".to_string())?;
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("banned via OpenUDS");

    // Try parsing as IP address first
    if let Ok(ip) = target.parse::<std::net::IpAddr>() {
        state.ban_manager.ban_ip(ip, reason).await?;
        let kicked = state.disconnect_ip_banned(ip, reason).await;
        Ok(serde_json::json!({"ip": target, "reason": reason, "kicked": kicked}))
    } else if let Ok(user_id) = target.parse::<i32>() {
        // Treat as user_id, ban all their IPs
        let db = &state.db_manager;
        let crate::db::DbManager::Pg(pool) = db;
        let count = state.ban_manager.ban_user_ips(user_id, reason, pool).await;
        let disconnected = if count > 0 {
            state.disconnect_banned_user(user_id, reason).await
        } else {
            false
        };
        Ok(serde_json::json!({
            "user_id": user_id,
            "banned_ips": count,
            "disconnected": disconnected,
            "reason": reason
        }))
    } else {
        Err("target must be a valid IP address or user ID".to_string())
    }
}

async fn cmd_player_unban_ip(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let ip_str = params
        .get("ip")
        .and_then(Value::as_str)
        .ok_or_else(|| "ip required".to_string())?;
    let ip: std::net::IpAddr = ip_str
        .parse()
        .map_err(|_| format!("invalid IP address: {ip_str}"))?;
    state.ban_manager.unban_ip(ip).await?;
    Ok(serde_json::json!({"ip": ip_str}))
}

pub(crate) async fn cmd_player_ip_history(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    let db = &state.db_manager;
    let crate::db::DbManager::Pg(pool) = db;
    let history = state.ban_manager.user_ip_history(user_id, pool).await;
    Ok(serde_json::json!({"user_id": user_id, "ip_history": history}))
}

pub(crate) async fn cmd_player_info(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;

    let users = state.users.read().await;
    let user = users.get(&user_id).map(Arc::clone);
    drop(users);

    match user {
        Some(user) => {
            let room_id = user.room.read().await.as_ref().map(|r| r.id.to_string());
            let is_banned = state.ban_manager.is_banned(user_id).await;
            Ok(serde_json::json!({
                "user_id": user_id,
                "name": user.name,
                "online": true,
                "room_id": room_id,
                "banned": is_banned,
            }))
        }
        None => {
            let is_banned = state.ban_manager.is_banned(user_id).await;
            Ok(serde_json::json!({
                "user_id": user_id,
                "online": false,
                "banned": is_banned,
            }))
        }
    }
}

async fn cmd_player_kick(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("kicked via OpenUDS");
    crate::server::run_admin_kick_user(state, user_id, reason).await
}

/// `admin.id_list` — 管理员 ID 列表。
pub(crate) async fn cmd_admin_id_list(
    state: &Arc<PlusServerState>,
    _params: &Value,
) -> Result<Value, String> {
    let mut ids: Vec<i32> = state.admin_ids.read().await.iter().copied().collect();
    ids.sort_unstable();
    Ok(serde_json::json!({ "admin_ids": ids }))
}

/// `admin.id_add` — 添加管理员 ID。
async fn cmd_admin_id_add(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    let ids = state.add_admin_id(user_id).await;
    Ok(serde_json::json!({ "admin_ids": ids }))
}

/// `admin.id_remove` — 移除管理员 ID。
async fn cmd_admin_id_remove(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    let ids = state.remove_admin_id(user_id).await;
    Ok(serde_json::json!({ "admin_ids": ids }))
}

/// `admin.id_set` — 整体设置管理员 ID 列表。
async fn cmd_admin_id_set(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let ids: Vec<i32> = param_i32_list(params, "user_ids")?;
    let ids = state.set_admin_ids(ids).await;
    Ok(serde_json::json!({ "admin_ids": ids }))
}

/// `users.list` — 在线用户列表（id>0 真实玩家）。
pub(crate) async fn cmd_users_list(
    state: &Arc<PlusServerState>,
    _params: &Value,
) -> Result<Value, String> {
    let users = state.users.read().await;
    let list: Vec<Value> = users
        .iter()
        .filter(|(_, user)| user.id > 0)
        .map(|(user_id, user)| {
            serde_json::json!({
                "user_id": user_id,
                "name": user.name,
                "online": true,
            })
        })
        .collect();
    Ok(serde_json::json!({ "users": list }))
}

// ════════════════════════════════════════════════════════════════════
// Server Commands
// ════════════════════════════════════════════════════════════════════

/// `cli.execute` — 执行任意管理 CLI 命令（复用管理控制台命令路径）。
/// 供 PPB / 外部工具程序化跑 CLI（如 `rooms`、`room set ...`、`config reload`）。
async fn cmd_cli_execute(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "command (string) required".to_string())?;
    let lines = crate::cli::execute_cli_once(Arc::clone(state), command.to_string()).await;
    Ok(serde_json::json!({ "output": lines }))
}

pub(crate) async fn cmd_server_stats(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let user_count = state
        .users
        .read()
        .await
        .values()
        .filter(|user| user.id > 0)
        .count();
    let room_count = state.rooms.read().await.len();
    let session_count = state.sessions.read().await.len();
    let plugin_count = state.plugin_manager.list_plugins().await.len();

    Ok(serde_json::json!({
        "users_online": user_count,
        "active_rooms": room_count,
        "active_sessions": session_count,
        "loaded_plugins": plugin_count,
        "port": state.config.port,
        "http_port": state.config.http_port,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "server_name": state.config.server_name.clone().unwrap_or_default(),
    }))
}

pub(crate) async fn cmd_server_status(state: &Arc<PlusServerState>) -> Result<Value, String> {
    Ok(serde_json::json!({
        "server": "Phira-mp+",
        "version": env!("CARGO_PKG_VERSION"),
        "running": !state.shutting_down.load(std::sync::atomic::Ordering::Acquire),
        "port": state.config.port,
        "http_port": state.config.http_port,
        "server_name": state.config.server_name.clone().unwrap_or_default(),
    }))
}

/// Build the console command catalog served by the `commands` RPC.
///
/// The catalog comes from the daemon's [`CommandRegistry`] and is sorted by
/// command name. Each entry carries `name`, `group`, `description`, `usage`,
/// `audience` (`primary` / `advanced` / `developer`) and the additive
/// `dangerous` flag that tells clients to confirm before running the command.
///
/// [`CommandRegistry`]: crate::command_registry::CommandRegistry
pub fn command_catalog_json(registry: &crate::command_registry::CommandRegistry) -> Value {
    let mut specs: Vec<_> = registry.iter().collect();
    specs.sort_by(|left, right| left.name.cmp(&right.name));
    let mut commands = Vec::new();
    for spec in specs {
        commands.push(serde_json::json!({
            "name": spec.name,
            "group": spec.group,
            "description": spec.description,
            "usage": spec.usage,
            "audience": spec.audience.as_str(),
            "dangerous": spec.dangerous,
        }));
    }
    serde_json::json!({ "commands": commands })
}

/// `commands` — daemon console command catalog (read-only).
pub(crate) async fn cmd_commands(state: &Arc<PlusServerState>) -> Result<Value, String> {
    Ok(command_catalog_json(&state.command_registry))
}

/// `confirmation.list` — pending host confirmations (read-only).
pub(crate) async fn cmd_confirmation_list(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let confirmations = state
        .confirmations
        .list()
        .map_err(|error| error.to_string())?;
    let items: Vec<Value> = confirmations.iter().map(|item| item.to_json()).collect();
    Ok(serde_json::json!({
        "confirmations": items,
        "count": items.len(),
    }))
}

/// `confirmation.respond` — answer a pending host confirmation.
pub(crate) async fn cmd_confirmation_respond(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, crate::confirmation::ConfirmationError> {
    let (id, choice) = crate::confirmation::parse_respond_params(params)?;
    let response = state.confirmations.respond(&id, &choice)?;
    Ok(response.to_json())
}

/// `capabilities` — daemon host capability catalog (read-only).
pub(crate) async fn cmd_capabilities() -> Result<Value, String> {
    Ok(crate::capabilities::catalog_json())
}

async fn cmd_server_config_reload(state: &Arc<PlusServerState>) -> Result<Value, String> {
    // Same implementation as CLI `config reload` (shared validation, same
    // failure semantics: parse/validate errors leave the runtime untouched).
    let summary = crate::server::reload::reload_from_disk(state).await?;
    Ok(serde_json::json!({
        "ok": true,
        "message": "config reloaded",
        "path": summary.path,
        "chat_enabled": summary.chat_enabled,
        "monitors": summary.monitors_count,
        "auto_update_enabled": summary.auto_update_enabled,
        "admin_ids_updated": summary.admin_ids_updated,
        "connection_rate_limit": summary.connection_rate_limit,
        "connection_rate_window": summary.connection_rate_window,
    }))
}

async fn cmd_server_shutdown(state: &Arc<PlusServerState>) -> Result<Value, String> {
    state
        .shutting_down
        .store(true, std::sync::atomic::Ordering::Release);
    state.shutdown.notify_one();
    Ok(serde_json::json!({"ok": true, "message": "shutdown signal sent"}))
}

async fn cmd_server_roomcreation(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| "enabled (bool) required".to_string())?;
    state
        .room_creation_enabled
        .store(enabled, std::sync::atomic::Ordering::Release);
    Ok(serde_json::json!({"room_creation_enabled": enabled}))
}

// ════════════════════════════════════════════════════════════════════
// Broadcast Commands
// ════════════════════════════════════════════════════════════════════

async fn cmd_broadcast_all(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| "message required".to_string())?;
    let sent = state.broadcast_system_message(message).await;
    Ok(serde_json::json!({"sent": sent}))
}

async fn cmd_broadcast_room(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let room_id = params
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "room_id required".to_string())?;
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| "message required".to_string())?;
    let rid: RoomId = room_id
        .to_string()
        .try_into()
        .map_err(|_| "invalid room_id".to_string())?;

    let room = {
        let rooms = state.rooms.read().await;
        rooms
            .get(&rid)
            .map(Arc::clone)
            .ok_or_else(|| "room not found".to_string())?
    };

    room.send_room_broadcast(message).await;

    Ok(serde_json::json!({"ok": true, "room_id": room_id}))
}

async fn cmd_broadcast_user(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let user_id = param_i32(params, "user_id")?;
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| "message required".to_string())?;

    let user = {
        let users = state.users.read().await;
        users.get(&user_id).map(Arc::clone)
    };

    match user {
        Some(user) => {
            user.send_admin_message(message).await;
            Ok(serde_json::json!({"ok": true, "user_id": user_id}))
        }
        None => Err("user not found".to_string()),
    }
}

// ════════════════════════════════════════════════════════════════════
// Plugin Commands
// ════════════════════════════════════════════════════════════════════

pub(crate) async fn cmd_plugin_list(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let plugins = state.plugin_manager.list_plugins().await;
    let list: Vec<Value> = plugins
        .iter()
        .map(|p| {
            serde_json::json!({
                "name": p.info.name,
                "version": p.info.version,
                "author": p.info.author,
                "description": p.info.description,
                "enabled": p.enabled,
                "state": format!("{:?}", p.state),
            })
        })
        .collect();
    Ok(serde_json::json!({"plugins": list, "total": list.len()}))
}

async fn cmd_plugin_enable(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    state.plugin_manager.enable_plugin(name).await?;
    Ok(serde_json::json!({"name": name}))
}

async fn cmd_plugin_disable(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    state.plugin_manager.disable_plugin(name).await?;
    Ok(serde_json::json!({"name": name}))
}

async fn cmd_plugin_reload(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let count = state.plugin_manager.reload_plugins().await?;
    Ok(serde_json::json!({"loaded": count}))
}

/// Stable label for a plugin lifecycle state.
///
/// The diagnostic `Debug` rendering of `PluginState::Error` embeds the load
/// error, which can contain host paths; only the fixed label is echoed.
fn plugin_state_label(state: &crate::plugin::PluginState) -> &'static str {
    use crate::plugin::PluginState;
    match state {
        PluginState::Loaded => "loaded",
        PluginState::Enabled => "enabled",
        PluginState::Disabled => "disabled",
        PluginState::Error(_) => "error",
    }
}

pub(crate) async fn cmd_plugin_info(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    let plugins = state.plugin_manager.list_plugins().await;
    let plugin = plugins
        .iter()
        .find(|p| p.info.name == name)
        .ok_or_else(|| format!("plugin '{name}' not found"))?;
    // Echo only the manifest metadata and a fixed lifecycle label; the
    // on-disk path and raw error text stay server-side.
    Ok(serde_json::json!({
        "name": plugin.info.name,
        "version": plugin.info.version,
        "author": plugin.info.author,
        "description": plugin.info.description,
        "enabled": plugin.enabled,
        "state": plugin_state_label(&plugin.state),
    }))
}

async fn cmd_plugin_remove(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    state.plugin_manager.remove_plugin(name).await?;
    Ok(serde_json::json!({"name": name}))
}

async fn cmd_plugin_call(state: &Arc<PlusServerState>, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    let method = params
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| "method required".to_string())?;
    let args = params
        .get("args")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    state
        .plugin_manager
        .call_plugin_api(name, method, args)
        .await
}

// ════════════════════════════════════════════════════════════════════
// Runtime Commands
// ════════════════════════════════════════════════════════════════════

pub(crate) async fn cmd_runtime_status(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let persistence = state.persistence_worker.stats().await;
    let events = state
        .event_bus
        .stats(crate::runtime_diagnostics::BENCHMARK_REPORT_RECENT_DEFAULT);
    let commands = state.command_registry.iter().count();
    let room_commands = state.room_commands.stats();
    let phira_http = state.phira_client.stats();
    Ok(serde_json::json!({
        "persistence_worker": persistence,
        "event_bus": events,
        "registered_commands": commands,
        "room_command_gateway": room_commands,
        "phira_http": phira_http,
    }))
}

pub(crate) async fn cmd_runtime_actors(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let stats = state.room_commands.stats();
    Ok(serde_json::json!({
        "room_command_gateway": stats,
    }))
}

pub(crate) async fn cmd_runtime_persistence(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let stats = state.persistence_worker.stats().await;
    Ok(serde_json::to_value(stats).unwrap_or_default())
}

pub(crate) async fn cmd_runtime_phira(state: &Arc<PlusServerState>) -> Result<Value, String> {
    let stats = state.phira_client.stats();
    Ok(serde_json::to_value(stats).unwrap_or_default())
}

/// `logs.history` — 本进程运行以来的最近日志行（默认 100 条）。
pub(crate) async fn cmd_logs_history(
    _state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(100)
        .clamp(1, 2000);
    let entries = crate::history::recent_log_entries(limit);
    let lines = entries
        .iter()
        .map(|entry| entry.line.clone())
        .collect::<Vec<_>>();
    Ok(serde_json::json!({ "entries": entries, "lines": lines, "count": lines.len() }))
}

/// `logs.input` — 本进程运行以来的最近管理输入（CLI/OpenUDS/管理员）。
pub(crate) async fn cmd_logs_input(
    _state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(100)
        .clamp(1, 1000);
    let entries = crate::history::recent_inputs(limit);
    Ok(serde_json::json!({ "inputs": entries, "count": entries.len() }))
}

/// `persist.touches` — 查询持久化触控批次历史（对齐 WIT `query-touches`）。
pub(crate) async fn cmd_persist_touches(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let since = params
        .get("since")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let limit = params
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(100)
        .clamp(1, 500);
    let round = params
        .get("round_uuid")
        .and_then(Value::as_str)
        .map(str::to_string);
    let player = param_i32_opt(params, "player_id")?;
    let args = vec![
        serde_json::json!(since),
        serde_json::json!(limit),
        serde_json::json!(round),
        serde_json::json!(player),
    ];
    crate::server::query::server_state_query_inner(state, "persist.touches", &args)
}

/// `persist.judges` — 查询持久化判定批次历史（对齐 WIT `query-judges`）。
pub(crate) async fn cmd_persist_judges(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let since = params
        .get("since")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let limit = params
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(100)
        .clamp(1, 500);
    let round = params
        .get("round_uuid")
        .and_then(Value::as_str)
        .map(str::to_string);
    let player = param_i32_opt(params, "player_id")?;
    let args = vec![
        serde_json::json!(since),
        serde_json::json!(limit),
        serde_json::json!(round),
        serde_json::json!(player),
    ];
    crate::server::query::server_state_query_inner(state, "persist.judges", &args)
}

/// `persist.rounds` — list durable round metadata used to resolve Replay
/// identity to its chart and room without scanning telemetry payloads.
pub(crate) async fn cmd_persist_rounds(
    state: &Arc<PlusServerState>,
    params: &Value,
) -> Result<Value, String> {
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 1000) as usize;
    let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let round_uuid = params.get("round_uuid").and_then(Value::as_str);
    let player_id = param_i32_opt(params, "player_id")?;

    let filtered = state
        .round_store
        .list_rounds()
        .await
        .into_iter()
        .filter(|round| round_uuid.map_or(true, |wanted| round.round_uuid == wanted))
        .filter(|round| player_id.map_or(true, |wanted| round.players.contains(&wanted)))
        .collect::<Vec<_>>();
    let total = filtered.len();
    let rounds = filtered
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let count = rounds.len();
    let next_offset = (offset + count < total).then_some(offset + count);
    Ok(serde_json::json!({
        "items": rounds, "count": count, "total": total,
        "offset": offset, "next_offset": next_offset
    }))
}

#[cfg(test)]
mod tests {
    use super::{param_i32, param_i32_list, param_i32_opt, plugin_state_label};
    use crate::plugin::PluginState;
    use serde_json::json;

    #[test]
    fn param_i32_accepts_in_range_ids() {
        assert_eq!(param_i32(&json!({"user_id": 7}), "user_id"), Ok(7));
        assert_eq!(param_i32(&json!({"user_id": -1}), "user_id"), Ok(-1));
        assert_eq!(
            param_i32(&json!({"user_id": i32::MAX}), "user_id"),
            Ok(i32::MAX)
        );
        assert_eq!(
            param_i32(&json!({"user_id": i32::MIN}), "user_id"),
            Ok(i32::MIN)
        );
    }

    #[test]
    fn param_i32_rejects_missing_and_non_integer_values() {
        assert!(param_i32(&json!({}), "user_id").is_err());
        assert!(param_i32(&json!({"user_id": "7"}), "user_id").is_err());
        assert!(param_i32(&json!({"user_id": 1.5}), "user_id").is_err());
    }

    #[test]
    fn param_i32_rejects_out_of_range_values() {
        // `as i32` would wrap both of these into a different existing id.
        let too_large = json!({"user_id": i64::from(i32::MAX) + 1});
        assert!(param_i32(&too_large, "user_id").is_err());
        let too_small = json!({"user_id": i64::from(i32::MIN) - 1});
        assert!(param_i32(&too_small, "user_id").is_err());
    }

    #[test]
    fn param_i32_opt_only_defaults_when_absent() {
        assert_eq!(param_i32_opt(&json!({}), "host_id"), Ok(None));
        assert_eq!(
            param_i32_opt(&json!({"host_id": null}), "host_id"),
            Ok(None)
        );
        assert_eq!(
            param_i32_opt(&json!({"host_id": 3}), "host_id"),
            Ok(Some(3))
        );
        let out_of_range = json!({"host_id": i64::from(i32::MAX) + 1});
        assert!(param_i32_opt(&out_of_range, "host_id").is_err());
    }

    #[test]
    fn param_i32_list_rejects_out_of_range_entries() {
        assert_eq!(param_i32_list(&json!({}), "user_ids"), Ok(Vec::new()));
        assert_eq!(
            param_i32_list(&json!({"user_ids": [1, 2]}), "user_ids"),
            Ok(vec![1, 2])
        );
        assert!(param_i32_list(&json!({"user_ids": ["x"]}), "user_ids").is_err());
        let out_of_range = json!({"user_ids": [1, i64::from(i32::MAX) + 1]});
        assert!(param_i32_list(&out_of_range, "user_ids").is_err());
    }

    #[test]
    fn plugin_state_label_does_not_echo_error_text() {
        assert_eq!(plugin_state_label(&PluginState::Loaded), "loaded");
        assert_eq!(plugin_state_label(&PluginState::Enabled), "enabled");
        assert_eq!(plugin_state_label(&PluginState::Disabled), "disabled");
        let error_state = PluginState::Error("/host/secret/path: load failed".to_string());
        assert_eq!(plugin_state_label(&error_state), "error");
    }
}

#[cfg(test)]
mod core_service_tests {
    use super::*;
    use crate::benchmark::sandbox::BenchmarkSandbox;
    use crate::core_service::openuds::{
        is_readonly_method, readonly_registry, readonly_service, READONLY_METHODS,
    };
    use crate::core_service::{CoreError, CoreService, MethodKind};
    use crate::openuds::session::Session;
    use crate::server::config::PlusConfig;
    use crate::server::PlusServerState;
    use serde_json::{json, Value};
    use std::sync::Arc;

    async fn state_with_room() -> (BenchmarkSandbox, Arc<PlusServerState>) {
        let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
            .expect("benchmark sandbox for OpenUDS adapter tests");
        let state = Arc::clone(sandbox.state());
        state
            .create_empty_room("parity-room", None, false)
            .await
            .expect("create parity room");
        state.admin_ids.write().await.insert(4242);
        (sandbox, state)
    }

    async fn legacy_readonly(
        state: &Arc<PlusServerState>,
        method: &str,
        params: &Value,
    ) -> Result<Value, String> {
        match method {
            "admin.id_list" => cmd_admin_id_list(state, params).await,
            "capabilities" => cmd_capabilities().await,
            "commands" => cmd_commands(state).await,
            "player.banlist" => cmd_player_banlist(state).await,
            "player.info" => cmd_player_info(state, params).await,
            "plugin.info" => cmd_plugin_info(state, params).await,
            "plugin.list" => cmd_plugin_list(state).await,
            "room.banlist" => cmd_room_banlist(state, params).await,
            "room.chat_history" => cmd_room_chat_history(state, params).await,
            "room.history" => cmd_room_history(state, params).await,
            "room.info" => cmd_room_info(state, params).await,
            "room.list" => cmd_room_list(state, params).await,
            "room.round" => cmd_room_round(state, params).await,
            "room.rounds" => cmd_room_rounds(state, params).await,
            "room.uuid" => cmd_room_uuid(state, params).await,
            "room.whitelist" => cmd_room_whitelist(state, params).await,
            "server.status" => cmd_server_status(state).await,
            "users.list" => cmd_users_list(state, params).await,
            "persist.rounds" => cmd_persist_rounds(state, params).await,
            other => panic!("parity case {other} has no legacy handler"),
        }
    }

    async fn legacy_envelope(
        state: &Arc<PlusServerState>,
        method: &str,
        params: &Value,
        req_id: Option<&str>,
    ) -> Value {
        match legacy_readonly(state, method, params).await {
            Ok(data) => Session::success_response(req_id, data),
            Err(error) => Session::error_response(req_id, "COMMAND_ERROR", &error),
        }
    }

    #[tokio::test]
    async fn core_service_dispatch_matches_legacy_envelopes() {
        let (_sandbox, state) = state_with_room().await;
        let (session, _rx) = Session::new(64);
        let cases: Vec<(&str, Value)> = vec![
            ("room.list", json!({})),
            ("room.info", json!({"room_id": "parity-room"})),
            ("room.info", json!({"room_id": "missing-room"})),
            ("room.history", json!({"room_id": "parity-room"})),
            ("room.chat_history", json!({"room_id": "parity-room"})),
            ("room.uuid", json!({"room_id": "parity-room"})),
            ("room.rounds", json!({"room_id": "parity-room"})),
            (
                "room.round",
                json!({"room_id": "parity-room", "round_id": "missing-round"}),
            ),
            ("room.banlist", json!({"room_id": "parity-room"})),
            ("room.whitelist", json!({"room_id": "parity-room"})),
            ("player.banlist", json!({})),
            ("player.info", json!({"user_id": 7})),
            ("admin.id_list", json!({})),
            ("capabilities", json!({})),
            ("commands", json!({})),
            ("users.list", json!({})),
            ("server.status", json!({})),
            ("plugin.list", json!({})),
            ("plugin.info", json!({"name": "missing-plugin"})),
            ("persist.rounds", json!({})),
        ];

        let mut checked = 0;
        for (method, params) in cases {
            assert!(
                is_readonly_method(method),
                "{method} is a parity case but not registered as read-only"
            );

            let expected = legacy_envelope(&state, method, &params, Some("req-parity")).await;
            let actual =
                dispatch_command(&session, method, &params, Some("req-parity"), &state).await;
            assert_eq!(
                actual, expected,
                "wire response diverged for {method} with {params}"
            );

            let service = readonly_service(Arc::clone(&state));
            let service_result = service
                .query(method, std::slice::from_ref(&params))
                .await
                .map_err(crate::core_service::handler_message);
            let legacy_result = legacy_readonly(&state, method, &params).await;
            assert_eq!(
                service_result, legacy_result,
                "core service result diverged for {method}"
            );
            checked += 1;
        }
        assert!(checked >= 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn readonly_registry_matches_table_and_dispatches_every_declared_method() {
        let (_sandbox, state) = state_with_room().await;

        let registry = readonly_registry(Arc::clone(&state));
        let registered: Vec<(&str, MethodKind)> = registry.registered_methods().collect();
        let expected: Vec<(&str, MethodKind)> = READONLY_METHODS
            .iter()
            .map(|method| (*method, MethodKind::Query))
            .collect();
        assert_eq!(registered, expected);

        let (session, _rx) = Session::new(64);
        for method in READONLY_METHODS {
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
            assert!(
                !is_readonly_method(command),
                "{command} must stay on the mutating dispatcher"
            );
            let error = service
                .query(command, &[json!({})])
                .await
                .expect_err("mutating commands must not be registered as queries");
            assert!(
                matches!(error, CoreError::UnknownMethod { .. }),
                "{command} unexpectedly registered: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn room_info_and_list_expose_runtime_chart_duration_state() {
        let (_sandbox, state) = state_with_room().await;
        let info = cmd_room_info(&state, &json!({"room_id": "parity-room"}))
            .await
            .expect("room info");
        assert_eq!(info["chart_duration_state"], json!("pending"));
        assert!(info["chart_duration_secs"].is_null());

        state
            .room_commands
            .set_chart_duration(&state, "parity-room", Some(276.4), None)
            .await
            .expect("set plausible duration");
        let info = cmd_room_info(&state, &json!({"room_id": "parity-room"}))
            .await
            .expect("room info ready");
        assert_eq!(info["chart_duration_state"], json!("ready"));
        assert_eq!(info["chart_duration_secs"], json!(276.4));

        let list = cmd_room_list(&state, &json!({})).await.expect("room list");
        let room = list["rooms"]
            .as_array()
            .expect("rooms array")
            .iter()
            .find(|room| room["room_id"] == json!("parity-room"))
            .expect("parity room in list");
        assert_eq!(room["chart_duration_state"], json!("ready"));
        assert_eq!(room["chart_duration_secs"], json!(276.4));

        state
            .room_commands
            .set_chart_duration(&state, "parity-room", None, None)
            .await
            .expect("mark unavailable");
        let info = cmd_room_info(&state, &json!({"room_id": "parity-room"}))
            .await
            .expect("room info unavailable");
        assert_eq!(info["chart_duration_state"], json!("unavailable"));
        assert!(info["chart_duration_secs"].is_null());
    }

    #[tokio::test]
    async fn error_and_unknown_responses_keep_their_codes() {
        let (_sandbox, state) = state_with_room().await;
        let (session, _rx) = Session::new(64);

        let error = dispatch_command(
            &session,
            "room.info",
            &json!({"room_id": "missing-room"}),
            Some("req-err"),
            &state,
        )
        .await;
        assert_eq!(error["ok"], json!(false));
        assert_eq!(error["id"], json!("req-err"));
        assert_eq!(error["error"]["code"], json!("COMMAND_ERROR"));
        assert_eq!(error["error"]["message"], json!("room not found"));

        let unknown = dispatch_command(
            &session,
            "no.such.command",
            &json!({}),
            Some("req-u"),
            &state,
        )
        .await;
        assert_eq!(unknown["ok"], json!(false));
        assert_eq!(unknown["error"]["code"], json!("UNKNOWN_COMMAND"));
        assert_eq!(
            unknown["error"]["message"],
            json!("unknown command: no.such.command")
        );
    }
}
