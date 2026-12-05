//! Room/user snapshot types and builders.
//!
//! In the current actor-owned room model, Room no longer holds mutable state. Snapshots are
//! built from control_snapshot() (sync, reads actor cache) and the actor
//! RoomSnapshot from room_snapshot().

use crate::server::state::PlusServerState;
use serde::Serialize;
use serde_json::Value;
use std::sync::atomic::Ordering;

// ── PlusServerState snapshot helper ──────────────────────────────────

impl PlusServerState {
    /// Get the latest RoomActor snapshot for a room, if available.
    /// Falls back to None if the room has no actor yet.
    pub fn room_snapshot(&self, room_id: &str) -> Option<crate::room_actor::actor::RoomSnapshot> {
        self.room_commands.room_snapshot(room_id)
    }
}

// ── Snapshot types ─────────────────────────────────────────────────

#[derive(Serialize)]
pub(super) struct RoomSnapshot {
    pub(super) name: String,
    pub(super) data: RoomData,
}

#[derive(Serialize)]
pub(super) struct UserSnapshot {
    pub(super) id: i32,
    pub(super) name: String,
    pub(super) monitor: bool,
    pub(super) is_host: bool,
    pub(super) in_room: bool,
    pub(super) has_session: bool,
}

#[derive(Serialize)]
pub(super) struct RoomData {
    pub(super) host: i32,
    pub(super) users: Vec<i32>,
    pub(super) lock: bool,
    pub(super) cycle: bool,
    pub(super) tournament: bool,
    pub(super) chart: Option<i32>,
    pub(super) chart_name: Option<String>,
    pub(super) state: String,
    pub(super) playing_users: Vec<i32>,
    pub(super) rounds: Vec<RoundInfo>,
    pub(super) hidden: bool,
    pub(super) phira_api_endpoint: String,
    pub(super) phira_api_endpoint_override: Option<String>,
    pub(super) id: String,
    pub(super) uuid: String,
    pub(super) created_at: i64,
    pub(super) live: bool,
    pub(super) locked: bool,
    pub(super) cycling: bool,
    pub(super) persistent_empty: bool,
    pub(super) max_users: usize,
    pub(super) player_count: usize,
    pub(super) monitor_count: usize,
    pub(super) user_ids: Vec<i32>,
    pub(super) monitor_ids: Vec<i32>,
    pub(super) host_user: Option<UserSnapshot>,
    pub(super) host_is_system: bool,
    pub(super) users_info: Vec<UserSnapshot>,
    pub(super) monitors_info: Vec<UserSnapshot>,
    pub(super) chart_info: Option<Value>,
    pub(super) phira_api_endpoint_effective: String,
    pub(super) phira_api_endpoint_using_override: bool,
    pub(super) ready_users: Vec<i32>,
    pub(super) finished_users: Vec<i32>,
    pub(super) aborted_users: Vec<i32>,
    pub(super) result_count: usize,
    pub(super) current_round_id: Option<String>,
    pub(super) state_detail: Value,
    pub(super) round_history: Vec<RoundInfo>,
}

#[derive(Serialize, Clone)]
pub(super) struct RoundInfo {
    pub(super) round_id: String,
    pub(super) chart: i32,
    pub(super) chart_id: i32,
    pub(super) chart_name: String,
    pub(super) records: Vec<Value>,
    pub(super) results: Vec<Value>,
}

// ── Builders ────────────────────────────────────────────────────────

fn user_snapshot(
    _room: &crate::room::Room,
    user: &crate::session::User,
    is_host: bool,
    in_room: bool,
) -> UserSnapshot {
    let has_session = user
        .binding
        .try_read()
        .ok()
        .and_then(|binding| binding.session.as_ref().and_then(|weak| weak.upgrade()))
        .is_some();
    UserSnapshot {
        id: user.id,
        name: user.name.clone(),
        monitor: user.monitor.load(Ordering::SeqCst),
        is_host,
        in_room,
        has_session,
    }
}

pub(super) fn build_snapshot(
    state: &PlusServerState,
    name: &str,
    room: &crate::room::Room,
) -> RoomSnapshot {
    // Read from actor snapshot cache and control snapshot (both sync).
    let actor_snap = state.room_snapshot(&room.id.to_string());
    let control = room.control_snapshot();

    let users_arcs: Vec<_> = {
        let ul = crate::read_lock!(room.users);
        ul.iter().filter_map(|w| w.upgrade()).collect()
    };
    let monitor_arcs: Vec<_> = {
        let ml = crate::read_lock!(room.monitors);
        ml.iter().filter_map(|w| w.upgrade()).collect()
    };
    let host_is_system = control.system_host;
    let host = if host_is_system {
        -1
    } else {
        control.host_id.unwrap_or(-1)
    };

    // Read lifecycle + members from actor snapshot (actor-authoritative).
    let actor_stripped = actor_snap.as_ref().map(|s| s.stripped);
    let actor_chart = actor_snap.as_ref().and_then(|s| s.chart);
    let actor_chart_name = actor_snap.as_ref().and_then(|s| s.chart_name.clone());
    let actor_round_id = actor_snap
        .as_ref()
        .and_then(|s| s.round_id.map(|id| id.to_string()));
    // Use actor snapshot's authoritative fields: ready_set from
    // WaitForReady, and results_keys/aborted_users/playing_users from Playing.
    let actor_ready_set = actor_snap.as_ref().and_then(|s| s.ready_set.clone());
    let actor_results_keys = actor_snap
        .as_ref()
        .map(|s| s.results_keys.clone())
        .unwrap_or_default();
    let actor_aborted = actor_snap
        .as_ref()
        .map(|s| s.aborted_users.clone())
        .unwrap_or_default();
    let actor_playing = actor_snap
        .as_ref()
        .map(|s| s.playing_users.clone())
        .unwrap_or_default();
    let (st, playing_users, ready_users, finished_users, aborted_users, result_count, state_detail) =
        match actor_stripped {
            Some(phira_mp_common::StrippedRoomState::SelectingChart) | None => (
                "SELECTING_CHART".to_string(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                0usize,
                serde_json::json!({"kind":"select_chart"}),
            ),
            Some(phira_mp_common::StrippedRoomState::WaitingForReady) => {
                let ready = actor_ready_set.unwrap_or_default();
                (
                    "WAITING_FOR_READY".to_string(),
                    Vec::new(),
                    ready.clone(),
                    Vec::new(),
                    Vec::new(),
                    0usize,
                    serde_json::json!({"kind":"wait_for_ready", "ready_users": ready}),
                )
            }
            Some(phira_mp_common::StrippedRoomState::Playing) => {
                let result_count = actor_results_keys.len();
                let detail = serde_json::json!({
                    "kind":"playing",
                    "finished_users": &actor_results_keys,
                    "aborted_users": &actor_aborted,
                    "result_count": result_count,
                });
                (
                    "PLAYING".to_string(),
                    actor_playing,
                    Vec::new(),
                    actor_results_keys,
                    actor_aborted,
                    result_count,
                    detail,
                )
            }
        };

    let mut users: Vec<i32> = users_arcs.iter().map(|u| u.id).collect();
    let monitor_ids: Vec<i32> = monitor_arcs.iter().map(|u| u.id).collect();
    users.extend(monitor_ids.iter().copied());
    let user_ids: Vec<i32> = users_arcs.iter().map(|u| u.id).collect();

    let users_info: Vec<UserSnapshot> = users_arcs
        .iter()
        .map(|u| user_snapshot(room, u, u.id == host, true))
        .collect();
    let monitors_info: Vec<UserSnapshot> = monitor_arcs
        .iter()
        .map(|u| user_snapshot(room, u, u.id == host, true))
        .collect();
    // Host user lookup from user list.
    let host_user = users_arcs.iter().find(|u| u.id == host).map(|u| {
        user_snapshot(
            room,
            u,
            true,
            user_ids.contains(&u.id) || monitor_ids.contains(&u.id),
        )
    });

    let phira_api_endpoint = state.config.phira_api_endpoint.clone();
    let phira_api_endpoint_override: Option<String> = control.phira_api_endpoint;
    let using_override = phira_api_endpoint_override.is_some();
    // Use actor snapshot for current round id (actor-authoritative).
    let current_round_id = actor_round_id;
    let rounds: Vec<RoundInfo> = room
        .play_history
        .recent_sync()
        .iter()
        .map(|r| {
            let results: Vec<Value> = r.results.iter().map(result_json).collect();
            RoundInfo {
                round_id: r.round_id.to_string(),
                chart: r.chart_id,
                chart_id: r.chart_id,
                chart_name: r.chart_name.clone(),
                records: results.clone(),
                results,
            }
        })
        .collect();

    let chart_info = actor_chart.map(|cid| {
        serde_json::json!({
            "id": cid,
            "name": actor_chart_name.as_deref().unwrap_or(""),
        })
    });

    RoomSnapshot {
        name: name.into(),
        data: RoomData {
            host,
            users,
            lock: control.locked,
            cycle: control.cycle,
            tournament: control.tournament,
            chart: actor_chart,
            chart_name: actor_chart_name,
            state: st,
            playing_users,
            rounds: rounds.clone(),
            hidden: control.hidden,
            phira_api_endpoint: phira_api_endpoint.clone(),
            phira_api_endpoint_override: phira_api_endpoint_override.clone(),
            id: room.id.to_string(),
            uuid: room.uuid.to_string(),
            created_at: room.created_at,
            live: room.is_live(),
            locked: control.locked,
            cycling: control.cycle,
            persistent_empty: control.persistent_empty,
            max_users: control.max_users,
            player_count: users_arcs.len(),
            monitor_count: monitor_arcs.len(),
            user_ids,
            monitor_ids,
            host_user,
            host_is_system,
            users_info,
            monitors_info,
            chart_info,
            phira_api_endpoint_effective: phira_api_endpoint,
            phira_api_endpoint_using_override: using_override,
            ready_users,
            finished_users,
            aborted_users,
            result_count,
            current_round_id,
            state_detail,
            round_history: rounds,
        },
    }
}

/// 单个轮次结果的记录 JSON。字段与快照 `rounds[].records[]` 对齐
/// （含 `std`），是 OpenUDS / 插件查询历史记录的单一序列化来源。
pub(crate) fn result_json(res: &crate::room::PlayResult) -> Value {
    serde_json::json!({
        "id": res.record_id,
        "record_id": res.record_id,
        "player": res.user_id,
        "user_id": res.user_id,
        "user_name": res.user_name.clone(),
        "score": res.score,
        "accuracy": res.accuracy,
        "perfect": res.perfect,
        "good": res.good,
        "bad": res.bad,
        "miss": res.miss,
        "max_combo": res.max_combo,
        "full_combo": res.full_combo,
        "aborted": res.aborted,
        "std": res.std,
        "std_score": res.std_score,
    })
}

/// 序列化房间游玩历史（rounds + 完整记录）为 JSON。
/// 供 OpenUDS `room.history` 与插件 `api_call("room.history")` 查询使用；
/// 上限受 `play_history_cache_size` 配置约束。
pub(crate) fn room_history_json(room: &crate::room::Room) -> Vec<Value> {
    room.play_history
        .recent_sync()
        .iter()
        .map(|r| {
            let results: Vec<Value> = r.results.iter().map(result_json).collect();
            serde_json::json!({
                "round_id": r.round_id.to_string(),
                "chart": r.chart_id,
                "chart_id": r.chart_id,
                "chart_name": r.chart_name.clone(),
                "records": results.clone(),
                "results": results,
            })
        })
        .collect()
}
