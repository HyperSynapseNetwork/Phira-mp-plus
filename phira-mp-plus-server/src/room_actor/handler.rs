//! Runtime room command handler — all commands write actor_state.
//!
//! execute_with_actor() handles all commands by writing actor_state
//! first, then broadcasting via Room (pure broadcast bus), then
//! returning a typed payload. The caller (execute_command in actor.rs)
//! updates the snapshot cache after execution.
//!
//! Room no longer holds mutable state. All state
//! is actor-owned via `RoomActorState`. Room is used only for:
//! - `send()` / `broadcast*()` — message dispatch
//! - `publish_update()` — infrastructure notification
//! - `users()` / `monitors()` / `on_user_leave()` — user management

use super::{
    actor::ChartDurationState,
    command::{RoomActorCommand, RoomOrigin},
    context::RoomCommandContext,
    lifecycle::RoomLifecycle,
    BindAndSnapshotData, BindAndSnapshotUser, RoomCommandDelivery, RoomCommandPayload,
    RoomCommandResult,
};
use crate::official_client_compat::protocol_trace::ProtocolTrace;
use crate::plugin::PluginEvent;
use crate::room::InternalRoomState;
use phira_mp_common::{Message, PartialRoomData, RoomEvent, ServerCommand, UserInfo};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// chart_duration 未知时的兜底值。设大（~2.8h）避免进度显示/超时受
/// 错误短值误导——真实时长靠下载扫描，游玩结束由首结算人+offset 收敛。
const DEFAULT_CHART_DURATION: f64 = 10000.0;

/// 探测得到的谱面时长必须落在合理区间内。损坏的音频或下载错位可能让扫描
/// 得到极小值（甚至 0），会误导进度显示并让对局超时提前触发；宁可不采用
/// 这个值，走 10000s 兜底 + “解析失败”提示。
const MIN_PLAUSIBLE_CHART_DURATION_SECS: f64 = 5.0;
const MAX_PLAUSIBLE_CHART_DURATION_SECS: f64 = 3600.0;

/// 判断探测得到的谱面时长是否合理。仅用于探测路径（`expected_chart_id`
/// 存在）；内部调用（例如压测注入超大时长）不经过该闸门。
fn chart_duration_is_plausible(seconds: f64) -> bool {
    seconds.is_finite()
        && (MIN_PLAUSIBLE_CHART_DURATION_SECS..=MAX_PLAUSIBLE_CHART_DURATION_SECS)
            .contains(&seconds)
}

/// Calculate and set the playing timeout deadline based on chart duration + offset.
/// Falls back to a default if no cached duration is available.
fn set_playing_deadline(
    as_: &mut crate::room_actor::actor::RoomActorState,
    lc: &dyn RoomLifecycle,
) {
    let offset_secs = lc.playing_timeout_offset_secs();
    if offset_secs == 0 {
        as_.state.playing_timeout_deadline = None;
        return; // 超时未启用
    }
    let chart_id = as_.state.chart.unwrap_or(0);
    let duration_secs = as_.state.chart_duration.unwrap_or(DEFAULT_CHART_DURATION);
    let total_ms = (duration_secs + offset_secs as f64) * 1000.0;
    let deadline = now_ms() + total_ms as i64;
    as_.state.playing_timeout_deadline = Some(deadline);
    debug!(
        chart = chart_id, duration = %duration_secs, offset = offset_secs,
        deadline_ms = deadline, "playing timeout set"
    );
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 向订阅者发送一次游戏进度通知（进度条 + 百分比 + 剩余分钟）。
/// 仅在 Playing 且已记录游玩开始时间时发送；用户不在房间则跳过。
///
/// 时长未就绪时：`Pending` 与 `Unavailable` 分别只提示一次，避免每 30 秒
/// 重复刷“解析失败/解析中”；进入 `Ready` 后恢复正常进度推送。
pub(super) async fn send_progress_notice(
    lc: &dyn RoomLifecycle,
    as_: &mut crate::room_actor::actor::RoomActorState,
    user_id: i32,
) {
    if !matches!(as_.state.lifecycle, InternalRoomState::Playing { .. }) {
        return;
    }
    let Some(started) = as_.state.playing_started_at else {
        return;
    };

    let duration_state = as_.state.chart_duration_state;
    if duration_state != ChartDurationState::Ready
        && as_.state.progress_notice_state.get(&user_id) == Some(&duration_state)
    {
        // 同一非 Ready 状态只提示一次；30 秒 tick 仍会推进 last_sent。
        return;
    }

    // 用户在房间（玩家或观战者）才发送；否则可能已离开。
    let mut user = lc.users().await.into_iter().find(|u| u.id == user_id);
    if user.is_none() {
        user = lc.monitors().await.into_iter().find(|u| u.id == user_id);
    }
    let Some(user) = user else { return };

    let now = now_ms();
    // 谱面时长未知（解析中/解析失败）时明确提示，不伪造进度。
    // 文案在拿到 user.lang 后同步构建，避免 FluentArgs（非 Send）跨 await。
    let content = match (duration_state, as_.state.chart_duration) {
        (ChartDurationState::Ready, Some(dur)) => {
            let elapsed = ((now - started) as f64 / 1000.0).max(0.0);
            let ratio = (elapsed / dur).clamp(0.0, 1.0);
            let percent = (ratio * 100.0).round() as i64;
            let filled = (ratio * 20.0).round() as usize; // 进度条宽度 20
                                                          // 填充用深色 shade ▓、空用浅色 shade ░：同为 shade 渲染一致、等宽，
                                                          // 视觉比例准确（空格与 > 宽度不一致、█ 常渲染成不等宽正方形，均不可用）。
            let bar = format!("{}{}", "▓".repeat(filled), "░".repeat(20 - filled));
            let remaining = ((dur - elapsed) / 60.0).max(0.0);

            let mut args = fluent::FluentArgs::new();
            args.set("bar", bar);
            args.set("percent", percent);
            args.set("remaining", format!("{remaining:.1}"));
            crate::l10n::translate_system(&user.lang, "room-progress-notice", &args)
        }
        (ChartDurationState::Pending, _) => crate::l10n::translate_system(
            &user.lang,
            "room-progress-pending",
            &fluent::FluentArgs::new(),
        ),
        _ => crate::l10n::translate_system(
            &user.lang,
            "room-progress-unavailable",
            &fluent::FluentArgs::new(),
        ),
    };
    if duration_state == ChartDurationState::Ready {
        as_.state.progress_notice_state.remove(&user_id);
    } else {
        as_.state
            .progress_notice_state
            .insert(user_id, duration_state);
    }
    user.try_send(
        ServerCommand::Message(Message::Chat { user: 0, content }),
        None,
    )
    .await;
}

/// 每 30 秒向订阅者推送一次进度；非 Playing 时清理订阅与提示状态。
/// 由 mailbox 的周期维护与测试 harness 共用，避免两处调度逻辑分叉。
pub(super) async fn tick_progress_notices(
    lc: &dyn RoomLifecycle,
    as_: &mut crate::room_actor::actor::RoomActorState,
    now: i64,
) {
    if !matches!(as_.state.lifecycle, InternalRoomState::Playing { .. }) {
        as_.state.progress_subscribers.clear();
        as_.state.progress_notice_state.clear();
        return;
    }
    if as_.state.progress_subscribers.is_empty() {
        return;
    }
    let due: Vec<i32> = as_
        .state
        .progress_subscribers
        .iter()
        .filter(|(_, &last)| now.saturating_sub(last) >= 30_000)
        .map(|(&uid, _)| uid)
        .collect();
    for uid in due {
        send_progress_notice(lc, as_, uid).await;
        as_.state.progress_subscribers.insert(uid, now);
    }
}

/// Helper: build an error result.
fn err(msg: &str) -> RoomCommandResult {
    RoomCommandResult::Err {
        delivery: RoomCommandDelivery::PerRoomMailbox,
        error: msg.to_string(),
    }
}

/// Helper: build an ok result.
fn ok(payload: RoomCommandPayload) -> RoomCommandResult {
    RoomCommandResult::ok(payload, RoomCommandDelivery::PerRoomMailbox)
}

/// 该房间当前权威状态事件序号。Room 广播总线上每次 `bump_room_seq`
/// 都会把新序号写入 `Room::last_room_seq`；Handler 的直发（`try_send`）在
/// **事件产生时**读取它给 `SnapshotCovered` 事件打戳（`room_seq`），随出站
/// 条目携带，而非出站消费时读共享镜像——避免 N+1 over-stamp。
fn room_seq(lc: &dyn RoomLifecycle) -> Option<u64> {
    Some(
        lc.room()
            .last_room_seq
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// 权威状态事件序号递增 + 写入 Room 广播总线的
/// `last_room_seq` 镜像。每次权威状态变更前调用：`room_event_seq` 递增后立即
/// 把新值写入 `Room::last_room_seq`（emit-time binding）。此后该命令发出的
/// 广播/直发事件，其 Gate 条目都会以本事件真实序号打戳——认证激活时
/// `room_seq <= snapshot_seq` 才剔除（快照已包含），快照点之后的事件绝不误删
/// `BindAndSnapshot` 不调用（只读）。
async fn bump_room_seq(
    lc: &dyn RoomLifecycle,
    state: &mut crate::room_actor::actor::RoomState,
) -> u64 {
    let seq = state.bump_room_event_seq();
    lc.room()
        .last_room_seq
        .store(seq, std::sync::atomic::Ordering::Relaxed);
    seq
}

/// Whether a fully-ready room may open a round without an explicit start.
///
/// Normal rooms keep the official behaviour: all players ready starts the
/// round immediately. Tournament rooms are orchestrated externally, so ready
/// players stay in WaitForReady until an operator explicitly starts the round;
/// an explicit admin start always wins.
fn should_auto_start(tournament: bool, admin_started: bool, all_ready: bool) -> bool {
    admin_started || (!tournament && all_ready)
}

/// Whether the host should be handed to another member after a removal.
///
/// Normal rooms fall back to the next member so the room always has a live
/// host. Tournament rooms keep host control with the external orchestrator:
/// no member is promoted automatically, and the room is left on the system
/// host until `SetHost` names the next host.
fn should_auto_transfer_host(tournament: bool, is_host: bool, should_drop: bool) -> bool {
    is_host && !tournament && !should_drop
}

/// Release host control to the system host (`-1`).
///
/// Tournament rooms use this when the current host leaves or is kicked: no
/// member is promoted automatically, and the orchestrator later assigns the
/// next host through `SetHost`.
async fn release_host_to_system(
    lc: &dyn RoomLifecycle,
    state: &mut crate::room_actor::actor::RoomState,
) {
    let _seq = bump_room_seq(lc, state).await;
    state.control.host_id = None;
    state.control.system_host = true;
    lc.send_msg(Message::NewHost { user: -1 }).await;
    lc.publish_update(PartialRoomData {
        host: Some(-1),
        ..Default::default()
    })
    .await;
}

/// Refuse a room command whose absolute actor deadline has passed.
///
/// Counts the refusal as a blocked late commit and returns the matching error
/// result so the caller answers the client with the corresponding `Err`
/// instead of silently dropping or committing after the deadline.
fn deadline_refused(deadline: std::time::Instant) -> RoomCommandResult {
    crate::official_client_compat::protocol_trace::ProtocolTrace::get()
        .late_commit
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    warn!(
        ?deadline,
        "room command arrived after deadline; refusing to commit"
    );
    err("command deadline elapsed")
}

/// Pure staleness decision for an origin token vs a user's current binding
/// snapshot. A `None` origin (non-session caller — CLI/admin/recovery) is never
/// stale. A session origin is stale when the binding generation moved OR the
/// bound session id no longer matches the origin session id.
fn origin_token_stale(
    origin: &RoomOrigin,
    binding_generation: u64,
    bound_session_id: Option<uuid::Uuid>,
) -> bool {
    let Some((session_id, generation)) = origin else {
        return false; // non-session callers (CLI/admin/recovery) are never stale
    };
    // Stale when either the generation moved OR the bound session no longer
    // matches the origin session id.
    binding_generation != *generation || bound_session_id != Some(*session_id)
}

/// Re-validate the originating Session's generation against the
/// user's CURRENT binding at the room-actor commit point. A reconnect while the
/// command waited in the room mailbox bumps the generation, so a stale origin
/// (old session + old generation) must never mutate authoritative room state.
async fn origin_stale(lc: &dyn RoomLifecycle, origin: &RoomOrigin, user_id: i32) -> bool {
    // CLI/admin/recovery callers carry no session origin — never stale.
    if origin.is_none() {
        return false;
    }
    let Some((generation, session_id)) = lc.origin_binding(user_id).await else {
        return true; // user no longer registered → stale
    };
    origin_token_stale(origin, generation, session_id)
}

/// Refuse a room command whose originating Session was superseded while the
/// command waited in the room mailbox. Counts the refusal so tests
/// can assert it stays 0 under normal operation.
fn refuse_stale_origin() -> RoomCommandResult {
    ProtocolTrace::get()
        .stale_commit_prevented
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    warn!("room command origin session superseded; refusing to commit");
    err("stale session origin; command refused")
}

/// Decide whether a result/abort targets a round that is no longer current.
/// `None` means the caller had no observed round (non-session callers) and is
/// not checked. `Some(expected)` must match exactly; a round that ended
/// (`None`) or a different active round is stale.
fn round_incarnation_refusal(
    expected: Option<uuid::Uuid>,
    current: Option<uuid::Uuid>,
) -> Option<RoomCommandResult> {
    match expected {
        Some(expected) if current != Some(expected) => Some(refuse_stale_round(expected, current)),
        _ => None,
    }
}

/// Refuse a result/abort that belongs to a round that is no longer current.
/// This is the last line of defence against a late packet from round A being
/// applied to round B after the room cycled through a fast start/end.
fn refuse_stale_round(expected: uuid::Uuid, current: Option<uuid::Uuid>) -> RoomCommandResult {
    warn!(
        %expected,
        ?current,
        "room command targets a stale round; refusing to mutate the current round"
    );
    err("stale round; command targets a round that is no longer active")
}

/// Helper: broadcast a state change via `on_state_change`.
async fn broadcast_state_change(
    lc: &dyn RoomLifecycle,
    state: &InternalRoomState,
    chart: Option<i32>,
) {
    let room_state = state.to_client(chart);
    lc.broadcast(ServerCommand::ChangeState(room_state)).await;
    let stripped = state.stripped();
    let state_desc = match stripped {
        phira_mp_common::StrippedRoomState::SelectingChart => "selecting_chart",
        phira_mp_common::StrippedRoomState::WaitingForReady => "waiting_for_ready",
        phira_mp_common::StrippedRoomState::Playing => "playing",
    };
    lc.publish_update(PartialRoomData {
        state: Some(stripped),
        ..Default::default()
    })
    .await;
    lc.publish_runtime_event(crate::event_bus::MpEvent::RoomStateChanged {
        room_id: lc.room().id.clone(),
        state: state_desc.to_string(),
    });
}

/// Save round history and produce the in-memory PlayRound for this round.
/// Returns Some(PlayRound) if there was a Playing round to save.
///
/// The returned PlayRound is the authoritative in-memory record of the round
/// that just completed — the settlement ranking must render THIS round's
/// results, not a re-read of `play_history.last()`, so a slow/failed
/// PostgreSQL commit can never make the ranking fall back to an earlier round.
async fn save_round_history(
    lc: &dyn RoomLifecycle,
    lifecycle: &mut InternalRoomState,
    current_round_id: &mut Option<uuid::Uuid>,
    chart: Option<i32>,
    chart_name: Option<&str>,
    display_names: &HashMap<i32, String>,
) -> Option<crate::room::PlayRound> {
    let round_id = current_round_id.unwrap_or(uuid::Uuid::nil());
    let (chart_id, chart_name_str, results, aborted) = {
        match &*lifecycle {
            InternalRoomState::Playing { results, aborted } => {
                let (cid, cn) = match chart {
                    Some(cid) => (cid, chart_name.unwrap_or("?").to_string()),
                    None => return None,
                };
                let results = results.clone();
                let aborted = aborted.clone();
                (cid, cn, results, aborted)
            }
            _ => return None,
        }
    };

    // 收集用户名
    let mut users_map: HashMap<i32, String> = HashMap::new();
    let room_ref = lc.room();
    for u in lc.users().await {
        let name = display_names
            .get(&u.id)
            .cloned()
            .unwrap_or_else(|| u.name.clone());
        users_map.insert(u.id, name);
    }

    let mut play_results = Vec::new();
    for (uid, rec) in &results {
        // A non-finite f32 serializes as JSON null and corrupts the stored
        // payload. Sanitize before persistence even though the wire decoder
        // already rejects NaN/Inf.
        if !rec.accuracy.is_finite() || !rec.std.is_finite() || !rec.std_score.is_finite() {
            warn!(
                user = *uid,
                "non-finite result sanitized before persistence"
            );
        }
        play_results.push(crate::room::PlayResult {
            user_id: *uid,
            record_id: rec.id,
            user_name: users_map
                .get(uid)
                .cloned()
                .unwrap_or_else(|| format!("{}", uid)),
            score: rec.score,
            accuracy: if rec.accuracy.is_finite() {
                rec.accuracy
            } else {
                0.0
            },
            perfect: rec.perfect,
            good: rec.good,
            bad: rec.bad,
            miss: rec.miss,
            max_combo: rec.max_combo,
            full_combo: rec.full_combo,
            aborted: false,
            std: if rec.std.is_finite() { rec.std } else { 0.0 },
            std_score: if rec.std_score.is_finite() {
                rec.std_score
            } else {
                0.0
            },
        });
    }
    for uid in &aborted {
        if !results.contains_key(uid) {
            play_results.push(crate::room::PlayResult {
                user_id: *uid,
                record_id: 0,
                user_name: users_map
                    .get(uid)
                    .cloned()
                    .unwrap_or_else(|| format!("{}", uid)),
                score: 0,
                accuracy: 0.0,
                perfect: 0,
                good: 0,
                bad: 0,
                miss: 0,
                max_combo: 0,
                full_combo: false,
                aborted: true,
                std: 0.0,
                std_score: 0.0,
            });
        }
    }

    // --- Persist round results through the persistence worker ---
    // The worker commits all results and the round close in one PostgreSQL
    // transaction and only returns success after the commit. The caller
    // therefore learns whether the round was durably persisted.
    //
    // All results are batched into a single RoundCompleted event so that
    // partial commits are impossible — either the whole round persists
    // or none of it does.
    let finished_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let event = crate::persistence::PersistenceEvent::RoundCompleted {
        round_uuid: round_id.to_string(),
        room_id: room_ref.id.to_string(),
        event_id: uuid::Uuid::new_v4().to_string(),
        results: play_results.clone(),
        finished_at,
        aborted_users: aborted.iter().copied().collect(),
    };
    let any_failed = !lc.enqueue_round_completed(event).await;
    if any_failed {
        warn!(
            room = %room_ref.id,
            round_id = %round_id,
            "failed to commit RoundCompleted to PostgreSQL"
        );
    }

    let persistence_status = if any_failed {
        crate::room::PersistenceStatus::Failed
    } else {
        crate::room::PersistenceStatus::DatabaseCommitted
    };

    let round = crate::room::PlayRound {
        round_id,
        chart_id,
        chart_name: chart_name_str,
        results: play_results,
        persistence_status,
    };

    // In-memory play_history is the settlement/display cache and must always
    // reflect the round that just completed. The durable store is PostgreSQL
    // (via the RoundCompleted commit above) — a failed commit must NOT leave
    // the settlement ranking pointing at an earlier round. PersistenceStatus
    // still records the commit outcome so callers can observe durability.
    room_ref.play_history.push(round.clone()).await;
    if any_failed {
        warn!(
            room = %room_ref.id,
            round_id = %round_id,
            "round not durably persisted (Failed); kept in-memory for settlement"
        );
    }
    Some(round)
}

/// Ready 检查结果——区分等待、成功开始、开始失败。
enum ReadyCheckOutcome {
    /// 尚未全员 Ready（或不在 WaitForReady），没有新的开赛尝试。
    Waiting,
    /// 全员 Ready（或 admin 强开）且持久化 open_round 成功，房间已进入 Playing。
    Started,
    /// 全员 Ready 但持久化 open_round 失败——房间退回 WaitingForReady，此前
    /// 已 Ready 的客户端必须收到 CancelReady 以收敛本地 Ready 状态。
    StartFailed,
}

/// Check if all users are ready (transition to Playing) or all have finished (transition to SelectChart).
///
/// `deadline` is the absolute actor deadline of the command that triggered the
/// check. The durable round-open write is bounded by the remaining
/// budget so a stalled database cannot wedge the room actor forever.
///
/// 返回 [`ReadyCheckOutcome`] 供调用方区分等待/成功/失败——round
/// open 失败时此前已 Ready 的用户会收到 CancelReady，避免客户端与服务器
/// Ready 状态发散。
/// Tournament rooms only open with an explicit admin start; a fully-ready
/// player set stays in WaitForReady for the external orchestrator.
/// Room monitors are observers: their Ready/CancelReady is a silent no-op
/// (DEC-02). Kept as a tiny predicate so the behaviour is unit-testable
/// without constructing a full actor.
fn is_room_monitor(as_: &crate::room_actor::actor::RoomActorState, user_id: i32) -> bool {
    as_.state.members.monitors.contains(&user_id)
}

/// DEC-05: a hostless room promotes its first ordinary player to host.
///
/// This is the only automatic host assignment. It runs in `AddUser` without
/// broadcasting anything; the join path observes the new host and defers the
/// single `ChangeHost(true)` to the post-response compat queue so it can never
/// arrive before `JoinRoom(Ok)`. Monitors are never eligible.
fn should_promote_first_player(
    host_id: Option<i32>,
    player_count_before_add: usize,
    monitor: bool,
) -> bool {
    !monitor && host_id.is_none() && player_count_before_add == 0
}

async fn check_all_ready(
    lc: &dyn RoomLifecycle,
    as_: &mut crate::room_actor::actor::RoomActorState,
    deadline: std::time::Instant,
) -> ReadyCheckOutcome {
    // Clone the lifecycle to check state
    let lifecycle = as_.state.lifecycle.clone();
    match &lifecycle {
        InternalRoomState::WaitForReady {
            started,
            admin_started,
        } => {
            // 只算玩家（非观战）——观战无需准备，不应阻塞开赛。
            let total: Vec<_> = lc.users().await;
            // A normal room must have at least one player. An empty player set
            // makes `all(started)` vacuously true and must never open a round.
            if total.is_empty() {
                debug!(room = %lc.room().id, "cannot start: no players in room");
                return ReadyCheckOutcome::Waiting;
            }
            let ready_count = total.iter().filter(|it| started.contains(&it.id)).count();
            let all_ready = ready_count == total.len();
            if !all_ready {
                debug!(
                    room = %lc.room().id, ready = ready_count, total = total.len(),
                    "waiting for ready"
                );
            } else if as_.state.control.tournament && !*admin_started {
                debug!(
                    room = %lc.room().id,
                    "all players ready; waiting for an explicit tournament start"
                );
            }
            // Admin start (force start) skips the per-user ready check — all
            // players are moved directly into the game without waiting for Ready.
            // Tournament rooms never auto-start from the ready set; the external
            // orchestrator opens the round explicitly.
            if should_auto_start(as_.state.control.tournament, *admin_started, all_ready) {
                // All ready — transition to Playing
                let prev_ready_countdown = as_.state.ready_countdown_started_at.take();
                if *admin_started {
                    // Finish admin start
                    as_.state.control.admin_start_pending = false;
                    if let Some(host) = lc
                        .users()
                        .await
                        .iter()
                        .find(|u| as_.state.control.host_id == Some(u.id))
                    {
                        host.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                            .await;
                    }
                }
                let round_id = uuid::Uuid::new_v4();
                as_.state.round.round_id = Some(round_id);

                // --- open_round first (durable admission) ---
                // If open_round fails, revert state and return to WaitForReady
                // instead of transitioning to Playing without a persisted round.
                if let Some(rs) = &lc.room().round_store {
                    let rid = round_id.to_string();
                    let cid = as_.state.chart.unwrap_or(0);
                    let players: Vec<i32> = lc.users().await.into_iter().map(|u| u.id).collect();
                    let meta = crate::round_store::RoundMeta {
                        round_uuid: rid,
                        chart_id: cid,
                        chart_name: as_.state.chart_name.clone().unwrap_or_default(),
                        room_id: lc.room().id.to_string(),
                        players: players.clone(),
                        started_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0),
                        finished_at: None,
                    };
                    // Bound the durable DB write by the remaining deadline
                    // so a stalled database cannot wedge the room actor forever.
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    let open_outcome = if remaining.is_zero() {
                        Err("round open deadline elapsed".to_string())
                    } else {
                        match tokio::time::timeout(remaining, rs.open_round(&meta)).await {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(e)) => Err(e.to_string()),
                            Err(_) => Err("round open timed out".to_string()),
                        }
                    };
                    if let Err(e) = open_outcome {
                        warn!(
                            room = %lc.room().id, round = %round_id,
                            "round store: failed to open round, aborting game start: {e}"
                        );
                        // 记录本次开赛尝试前已 Ready 的用户——round
                        // open 失败后这些用户的服务端 Ready 状态将被清除，必须向
                        // 客户端发送 CancelReady 收敛本地状态。
                        let ready_before: Vec<i32> = {
                            if let InternalRoomState::WaitForReady { started, .. } =
                                &as_.state.lifecycle
                            {
                                started.iter().copied().collect()
                            } else {
                                Vec::new()
                            }
                        };
                        // Clear the ready set so the room returns to an
                        // explicitly retryable WaitingForReady instead of a
                        // full-ready dead state where no further start can occur.
                        if let InternalRoomState::WaitForReady {
                            started,
                            admin_started,
                        } = &mut as_.state.lifecycle
                        {
                            started.clear();
                            *admin_started = false;
                        }
                        as_.state.round.round_id = None;
                        // A failed open_round must not leave a pending admin
                        // start behind: the room has been forced back to
                        // WaitForReady with admin_started=false, so keeping the
                        // flag true would brick the next start attempt.
                        as_.state.control.admin_start_pending = false;
                        as_.state.ready_countdown_started_at = prev_ready_countdown;
                        lc.room()
                            .send_system_msg_simple("game-start-failed-retry")
                            .await;
                        broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                        // 向此前所有已 Ready 的用户发送官方 CancelReady，
                        // 使客户端本地 Ready 状态与服务器收敛（服务器 started 已清空）。
                        for uid in ready_before {
                            if let Some(u) = lc.users().await.into_iter().find(|u| u.id == uid) {
                                u.try_send(
                                    ServerCommand::Message(Message::CancelReady { user: uid }),
                                    room_seq(lc),
                                )
                                .await;
                            }
                        }
                        return ReadyCheckOutcome::StartFailed;
                    }
                }

                info!(room = lc.room().id.to_string(), round = %round_id, "game start");
                lc.publish_runtime_event(crate::event_bus::MpEvent::GameStarted {
                    room_id: lc.room().id.clone(),
                    round_id: round_id.to_string(),
                });
                lc.send_msg(Message::StartPlaying).await;
                lc.reset_game_time().await;
                as_.state.lifecycle = InternalRoomState::Playing {
                    results: HashMap::new(),
                    aborted: HashSet::new(),
                };
                as_.state.playing_started_at = Some(now_ms());
                set_playing_deadline(as_, lc);
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                return ReadyCheckOutcome::Started;
            }
            // 未满员（或非 admin 强开）——仍处于 WaitForReady。
            ReadyCheckOutcome::Waiting
        }
        InternalRoomState::Playing { results, aborted } => {
            if lc
                .users()
                .await
                .into_iter()
                .all(|it| results.contains_key(&it.id) || aborted.contains(&it.id))
            {
                let rid = as_.state.round.round_id;
                let completed_round = save_round_history(
                    lc,
                    &mut as_.state.lifecycle,
                    &mut as_.state.round.round_id,
                    as_.state.chart,
                    as_.state.chart_name.as_deref(),
                    &as_.display_names,
                )
                .await;
                if let Some(round) = &completed_round {
                    lc.publish_room_event(RoomEvent::StartRound {
                        room: lc.room().id.clone(),
                        round: crate::room::protocol_round(round),
                    })
                    .await;
                }

                // Round close is now part of the atomic commit_round_completed
                // transaction inside the PersistenceWorker — no separate
                // close_round call needed here.

                // 触发 RoundComplete 事件
                if let Some(pm) = &lc.room().plugin_manager {
                    pm.dispatch_event(PluginEvent::RoundComplete {
                        room_id: lc.room().id.to_string(),
                        chart_id: as_.state.chart.unwrap_or(0),
                        chart_name: as_.state.chart_name.clone().unwrap_or_default(),
                    })
                    .await;
                }

                // Domain event for round completion
                if let Some(round_uuid) = rid {
                    lc.publish_runtime_event(crate::event_bus::MpEvent::RoundCompleted {
                        room_id: lc.room().id.clone(),
                        round_id: round_uuid.to_string(),
                    });
                }

                // 发送结算排行（本地化）——以刚结算的 round 为准，不依赖
                // play_history 缓存（结算显示的是当前局真实成绩，绝不被旧轮覆盖）。
                // 赛事模式抑制每轮结算广播——由 PPB 统一汇总结算展示。
                if !as_.state.control.tournament {
                    {
                        if let Some(last) = &completed_round {
                            let mut sorted = last.results.clone();
                            sorted.sort_by(|a, b| b.score.cmp(&a.score));
                            for user in lc.users().await.into_iter().chain(lc.monitors().await) {
                                let lang = user.lang.clone();
                                // 标题行
                                {
                                    let mut args = fluent::FluentArgs::new();
                                    args.set("chart_name", &last.chart_name);
                                    let content = crate::l10n::translate_system(
                                        &lang,
                                        "result-ranking-title",
                                        &args,
                                    );
                                    user.try_send(
                                        ServerCommand::Message(Message::Chat { user: 0, content }),
                                        room_seq(lc),
                                    )
                                    .await;
                                }
                                // 每位玩家两行
                                for (i, rr) in sorted.iter().enumerate() {
                                    let status_str = if rr.aborted {
                                        crate::l10n::translate_system(
                                            &lang,
                                            "result-aborted",
                                            &fluent::FluentArgs::new(),
                                        )
                                    } else {
                                        String::new()
                                    };
                                    let fc_str = if rr.full_combo {
                                        crate::l10n::translate_system(
                                            &lang,
                                            "result-fc",
                                            &fluent::FluentArgs::new(),
                                        )
                                    } else {
                                        String::new()
                                    };
                                    let mut args = fluent::FluentArgs::new();
                                    args.set("rank", (i + 1) as i64);
                                    args.set("name", &rr.user_name);
                                    args.set("score", rr.score);
                                    args.set("accuracy", format!("{:.2}", rr.accuracy * 100.0));
                                    args.set("std", format!("{:.1}", rr.std * 1000.0));
                                    args.set("fc", &fc_str);
                                    args.set("status", &status_str);
                                    let content = crate::l10n::translate_system(
                                        &lang,
                                        "result-player-line",
                                        &args,
                                    );
                                    user.try_send(
                                        ServerCommand::Message(Message::Chat { user: 0, content }),
                                        room_seq(lc),
                                    )
                                    .await;
                                    let mut args2 = fluent::FluentArgs::new();
                                    args2.set("perfect", rr.perfect);
                                    args2.set("good", rr.good);
                                    args2.set("bad", rr.bad);
                                    args2.set("miss", rr.miss);
                                    args2.set("max_combo", rr.max_combo);
                                    let content = crate::l10n::translate_system(
                                        &lang,
                                        "result-detail-line",
                                        &args2,
                                    );
                                    user.try_send(
                                        ServerCommand::Message(Message::Chat { user: 0, content }),
                                        room_seq(lc),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                } // end !tournament（赛事模式抑制每轮结算广播）
                lc.send_msg(Message::GameEnd).await;
                as_.state.round.round_id = None;
                as_.state.ready_countdown_started_at = None;
                as_.state.playing_timeout_deadline = None;
                as_.state.reset_chart_duration();
                as_.state.playing_started_at = None;
                as_.state.progress_subscribers.clear();
                // Safety net: leaving Playing must always clear a stale pending
                // admin start, regardless of which path ended the round.
                as_.state.control.admin_start_pending = false;
                as_.state.lifecycle = InternalRoomState::SelectChart;
                if as_.state.control.cycle
                    && !as_.state.control.system_host
                    && !as_.state.control.tournament
                {
                    debug!(room = lc.room().id.to_string(), "cycling");
                    let users = lc.users().await;
                    let host_id = as_.state.control.host_id;
                    let new_host = {
                        if users.is_empty() {
                            None
                        } else {
                            let index = users
                                .iter()
                                .position(|it| Some(it.id) == host_id)
                                .map(|it| (it + 1) % users.len())
                                .unwrap_or_default();
                            users.into_iter().nth(index)
                        }
                    };
                    if let Some(new_host) = new_host {
                        let old_id = as_.state.control.host_id;
                        as_.state.control.host_id = Some(new_host.id);
                        as_.state.control.system_host = false;
                        lc.send_msg(Message::NewHost { user: new_host.id }).await;
                        if let Some(old_uid) = old_id {
                            if let Some(old) = lc.users().await.iter().find(|u| u.id == old_uid) {
                                old.try_send(ServerCommand::ChangeHost(false), room_seq(lc))
                                    .await;
                            }
                        }
                        new_host
                            .try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                            .await;
                        lc.publish_update(PartialRoomData {
                            host: Some(new_host.id),
                            ..Default::default()
                        })
                        .await;
                    }
                }
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
            }
            // Playing 分支的完成结算不是一次“开赛”，视为 Waiting（无新的 Started）。
            ReadyCheckOutcome::Waiting
        }
        _ => ReadyCheckOutcome::Waiting,
    }
}

/// Transition to Playing — unready players are marked aborted.
/// Used by the ready countdown timer and can be reused for other auto-start paths.
///
/// `deadline` bounds the durable round-open write so a stalled database
/// cannot wedge the room actor. Non-session callers (e.g. the ready-countdown
/// tick in the mailbox) pass `Instant::now() + 30s`.
pub(super) async fn force_start_playing(
    lc: &dyn RoomLifecycle,
    state: &mut crate::room_actor::actor::RoomState,
    deadline: std::time::Instant,
) {
    if !matches!(state.lifecycle, InternalRoomState::WaitForReady { .. }) {
        return;
    }
    // An empty player set makes the ready set vacuously complete. The normal
    // all-ready path already refuses this; the countdown force-start must use
    // the same rule so a monitor-only room can never open a round.
    if lc.users().await.is_empty() {
        debug!(room = %lc.room().id, "refusing force start: no players in room");
        state.ready_countdown_started_at = None;
        return;
    }
    // 强制开赛推进 lifecycle，递增序号保证其广播的 ChangeState
    // 不会被认证 cutover 误删。
    let _seq = bump_room_seq(lc, &mut *state).await;
    state.ready_countdown_started_at = None;

    // Collect unready players to abort
    let unready: HashSet<i32> = {
        let users = lc.users().await;
        let ready = match &state.lifecycle {
            InternalRoomState::WaitForReady { started, .. } => started.clone(),
            _ => HashSet::new(),
        };
        users
            .iter()
            .map(|u| u.id)
            .filter(|id| !ready.contains(id))
            .collect()
    };

    // If admin_started, restore host
    if let InternalRoomState::WaitForReady { admin_started, .. } = &state.lifecycle {
        if *admin_started {
            state.control.admin_start_pending = false;
            if let Some(host) = lc
                .users()
                .await
                .iter()
                .find(|u| state.control.host_id == Some(u.id))
            {
                host.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                    .await;
            }
        }
    }

    for id in &unready {
        info!(user = id, room = %lc.room().id, "auto-aborted (ready timeout)");
    }

    let round_id = uuid::Uuid::new_v4();
    state.round.round_id = Some(round_id);
    info!(room = lc.room().id.to_string(), round = %round_id, "game start (ready timeout)");

    // --- open_round first (durable admission) ---
    // If open_round fails, revert state and return instead of
    // transitioning to Playing without a persisted round.
    if let Some(rs) = &lc.room().round_store {
        let rid = round_id.to_string();
        let cid = state.chart.unwrap_or(0);
        let players: Vec<i32> = lc.users().await.into_iter().map(|u| u.id).collect();
        let meta = crate::round_store::RoundMeta {
            round_uuid: rid,
            chart_id: cid,
            chart_name: state.chart_name.clone().unwrap_or_default(),
            room_id: lc.room().id.to_string(),
            players,
            started_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            finished_at: None,
        };
        // Bound the durable DB write by the remaining deadline.
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let open_outcome = if remaining.is_zero() {
            Err("round open deadline elapsed".to_string())
        } else {
            match tokio::time::timeout(remaining, rs.open_round(&meta)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("round open timed out".to_string()),
            }
        };
        if let Err(e) = open_outcome {
            warn!(
                room = %lc.room().id, round = %round_id,
                "round store: failed to open round, aborting force start: {e}"
            );
            // 记录强制开赛尝试前已 Ready 的用户——round open 失败后
            // 这些用户的服务端 Ready 状态将被清除，必须向客户端发送 CancelReady 收敛。
            let ready_before: Vec<i32> = {
                if let InternalRoomState::WaitForReady { started, .. } = &state.lifecycle {
                    started.iter().copied().collect()
                } else {
                    Vec::new()
                }
            };
            // Clear the ready set so the room returns to an explicitly
            // retryable WaitingForReady instead of a full-ready dead state.
            if let InternalRoomState::WaitForReady {
                started,
                admin_started,
            } = &mut state.lifecycle
            {
                started.clear();
                *admin_started = false;
            }
            state.round.round_id = None;
            state.ready_countdown_started_at = None;
            lc.room()
                .send_system_msg_simple("game-start-failed-retry")
                .await;
            broadcast_state_change(lc, &state.lifecycle, state.chart).await;
            // 向此前已 Ready 的用户发送官方 CancelReady，收敛客户端状态。
            for uid in ready_before {
                if let Some(u) = lc.users().await.into_iter().find(|u| u.id == uid) {
                    u.try_send(
                        ServerCommand::Message(Message::CancelReady { user: uid }),
                        room_seq(lc),
                    )
                    .await;
                }
            }
            return;
        }
    }

    lc.publish_runtime_event(crate::event_bus::MpEvent::GameStarted {
        room_id: lc.room().id.clone(),
        round_id: round_id.to_string(),
    });

    lc.send_msg(Message::StartPlaying).await;
    lc.reset_game_time().await;

    let results = HashMap::new();
    let mut aborted = HashSet::new();
    for id in unready {
        aborted.insert(id);
    }
    state.lifecycle = InternalRoomState::Playing { results, aborted };
    state.playing_started_at = Some(now_ms());
    // Set playing timeout
    {
        let offset_secs = lc.playing_timeout_offset_secs();
        if offset_secs > 0 {
            let chart_id = state.chart.unwrap_or(0);
            let duration_secs = state.chart_duration.unwrap_or(DEFAULT_CHART_DURATION);
            let total_ms = (duration_secs + offset_secs as f64) * 1000.0;
            state.playing_timeout_deadline = Some(now_ms() + total_ms as i64);
            debug!(
                chart = chart_id, duration = %duration_secs, offset = offset_secs,
                "playing timeout set (force)"
            );
        }
    }
    broadcast_state_change(lc, &state.lifecycle, state.chart).await;

    lc.dispatch_plugin_event(PluginEvent::GameStart {
        user_id: 0,
        room_id: lc.room().id.to_string(),
    })
    .await;

    // If every player was unready (all aborted), end the round immediately so a
    // direct caller cannot leave the room stuck in Playing until the timeout.
    let all_aborted = match &state.lifecycle {
        InternalRoomState::Playing { results, aborted } => {
            let users = lc.users().await;
            !users.is_empty()
                && users
                    .iter()
                    .all(|u| results.contains_key(&u.id) || aborted.contains(&u.id))
        }
        _ => false,
    };
    if all_aborted {
        // No display-name map is available on this path; aborted records are
        // name-less but the room transitions correctly.
        force_end_playing(lc, state, &std::collections::HashMap::new()).await;
    }
}

/// End the playing phase due to timeout. Unfinished players are marked aborted,
/// then the round is saved and transitioned back to SelectChart.
pub(super) async fn force_end_playing(
    lc: &dyn RoomLifecycle,
    state: &mut crate::room_actor::actor::RoomState,
    display_names: &std::collections::HashMap<i32, String>,
) {
    if !matches!(state.lifecycle, InternalRoomState::Playing { .. }) {
        return;
    }
    // 强制结算推进 lifecycle，递增序号保证其广播的 ChangeState
    // 不会被认证 cutover 误删。
    let _seq = bump_room_seq(lc, &mut *state).await;
    // Remove unfinished and un-aborted players by adding them to aborted
    if let InternalRoomState::Playing {
        ref mut results,
        ref mut aborted,
    } = &mut state.lifecycle
    {
        let users = lc.users().await;
        for u in &users {
            if !results.contains_key(&u.id) {
                aborted.insert(u.id);
                info!(user = u.id, room = %lc.room().id, "aborted by playing timeout");
            }
        }
    }
    // Now check_all_ready will see all as finished/aborted and transition
    // But we need actor_state for this — clone the lifecycle and check
    let all_done = match &state.lifecycle {
        InternalRoomState::Playing { results, aborted } => {
            let users = lc.users().await;
            users
                .iter()
                .all(|u| results.contains_key(&u.id) || aborted.contains(&u.id))
        }
        _ => true,
    };
    if all_done {
        // Save round history directly
        if let InternalRoomState::Playing { .. } = &state.lifecycle {
            let round_uuid = state.round.round_id;
            let completed_round = save_round_history(
                lc,
                &mut state.lifecycle,
                &mut state.round.round_id,
                state.chart,
                state.chart_name.as_deref(),
                display_names,
            )
            .await;
            if let Some(round) = &completed_round {
                lc.publish_room_event(RoomEvent::StartRound {
                    room: lc.room().id.clone(),
                    round: crate::room::protocol_round(round),
                })
                .await;
            }
            // RoundComplete parity with the normal end path.
            if let Some(pm) = &lc.room().plugin_manager {
                pm.dispatch_event(PluginEvent::RoundComplete {
                    room_id: lc.room().id.to_string(),
                    chart_id: state.chart.unwrap_or(0),
                    chart_name: state.chart_name.clone().unwrap_or_default(),
                })
                .await;
            }
            if let Some(round_uuid) = round_uuid {
                lc.publish_runtime_event(crate::event_bus::MpEvent::RoundCompleted {
                    room_id: lc.room().id.clone(),
                    round_id: round_uuid.to_string(),
                });
            }
        }
        // Round close is now part of the atomic commit_round_completed
        // transaction inside the PersistenceWorker — no separate
        // close_round call needed here.
        state.round.round_id = None;
        state.ready_countdown_started_at = None;
        state.playing_timeout_deadline = None;
        state.reset_chart_duration();
        state.playing_started_at = None;
        state.progress_subscribers.clear();
        lc.send_msg(Message::GameEnd).await;
        state.lifecycle = InternalRoomState::SelectChart;
        state.control.admin_start_pending = false;
        if state.control.cycle && !state.control.system_host && !state.control.tournament {
            debug!(room = lc.room().id.to_string(), "cycling");
            let users = lc.users().await;
            let host_id = state.control.host_id;
            let new_host = {
                if users.is_empty() {
                    None
                } else {
                    let index = users
                        .iter()
                        .position(|it| Some(it.id) == host_id)
                        .map(|it| (it + 1) % users.len())
                        .unwrap_or_default();
                    users.into_iter().nth(index)
                }
            };
            if let Some(new_host) = new_host {
                let old_id = state.control.host_id;
                state.control.host_id = Some(new_host.id);
                state.control.system_host = false;
                lc.send_msg(Message::NewHost { user: new_host.id }).await;
                if let Some(old_uid) = old_id {
                    if let Some(old) = lc.users().await.iter().find(|u| u.id == old_uid) {
                        old.try_send(ServerCommand::ChangeHost(false), room_seq(lc))
                            .await;
                    }
                }
                new_host
                    .try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                    .await;
                lc.publish_update(PartialRoomData {
                    host: Some(new_host.id),
                    ..Default::default()
                })
                .await;
            }
        }
        broadcast_state_change(lc, &state.lifecycle, state.chart).await;
    }
}

pub(super) struct RoomCommandHandler;

impl RoomCommandHandler {
    /// Execute a command against actor-owned state.
    /// Room is used only for broadcast/send and user management.
    pub(super) async fn execute_with_actor(
        mut ctx: RoomCommandContext<'_>,
        command: &RoomActorCommand,
    ) -> RoomCommandResult {
        let lc: &dyn RoomLifecycle = ctx.lc;

        match command {
            RoomActorCommand::SetLock {
                room_id,
                locked,
                actor_user_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // Never mutate lock state after the absolute actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *actor_user_id).await {
                    return refuse_stale_origin();
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.set_locked(*locked);
                lc.publish_update(PartialRoomData {
                    lock: Some(*locked),
                    ..Default::default()
                })
                .await;
                lc.publish_runtime_event(crate::event_bus::MpEvent::RoomLocked {
                    room_id: room_id.clone().try_into().unwrap(),
                    locked: *locked,
                });
                // 插件事件是 response-after——权威状态提交 + 官方消息
                // 同步返回后，插件回调绝不阻塞 Actor reply。
                lc.dispatch_plugin_event_after(
                    format!("room-modify-lock-{room_id}-{actor_user_id}"),
                    PluginEvent::RoomModify {
                        user_id: *actor_user_id,
                        room_id: room_id.to_string(),
                        data: json!({"action":"lock","value":*locked}).to_string(),
                    },
                );
                ok(RoomCommandPayload::LockChanged {
                    room_id: room_id.clone().to_string(),
                    locked: *locked,
                })
            }

            RoomActorCommand::SetCycle {
                room_id,
                cycle,
                actor_user_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // Never mutate cycle state after the absolute actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *actor_user_id).await {
                    return refuse_stale_origin();
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.set_cycle(*cycle);
                lc.publish_update(PartialRoomData {
                    cycle: Some(*cycle),
                    ..Default::default()
                })
                .await;
                lc.publish_runtime_event(crate::event_bus::MpEvent::RoomCycled {
                    room_id: room_id.clone().try_into().unwrap(),
                    cycle: *cycle,
                });
                // 插件事件是 response-after——绝不阻塞 Actor reply。
                lc.dispatch_plugin_event_after(
                    format!("room-modify-cycle-{room_id}-{actor_user_id}"),
                    PluginEvent::RoomModify {
                        user_id: *actor_user_id,
                        room_id: room_id.to_string(),
                        data: json!({"action":"cycle","value":*cycle}).to_string(),
                    },
                );
                ok(RoomCommandPayload::CycleChanged {
                    room_id: room_id.clone().to_string(),
                    cycle: *cycle,
                })
            }

            RoomActorCommand::SetHidden {
                room_id, hidden, ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.set_hidden(*hidden);
                lc.dispatch_plugin_event_after(
                    format!("room-modify-hidden-{room_id}"),
                    PluginEvent::RoomModify {
                        user_id: 0,
                        room_id: room_id.to_string(),
                        data: json!({"action":"hidden","value":*hidden}).to_string(),
                    },
                );
                ok(RoomCommandPayload::HiddenChanged {
                    room_id: room_id.clone().to_string(),
                    hidden: *hidden,
                })
            }

            RoomActorCommand::SetHost {
                room_id, target_id, ..
            } => {
                let as_ = ctx.expect_actor_state();
                // Find the target user (if any) and get display name from actor_state
                let (_host_id, host_name, system_host) = match target_id {
                    Some(uid) => {
                        // Refuse to promote a non-member: that would leave an
                        // orphan host id that no connection owns.
                        let users = lc.users().await;
                        if !users.iter().any(|u| u.id == *uid) {
                            return err("target is not a room member");
                        }
                        // Only advance the room sequence once the command is
                        // certain to commit.
                        let _seq = bump_room_seq(lc, &mut as_.state).await;
                        let fallback_name =
                            users.iter().find(|u| u.id == *uid).map(|u| u.name.clone());
                        let name = as_
                            .display_names
                            .get(uid)
                            .cloned()
                            .or(fallback_name)
                            .unwrap_or_else(|| uid.to_string());
                        // Send messages directly via Room broadcast
                        let name_clone = name.clone();
                        if as_.state.control.host_id.is_some() {
                            lc.room()
                                .send_system_msg(&|lang| {
                                    let mut a = fluent::FluentArgs::new();
                                    a.set("name", &name_clone);
                                    crate::l10n::translate_system(lang, "host-transferred-to", &a)
                                })
                                .await;
                        } else {
                            lc.room()
                                .send_system_msg(&|lang| {
                                    let mut a = fluent::FluentArgs::new();
                                    a.set("name", &name_clone);
                                    crate::l10n::translate_system(lang, "user-became-host", &a)
                                })
                                .await;
                        }
                        // Notify old host
                        if let Some(old_uid) = as_.state.control.host_id {
                            if old_uid != *uid {
                                if let Some(old) = lc.users().await.iter().find(|u| u.id == old_uid)
                                {
                                    old.try_send(ServerCommand::ChangeHost(false), room_seq(lc))
                                        .await;
                                }
                            }
                        }
                        // Set new host in actor state
                        as_.state.control.host_id = Some(*uid);
                        as_.state.control.system_host = false;
                        // Announce
                        lc.send_msg(Message::NewHost { user: *uid }).await;
                        if let Some(u) = lc.users().await.iter().find(|u| u.id == *uid) {
                            u.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                                .await;
                        }
                        lc.publish_update(PartialRoomData {
                            host: Some(*uid),
                            ..Default::default()
                        })
                        .await;
                        (Some(*uid), name, false)
                    }
                    None => {
                        let _seq = bump_room_seq(lc, &mut as_.state).await;
                        lc.room().send_system_msg_simple("host-set-to-system").await;
                        // Notify old host
                        if let Some(old_uid) = as_.state.control.host_id {
                            if let Some(old) = lc.users().await.iter().find(|u| u.id == old_uid) {
                                old.try_send(ServerCommand::ChangeHost(false), room_seq(lc))
                                    .await;
                            }
                        }
                        as_.state.control.host_id = None;
                        as_.state.control.system_host = true;
                        lc.send_msg(Message::NewHost { user: -1 }).await;
                        lc.publish_update(PartialRoomData {
                            host: Some(-1),
                            ..Default::default()
                        })
                        .await;
                        (None, "?".to_string(), true)
                    }
                };
                lc.publish_runtime_event(crate::event_bus::MpEvent::HostChanged {
                    room_id: room_id.clone().try_into().unwrap(),
                    host: *target_id,
                });
                ok(RoomCommandPayload::HostChanged {
                    room_id: room_id.clone().to_string(),
                    host: *target_id,
                    host_name,
                    host_is_system: system_host,
                })
            }

            RoomActorCommand::SetEndpoint {
                room_id, endpoint, ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                let endpoint = endpoint.clone();
                as_.state.control.phira_api_endpoint = endpoint.clone();
                ok(RoomCommandPayload::EndpointChanged {
                    room_id: room_id.clone().to_string(),
                    endpoint: endpoint.clone().unwrap_or_default(),
                    endpoint_override: endpoint.clone(),
                    using_room_override: false,
                })
            }

            RoomActorCommand::CloseRoom { room_id: _, .. } => {
                // 权威状态变更前递增序号。
                {
                    let as_ = ctx.expect_actor_state();
                    let _seq = bump_room_seq(lc, &mut as_.state).await;
                }
                lc.room()
                    .send_system_msg_simple("room-closed-by-admin")
                    .await;
                for user in lc.users().await {
                    user.clear_room().await;
                    lc.record_playtime_room_leave(user.id);
                    user.try_send(ServerCommand::LeaveRoom(Ok(())), room_seq(lc))
                        .await;
                    lc.publish_room_event(RoomEvent::LeaveRoom {
                        room: lc.room().id.clone(),
                        user: user.id,
                    })
                    .await;
                }
                for monitor in lc.monitors().await {
                    monitor.clear_room().await;
                    monitor
                        .try_send(ServerCommand::LeaveRoom(Ok(())), room_seq(lc))
                        .await;
                }
                {
                    // Clear authoritative actor state before the room is removed
                    // so a stale Arc<Room> cannot expose residual members.
                    let as_ = ctx.expect_actor_state();
                    as_.player_data.clear();
                    as_.display_names.clear();
                    as_.state.members.users.clear();
                    as_.state.members.monitors.clear();
                    as_.state.progress_subscribers.clear();
                    as_.state.progress_notice_state.clear();
                }
                lc.remove_room(&lc.room().id).await;
                lc.dispatch_plugin_event(PluginEvent::RoomModify {
                    user_id: 0,
                    room_id: lc.room().id.to_string(),
                    data: json!({"action":"closed"}).to_string(),
                })
                .await;
                ok(RoomCommandPayload::RoomClosed {
                    room_id: lc.room().id.to_string(),
                })
            }

            RoomActorCommand::KickUser {
                room_id, target_id, ..
            } => {
                let users = lc.users().await;
                let monitors = lc.monitors().await;
                let user = match users
                    .into_iter()
                    .chain(monitors)
                    .find(|u| u.id == *target_id)
                {
                    Some(u) => u,
                    None => return err("user not in room"),
                };
                let name = user.name.clone();
                lc.room()
                    .send_system_msg(&|lang| {
                        let mut a = fluent::FluentArgs::new();
                        a.set("name", &name);
                        crate::l10n::translate_system(lang, "user-kicked-from-room", &a)
                    })
                    .await;
                // 权威成员移除前递增序号。
                {
                    let as_ = ctx.expect_actor_state();
                    let _seq = bump_room_seq(lc, &mut as_.state).await;
                }
                let was_monitor = user.monitor;
                let should_drop =
                    lc.on_user_leave(&user).await && !lc.room().control_snapshot().persistent_empty;
                user.try_send(ServerCommand::LeaveRoom(Ok(())), room_seq(lc))
                    .await;
                if !was_monitor {
                    // Publish before removing the room so monitors never see a
                    // LeaveRoom event for a room that no longer exists.
                    lc.publish_room_event(RoomEvent::LeaveRoom {
                        room: lc.room().id.clone(),
                        user: *target_id,
                    })
                    .await;
                }
                if should_drop {
                    lc.remove_room(&lc.room().id).await;
                }
                // Clean up cached player data and display names for the kicked user.
                let as_ = ctx.expect_actor_state();
                as_.player_data.remove(target_id);
                as_.display_names.remove(target_id);
                // Identity-scoped membership removal: the same account id may
                // be present as a player and as a GameMonitor (`-id`), so a
                // monitor kick must never delete the player entry (and vice
                // versa). Use the identity recorded on the removed member.
                if was_monitor {
                    as_.state.members.monitors.retain(|id| *id != *target_id);
                } else {
                    as_.state.members.users.retain(|id| *id != *target_id);
                }
                as_.state.progress_subscribers.remove(target_id);
                as_.state.progress_notice_state.remove(target_id);
                // Host transfer when the kicked user was the host (same
                // choke-point rule as RemoveUser): hand the host to the next
                // remaining player, or revert to the system host when no player
                // remains (persistent empty room or monitor-only room).
                // Tournament rooms never promote a member; the orchestrator
                // assigns the next host through SetHost.
                let was_host = as_.state.control.host_id == Some(*target_id);
                if !should_drop && was_host {
                    if should_auto_transfer_host(
                        as_.state.control.tournament,
                        was_host,
                        should_drop,
                    ) {
                        let remaining = lc.users().await;
                        if let Some(next) = remaining.into_iter().next() {
                            let _seq = bump_room_seq(lc, &mut as_.state).await;
                            as_.state.control.host_id = Some(next.id);
                            as_.state.control.system_host = false;
                            let next_name = next.name.clone();
                            lc.room()
                                .send_system_msg(&|lang| {
                                    let mut a = fluent::FluentArgs::new();
                                    a.set("name", &next_name);
                                    crate::l10n::translate_system(lang, "host-transferred-to", &a)
                                })
                                .await;
                            lc.send_msg(Message::NewHost { user: next.id }).await;
                            next.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                                .await;
                            lc.publish_update(PartialRoomData {
                                host: Some(next.id),
                                ..Default::default()
                            })
                            .await;
                        } else {
                            // No online player remains. A monitor may still keep
                            // the room alive; the host must not stay pointing at
                            // an offline user (DEC-05).
                            release_host_to_system(lc, &mut as_.state).await;
                        }
                    } else {
                        release_host_to_system(lc, &mut as_.state).await;
                    }
                }
                lc.dispatch_plugin_event(PluginEvent::RoomModify {
                    user_id: *target_id,
                    room_id: room_id.clone().to_string(),
                    data: json!({"action":"kicked"}).to_string(),
                })
                .await;
                if !should_drop {
                    // A kicked player may have been the only blocker for
                    // starting/finishing; re-evaluate at the actor ordering point.
                    let kick_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(30);
                    let _ = check_all_ready(lc, as_, kick_deadline).await;
                }
                ok(RoomCommandPayload::UserKicked {
                    room_id: room_id.clone().to_string(),
                    user_id: *target_id,
                    user_name: user.name.clone(),
                    room_dropped: should_drop,
                })
            }

            RoomActorCommand::StartRoom { room_id, .. } => {
                let as_ = ctx.expect_actor_state();
                // Inline begin_admin_start using actor_state
                if as_.state.control.admin_start_pending {
                    return err("administrative start is already in progress");
                }
                if !matches!(as_.state.lifecycle, InternalRoomState::SelectChart) {
                    return err("room is not selecting a chart");
                }
                if as_.state.chart.is_none() {
                    return err("no chart selected");
                }

                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.control.admin_start_pending = true;
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;

                // Temporarily remove host privileges
                if let Some(host) = lc
                    .users()
                    .await
                    .iter()
                    .find(|u| as_.state.control.host_id == Some(u.id))
                {
                    host.try_send(ServerCommand::ChangeHost(false), room_seq(lc))
                        .await;
                }

                lc.reset_game_time().await;
                lc.send_msg(Message::GameStart { user: 0 }).await;
                lc.room().send_system_msg_simple("admin-started-game").await;
                as_.state.lifecycle = InternalRoomState::WaitForReady {
                    started: HashSet::new(),
                    admin_started: true,
                };
                as_.state.ready_countdown_started_at = Some(now_ms());
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                let _ = check_all_ready(
                    lc,
                    as_,
                    std::time::Instant::now() + std::time::Duration::from_secs(30),
                )
                .await;
                lc.dispatch_plugin_event(PluginEvent::GameStart {
                    user_id: 0,
                    room_id: room_id.clone().to_string(),
                })
                .await;
                ok(RoomCommandPayload::RoomStarted {
                    room_id: room_id.clone().to_string(),
                })
            }

            RoomActorCommand::EnterReadyPhase { room_id, .. } => {
                let as_ = ctx.expect_actor_state();
                // 进入准备阶段：仅 SelectChart 可进入；与 StartRoom（admin 强开）
                // 不同，这里 `admin_started=false`，不跳过玩家准备检查。
                if !matches!(as_.state.lifecycle, InternalRoomState::SelectChart) {
                    return err("room is not selecting a chart");
                }
                if as_.state.control.admin_start_pending {
                    return err("administrative start is already in progress");
                }
                if as_.state.chart.is_none() {
                    return err("no chart selected");
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                // 官方 RequestStart 核心序列：reset_game_time →
                // Message::GameStart → WaitForReady → on_state_change。PMP
                // 扩展（ready_countdown）紧随其后；不调用 check_all_ready——
                // 单人/空房不应在无玩家 ready 时立即开赛，由 SetReady / 倒计时
                // 超时（run_lifecycle_maintenance）驱动后续开赛。
                lc.reset_game_time().await;
                lc.send_msg(Message::GameStart { user: 0 }).await;
                // 官方 RequestStart 把发起者（host）加入 started（session.rs
                // `started: once(host)`）——host 发起开赛时自己天然 ready。PMP
                // 的 EnterReadyPhase 是 CLI 命令，若 started 为空，广播
                // ChangeState(WaitingForReady) 后房主客户端 is_ready=is_host=true
                // 但服务器不知道房主已 ready，check_all_ready 判房主未 ready 而
                // Waiting，只能靠倒计时强开。这里把当前房主加入 started，与官方
                // host 发起 RequestStart 的语义对齐（非 admin 强开，跳过
                // admin_started 检查）。
                let mut started = HashSet::new();
                if let Some(host_id) = as_.state.control.host_id {
                    started.insert(host_id);
                    lc.send_msg(Message::Ready { user: host_id }).await;
                }
                as_.state.lifecycle = InternalRoomState::WaitForReady {
                    started,
                    admin_started: false,
                };
                as_.state.ready_countdown_started_at = Some(now_ms());
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                // GameStart 插件事件是 response-after——绝不阻塞 Actor reply。
                lc.dispatch_plugin_event_after(
                    format!("room-gamestart-{room_id}-admin-ready"),
                    PluginEvent::GameStart {
                        user_id: 0,
                        room_id: room_id.to_string(),
                    },
                );
                ok(RoomCommandPayload::RoomStarted {
                    room_id: room_id.clone().to_string(),
                })
            }

            RoomActorCommand::CancelStart { room_id, .. } => {
                let as_ = ctx.expect_actor_state();
                let canceled =
                    matches!(as_.state.lifecycle, InternalRoomState::WaitForReady { .. });
                if canceled {
                    // 权威状态变更前递增序号。
                    let _seq = bump_room_seq(lc, &mut as_.state).await;
                    // Restore host privileges if admin_started
                    if let InternalRoomState::WaitForReady { admin_started, .. } =
                        &as_.state.lifecycle
                    {
                        if *admin_started {
                            if let Some(host) = lc
                                .users()
                                .await
                                .iter()
                                .find(|u| as_.state.control.host_id == Some(u.id))
                            {
                                host.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                                    .await;
                            }
                        }
                    }
                    as_.state.control.admin_start_pending = false;
                    as_.state.ready_countdown_started_at = None;
                    as_.state.lifecycle = InternalRoomState::SelectChart;
                    lc.send_msg(Message::CancelGame { user: 0 }).await;
                    broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                }
                ok(RoomCommandPayload::CancelResult {
                    room_id: room_id.clone().to_string(),
                    canceled,
                })
            }

            RoomActorCommand::SetChart {
                room_id,
                chart_id,
                chart_name,
                actor_user_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                if !matches!(as_.state.lifecycle, InternalRoomState::SelectChart) {
                    return err("cannot set chart outside SelectChart state");
                }
                // Never mutate the selected chart after the absolute
                // actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *actor_user_id).await {
                    return refuse_stale_origin();
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.chart = Some(*chart_id);
                as_.state.chart_name = Some(chart_name.clone());
                // 换谱：旧谱面时长必须失效，新的探测结果写入前保持 Pending；
                // 旧谱的在途探测会被 expected_chart_id 拦截。
                as_.state.reset_chart_duration();
                lc.send_msg(Message::SelectChart {
                    user: *actor_user_id,
                    name: chart_name.clone(),
                    id: *chart_id,
                })
                .await;
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                lc.publish_update(phira_mp_common::PartialRoomData {
                    chart: Some(*chart_id),
                    ..Default::default()
                })
                .await;
                lc.publish_runtime_event(crate::event_bus::MpEvent::ChartSelected {
                    room_id: room_id.clone().try_into().unwrap(),
                    chart_id: *chart_id,
                });
                ok(RoomCommandPayload::ChartSelected {
                    room_id: room_id.clone().to_string(),
                    chart_id: *chart_id,
                })
            }

            RoomActorCommand::SetChartDuration {
                room_id,
                duration,
                expected_chart_id,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                if let Some(expected) = expected_chart_id {
                    if as_.state.chart != Some(*expected) {
                        debug!(room = %room_id, expected_chart = expected, current_chart = ?as_.state.chart, "ignoring stale chart duration probe");
                        return ok(RoomCommandPayload::ChartDurationSet);
                    }
                }
                let previous = as_.state.chart_duration_state;
                let ready = match duration {
                    None => {
                        as_.state.mark_chart_duration_unavailable();
                        false
                    }
                    Some(seconds) => {
                        let plausible = if expected_chart_id.is_some() {
                            // 探测路径：必须通过合理性闸门（拦极小值/异常大值）。
                            chart_duration_is_plausible(*seconds)
                        } else {
                            // 内部调用（如压测注入超大时长）：只要求有限正数。
                            seconds.is_finite() && *seconds > 0.0
                        };
                        if plausible {
                            as_.state.set_chart_duration_ready(*seconds);
                            true
                        } else {
                            warn!(
                                room = %room_id,
                                seconds = %seconds,
                                probe = expected_chart_id.is_some(),
                                "rejecting implausible chart duration; using long fallback"
                            );
                            as_.state.mark_chart_duration_unavailable();
                            false
                        }
                    }
                };
                debug!(
                    room = %room_id,
                    duration = ?duration,
                    state = ?as_.state.chart_duration_state,
                    "chart duration updated"
                );
                let changed = as_.state.chart_duration_state != previous || ready;
                if changed {
                    let subscribers: Vec<i32> =
                        as_.state.progress_subscribers.keys().copied().collect();
                    let now = now_ms();
                    for uid in subscribers {
                        send_progress_notice(lc, as_, uid).await;
                        as_.state.progress_subscribers.insert(uid, now);
                    }
                }
                ok(RoomCommandPayload::ChartDurationSet)
            }

            RoomActorCommand::RegisterProgress {
                room_id, user_id, ..
            } => {
                let as_ = ctx.expect_actor_state();
                debug!(room = %room_id, user = %user_id, "register progress subscriber");
                // 复核：仅游玩中的房间注册进度通知；已结算（非 Playing）则忽略。
                if matches!(as_.state.lifecycle, InternalRoomState::Playing { .. }) {
                    let now = now_ms();
                    // 立即发第一次，并把 last_sent 设为当前时间，避免下一次
                    // lifecycle tick（1s 周期）因 last=0 再次立即发送。
                    as_.state.progress_subscribers.insert(*user_id, now);
                    as_.state.progress_notice_state.remove(user_id);
                    send_progress_notice(lc, as_, *user_id).await;
                }
                ok(RoomCommandPayload::ProgressRegistered)
            }

            RoomActorCommand::SetReady {
                room_id,
                user_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // Never write Ready after the absolute actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                // DEC-02: a monitor is never a ready participant. Official
                // clients still send Ready; answer Ok without touching the
                // started set or broadcasting.
                if is_room_monitor(as_, *user_id) {
                    return ok(RoomCommandPayload::UserReady {
                        room_id: room_id.clone().to_string(),
                        user_id: *user_id,
                    });
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                match &mut as_.state.lifecycle {
                    InternalRoomState::WaitForReady {
                        ref mut started, ..
                    } => {
                        if !started.insert(*user_id) {
                            return err("already ready");
                        }
                        lc.send_msg(Message::Ready { user: *user_id }).await;
                        lc.publish_runtime_event(crate::event_bus::MpEvent::PlayerReadyChanged {
                            room_id: room_id.clone().try_into().unwrap(),
                            user_id: *user_id,
                            ready: true,
                        });
                        match check_all_ready(lc, as_, *deadline).await {
                            ReadyCheckOutcome::Started | ReadyCheckOutcome::Waiting => {
                                ok(RoomCommandPayload::UserReady {
                                    room_id: room_id.clone().to_string(),
                                    user_id: *user_id,
                                })
                            }
                            ReadyCheckOutcome::StartFailed => {
                                // Round open 失败——服务器已清空 started，
                                // 触发用户不得收到 Ready(Ok)（否则官方客户端本地
                                // is_ready=true 与服务器分叉）。返回错误，
                                // 客户端据此撤销本地 Ready 状态。
                                err("round start failed")
                            }
                        }
                    }
                    // Official phira-mp returns Ok (silent no-op) for Ready
                    // outside WaitForReady — NOT an error. Replicate the official
                    // server's observable behavior.
                    _ => ok(RoomCommandPayload::UserReady {
                        room_id: room_id.clone().to_string(),
                        user_id: *user_id,
                    }),
                }
            }

            RoomActorCommand::CancelReady {
                room_id,
                user_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // Never mutate CancelReady state after the absolute deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                // DEC-02: monitor ready state is not authoritative; silent no-op.
                if is_room_monitor(as_, *user_id) {
                    return ok(RoomCommandPayload::UserNotReady {
                        room_id: room_id.clone().to_string(),
                        user_id: *user_id,
                    });
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                let was_host = as_.state.control.host_id == Some(*user_id);
                match &mut as_.state.lifecycle {
                    InternalRoomState::WaitForReady {
                        ref mut started, ..
                    } => {
                        if !started.remove(user_id) {
                            return err("not ready");
                        }
                        if was_host {
                            // All users' host cancels the game. Official core
                            // sequence: CancelGame → SelectChart → state change.
                            let admin_started = matches!(
                                &as_.state.lifecycle,
                                InternalRoomState::WaitForReady {
                                    admin_started: true,
                                    ..
                                }
                            );
                            as_.state.control.admin_start_pending = false;
                            as_.state.ready_countdown_started_at = None;
                            lc.send_msg(Message::CancelGame { user: *user_id }).await;
                            as_.state.lifecycle = InternalRoomState::SelectChart;
                            broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                            // PMP extension — restore host privileges AFTER
                            // the official core sequence, never interleaved.
                            if admin_started {
                                if let Some(host) = lc
                                    .users()
                                    .await
                                    .iter()
                                    .find(|u| as_.state.control.host_id == Some(u.id))
                                {
                                    host.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                                        .await;
                                }
                            }
                        } else {
                            lc.send_msg(Message::CancelReady { user: *user_id }).await;
                        }
                        lc.publish_runtime_event(crate::event_bus::MpEvent::PlayerReadyChanged {
                            room_id: room_id.clone().try_into().unwrap(),
                            user_id: *user_id,
                            ready: false,
                        });
                        ok(RoomCommandPayload::UserNotReady {
                            room_id: room_id.clone().to_string(),
                            user_id: *user_id,
                        })
                    }
                    // Official phira-mp returns Ok (silent no-op) for
                    // CancelReady outside WaitForReady — NOT an error.
                    _ => ok(RoomCommandPayload::UserNotReady {
                        room_id: room_id.clone().to_string(),
                        user_id: *user_id,
                    }),
                }
            }

            RoomActorCommand::SubmitResult {
                room_id,
                user_id,
                round_id,
                record_id,
                score,
                accuracy,
                perfect,
                good,
                bad,
                miss,
                max_combo,
                full_combo,
                std,
                std_score,
                deadline,
                origin,
                ..
            } => {
                // A result from an ended round must never leak into the next
                // round's results/aborted set. Check before the deadline
                // branch below (which inserts the user into `aborted`) mutates
                // anything.
                let current_round = ctx.expect_actor_state().state.round.round_id;
                if let Some(refusal) = round_incarnation_refusal(*round_id, current_round) {
                    return refusal;
                }
                // Never insert a result after the absolute actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    // 迟到的成绩被拒绝（返回 deadline 错误给客户端），但绝不能因此
                    // 卡死房间：result 缺失会让 check_all_ready 的 `all(已提交||aborted)`
                    // 永不满足 → 房间停留在 Playing。把该玩家标记 aborted（成绩作废、
                    // 结算继续），并触发 check_all_ready 推进结算。
                    let mut mark = false;
                    {
                        let as_ = ctx.expect_actor_state();
                        if let InternalRoomState::Playing { results, aborted } =
                            &mut as_.state.lifecycle
                        {
                            if !results.contains_key(user_id) && !aborted.contains(user_id) {
                                aborted.insert(*user_id);
                                mark = true;
                            }
                        }
                    }
                    if mark {
                        let as_ = ctx.expect_actor_state();
                        let _seq = bump_room_seq(lc, &mut as_.state).await;
                        lc.send_msg(Message::Abort { user: *user_id }).await;
                        let _ = check_all_ready(lc, as_, *deadline).await;
                    }
                    return deadline_refused(*deadline);
                }
                let as_ = ctx.expect_actor_state();
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                let record = crate::server::Record {
                    id: *record_id,
                    player: *user_id,
                    score: *score,
                    perfect: *perfect,
                    good: *good,
                    bad: *bad,
                    miss: *miss,
                    max_combo: *max_combo,
                    accuracy: *accuracy,
                    full_combo: *full_combo,
                    std: *std,
                    std_score: *std_score,
                };
                // player_score 域事件用协议 Record（字段与 server::Record 一致）。
                let event_record = phira_mp_common::Record {
                    id: record.id,
                    player: record.player,
                    score: record.score,
                    perfect: record.perfect,
                    good: record.good,
                    bad: record.bad,
                    miss: record.miss,
                    max_combo: record.max_combo,
                    accuracy: record.accuracy,
                    full_combo: record.full_combo,
                    std: record.std,
                    std_score: record.std_score,
                };
                match &mut as_.state.lifecycle {
                    InternalRoomState::Playing { results, aborted } => {
                        if aborted.contains(user_id) {
                            return err("user aborted");
                        }
                        if results.insert(*user_id, record).is_some() {
                            return err("already uploaded");
                        }
                    }
                    _ => return err("not in Playing state"),
                }
                lc.publish_room_event(RoomEvent::PlayerScore {
                    room: lc.room().id.clone(),
                    record: event_record,
                })
                .await;
                // 首个完成者出现后延长对局超时（给其他玩家追赶时间）
                if let InternalRoomState::Playing { results, .. } = &as_.state.lifecycle {
                    let users = lc.users().await;
                    let finished = results.len();
                    let total = users.len();
                    if finished == 1 && total > 1 {
                        // 第一个完成，延长截止时间
                        let offset = (lc.playing_timeout_offset_secs() as f64) * 1000.0;
                        if offset > 0.0 {
                            as_.state.playing_timeout_deadline = as_
                                .state
                                .playing_timeout_deadline
                                .map(|d| d + offset as i64);
                            debug!(
                                "playing timeout extended by {}ms after first finish",
                                offset as i64
                            );
                        }
                    }
                }
                // Keep the official v1 wire shape. Detailed judgement counts
                // remain in the internal record/plugin event, not in the
                // compatibility Message::Played packet.
                lc.send_msg(Message::Played {
                    user: *user_id,
                    score: *score,
                    accuracy: *accuracy,
                    full_combo: *full_combo,
                })
                .await;
                let _ = check_all_ready(lc, as_, *deadline).await;
                // GameEnd 插件事件是 response-after——插件回调（WASM）
                // 绝不阻塞 Actor reply。权威提交（results 插入 +
                // Played 消息 + check_all_ready）保持同步。
                lc.dispatch_plugin_event_after(
                    format!("room-gameend-{room_id}-{user_id}"),
                    PluginEvent::GameEnd {
                        user_id: *user_id,
                        user_name: String::new(),
                        room_id: room_id.to_string(),
                        score: *score,
                        accuracy: *accuracy,
                        perfect: *perfect,
                        good: *good,
                        bad: *bad,
                        miss: *miss,
                        max_combo: *max_combo,
                        full_combo: *full_combo,
                    },
                );
                ok(RoomCommandPayload::RoundResultSubmitted {
                    room_id: room_id.clone().to_string(),
                    user_id: *user_id,
                    score: *score,
                })
            }

            RoomActorCommand::AbortRound {
                room_id,
                user_id,
                round_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                let current_round = as_.state.round.round_id;
                if let Some(refusal) = round_incarnation_refusal(*round_id, current_round) {
                    return refusal;
                }
                // Never insert an abort after the absolute actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                match &mut as_.state.lifecycle {
                    InternalRoomState::Playing { results, aborted } => {
                        if results.contains_key(user_id) {
                            return err("already uploaded");
                        }
                        if !aborted.insert(*user_id) {
                            return err("already aborted");
                        }
                    }
                    _ => return err("not in Playing state"),
                }
                lc.send_msg(Message::Abort { user: *user_id }).await;
                let _ = check_all_ready(lc, as_, *deadline).await;
                ok(RoomCommandPayload::RoundAborted {
                    room_id: room_id.clone().to_string(),
                    user_id: *user_id,
                })
            }

            RoomActorCommand::HostStart {
                room_id,
                user_id,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                if !matches!(as_.state.lifecycle, InternalRoomState::SelectChart) {
                    return err("room is not selecting a chart");
                }
                if as_.state.control.admin_start_pending {
                    return err("administrative start is already in progress");
                }
                if as_.state.chart.is_none() {
                    return err("no chart selected");
                }
                // Never transition to WaitForReady after the absolute
                // actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                // Official RequestStart core sequence: reset_game_time →
                // Message::GameStart → WaitForReady → on_state_change →
                // check_all_ready. PMP extensions (ready_countdown_started_at,
                // plugin event) follow the official core.
                lc.reset_game_time().await;
                lc.send_msg(Message::GameStart { user: *user_id }).await;
                as_.state.lifecycle = InternalRoomState::WaitForReady {
                    started: std::iter::once(*user_id).collect(),
                    admin_started: false,
                };
                as_.state.ready_countdown_started_at = Some(now_ms());
                broadcast_state_change(lc, &as_.state.lifecycle, as_.state.chart).await;
                let start_outcome = check_all_ready(lc, as_, *deadline).await;
                // Round open 失败时返回 Err——发起者不得收到
                // HostStarted(Ok)（否则客户端认为开赛成功而服务器已退回
                // WaitForReady 并清空 started，Ready 状态分叉）。
                if matches!(&start_outcome, ReadyCheckOutcome::StartFailed) {
                    return err("round start failed");
                }
                if let ReadyCheckOutcome::Waiting = &start_outcome {
                    // 全员未满但 transition 已发生? HostStart 总是把发起者加入
                    // started 并立即 check；正常情况下应是 Started 或 StartFailed。
                    // Waiting is expected while other room members prepare.
                    tracing::debug!("HostStart: waiting for other players");
                }
                // GameStart 插件事件是 response-after——绝不阻塞 Actor reply。
                lc.dispatch_plugin_event_after(
                    format!("room-gamestart-{room_id}-{user_id}"),
                    PluginEvent::GameStart {
                        user_id: *user_id,
                        room_id: room_id.to_string(),
                    },
                );
                ok(RoomCommandPayload::HostStarted {
                    room_id: room_id.clone().to_string(),
                })
            }

            RoomActorCommand::AddUser {
                room_id,
                user_id,
                user_name: _,
                connection,
                monitor,
                deadline,
                origin,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 房间处于 degraded（Join 补偿失败遗留 Ghost member，
                // 成员状态不确定）——在操作员 / 未来 reconcile 清空之前拒绝新的
                // AddUser（Join），避免在未知成员集合上继续提交。
                if as_.state.degraded {
                    return err("room join reconciliation pending");
                }
                // Never commit a late Join after the absolute actor
                // deadline — the client may already have timed out and retried,
                // and a second Join would then observe "already in room".
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — a stale Join must never add a member.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                // Production AddUser must always carry the live User/session
                // reference.  A missing connection would otherwise create an
                // actor member that cannot receive leave/cleanup traffic.
                // Benchmarks/internal helpers use the real User object too;
                // there is no production None escape hatch.
                if connection.is_none() {
                    warn!(room = %room_id, user = %user_id, monitor = *monitor,
                        "rejected AddUser with missing connection (ghost-member prevention)");
                    lc.publish_custom_event(crate::event_bus::MpEvent::Custom {
                        kind: "room.add_user.missing_connection".to_string(),
                        payload: serde_json::json!({
                            "room_id": room_id,
                            "user_id": user_id,
                            "monitor": monitor,
                        }),
                    });
                    return err("missing live connection");
                }
                let already_present = as_.state.members.users.contains(user_id)
                    || as_.state.members.monitors.contains(user_id);
                if already_present {
                    return err("user already in room");
                }
                // Capacity is checked against actor-owned membership. The
                // connection registry is only a delivery index and is not a
                // safe source for admission decisions.
                let current_count = as_.state.members.users.len();
                if current_count >= as_.state.control.max_users && !monitor {
                    return err("room is full");
                }
                // Attach the live connection before publishing the actor
                // membership. If the registry rejects it, no authoritative
                // membership is committed and callers can retry safely.
                if let Some(connection) = connection {
                    if !lc
                        .room()
                        .add_user(Arc::downgrade(connection), *monitor)
                        .await
                    {
                        return err("failed to register user connection");
                    }
                }
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                if !as_.state.live {
                    as_.state.live = true;
                    tracing::info!(room = %lc.room().id, "room goes live via add_user");
                }
                if *monitor {
                    as_.state.members.monitors.push(*user_id);
                } else {
                    as_.state.members.users.push(*user_id);
                    // DEC-05: the first ordinary player in a hostless room
                    // (persistent empty room, server-created room, or a room
                    // whose previous host left) becomes host. This assignment
                    // is deliberately silent: join_room reads it back through
                    // `assign_room_host_if_missing(announce=false)` and defers
                    // the single ChangeHost(true) until after JoinRoom(Ok).
                    if should_promote_first_player(
                        as_.state.control.host_id,
                        current_count,
                        *monitor,
                    ) {
                        as_.state.control.host_id = Some(*user_id);
                        as_.state.control.system_host = false;
                    }
                }
                // 插件事件是 response-after——成员变更（join）是权威
                // 状态提交，插件回调绝不阻塞 Actor reply。
                let plugin_action = if *monitor { "monitor_join" } else { "join" };
                lc.dispatch_plugin_event_after(
                    format!("room-modify-add-{room_id}-{user_id}"),
                    PluginEvent::RoomModify {
                        user_id: *user_id,
                        room_id: room_id.to_string(),
                        data: json!({"action": plugin_action}).to_string(),
                    },
                );
                ok(RoomCommandPayload::UserAdded {
                    room_id: room_id.clone().to_string(),
                    user_id: *user_id,
                    monitor: *monitor,
                    room_full: current_count + 1 >= as_.state.control.max_users,
                })
            }

            RoomActorCommand::RemoveUser {
                room_id,
                user_id,
                deadline,
                origin,
                ..
            } => {
                // Never mutate membership after the absolute actor deadline.
                if crate::official_client_compat::timing::deadline_expired(*deadline) {
                    return deadline_refused(*deadline);
                }
                // The originating session was superseded while the
                // command was queued — refuse the commit.
                if origin_stale(lc, origin, *user_id).await {
                    return refuse_stale_origin();
                }
                let user = {
                    let users = lc.users().await;
                    let monitors = lc.monitors().await;
                    users
                        .iter()
                        .find(|u| u.id == *user_id)
                        .cloned()
                        .or_else(|| monitors.iter().find(|u| u.id == *user_id).cloned())
                };
                // 权威成员移除前递增序号。
                {
                    let as_ = ctx.expect_actor_state();
                    let _seq = bump_room_seq(lc, &mut as_.state).await;
                }
                match user {
                    Some(user) => {
                        let was_monitor = user.monitor;
                        let should_drop = lc.on_user_leave(&user).await
                            && !lc.room().control_snapshot().persistent_empty;
                        if !was_monitor {
                            // Publish while the room still exists; a dropped room
                            // must not emit events that make external monitors
                            // look up a room that no longer exists.
                            lc.publish_room_event(RoomEvent::LeaveRoom {
                                room: lc.room().id.clone(),
                                user: *user_id,
                            })
                            .await;
                        }
                        if should_drop {
                            lc.remove_room(&lc.room().id).await;
                            if !was_monitor {
                                lc.record_playtime_room_leave(*user_id);
                            }
                            // The room is gone: never run check_all_ready or any
                            // further broadcast against a removed room.
                            return ok(RoomCommandPayload::UserRemoved {
                                room_id: room_id.clone().to_string(),
                                user_id: *user_id,
                                room_dropped: true,
                            });
                        }
                        // Clean up cached player data and display names for the removed user,
                        // and remove from authoritative members list.
                        let as_ = ctx.expect_actor_state();
                        as_.player_data.remove(user_id);
                        as_.display_names.remove(user_id);
                        // Identity-scoped removal: the same account id may be a
                        // player and a GameMonitor (`-id`) at once, so removing
                        // one role must not erase the other role's membership.
                        if was_monitor {
                            as_.state.members.monitors.retain(|id| *id != *user_id);
                        } else {
                            as_.state.members.users.retain(|id| *id != *user_id);
                        }
                        // 用户离开房间 → 停止进度通知。
                        as_.state.progress_subscribers.remove(user_id);
                        as_.state.progress_notice_state.remove(user_id);
                        // 离开房间 → 累计在房游玩时长。Monitors never accrue
                        // playtime (DEC-04); the join path also skips
                        // `playtime_room_enter` for them.
                        if !was_monitor {
                            lc.record_playtime_room_leave(*user_id);
                        }
                        // Host transfer on host leave.  This is the single choke
                        // point for ALL removal paths (explicit LeaveRoom, host
                        // disconnect, dangle-grace) — every one funnels through
                        // RemoveUser — so the host is transferred here, not in
                        // session_room.rs.  Previously the reassignment lived in
                        // session_room.rs but only for the explicit-leave path:
                        // a disconnecting host was never reassigned, and even the
                        // leave path was broken because `host_id` was never
                        // cleared (assign_room_host_if_missing bails when
                        // `host_id.is_some()`).
                        //
                        // Tournament rooms never promote a member automatically:
                        // the host is released to the system host so the
                        // orchestrator can name the next host through SetHost.
                        let was_host = as_.state.control.host_id == Some(*user_id);
                        if !should_drop && was_host {
                            if should_auto_transfer_host(
                                as_.state.control.tournament,
                                was_host,
                                should_drop,
                            ) {
                                let remaining = lc.users().await;
                                if let Some(next) = remaining.into_iter().next() {
                                    // Transfer host to the next remaining user.  The
                                    // old host has already left the room, so no
                                    // ChangeHost(false) to them.
                                    let _seq = bump_room_seq(lc, &mut as_.state).await;
                                    as_.state.control.host_id = Some(next.id);
                                    as_.state.control.system_host = false;
                                    let next_name = next.name.clone();
                                    lc.room()
                                        .send_system_msg(&|lang| {
                                            let mut a = fluent::FluentArgs::new();
                                            a.set("name", &next_name);
                                            crate::l10n::translate_system(
                                                lang,
                                                "host-transferred-to",
                                                &a,
                                            )
                                        })
                                        .await;
                                    lc.send_msg(Message::NewHost { user: next.id }).await;
                                    next.try_send(ServerCommand::ChangeHost(true), room_seq(lc))
                                        .await;
                                    lc.publish_update(PartialRoomData {
                                        host: Some(next.id),
                                        ..Default::default()
                                    })
                                    .await;
                                } else {
                                    // No online player remains. A monitor may keep
                                    // the room alive; the host must not stay on an
                                    // offline user (DEC-05). Persistent empty rooms
                                    // also keep the system host (-1) so the room
                                    // stays joinable with host "?".
                                    release_host_to_system(lc, &mut as_.state).await;
                                }
                            } else {
                                release_host_to_system(lc, &mut as_.state).await;
                            }
                        }
                        // 插件回调是 response-after（spawn，不经过 room
                        // mailbox），权威成员移除、on_user_leave、LeaveRoom 广播与
                        // check_all_ready 保持同步（官方可见效果）。
                        //
                        // 注意：check_all_ready 必须**同步**执行，不能经 room mailbox
                        // 重入——`execute_with_actor` 的 opaque future 通过
                        // `room_mailbox_sender` 的 worker 闭包间接引用自身，形成 E0391
                        // 类型循环。check_all_ready 本身就是 Actor 排序点内的调用，
                        // 同步执行即满足串行性（阻塞点是 DB 轮次持久化，
                        // 其由 round_store 的 remaining-timeout 限制，不会无限阻塞）。
                        let _ = check_all_ready(lc, as_, *deadline).await;
                        lc.dispatch_plugin_event_after(
                            format!("room-modify-leave-{room_id}-{user_id}"),
                            PluginEvent::RoomModify {
                                user_id: *user_id,
                                room_id: room_id.to_string(),
                                data: json!({"action": "leave"}).to_string(),
                            },
                        );
                        ok(RoomCommandPayload::UserRemoved {
                            room_id: room_id.clone().to_string(),
                            user_id: *user_id,
                            room_dropped: should_drop,
                        })
                    }
                    None => {
                        // 连接注册表找不到该用户，但 Actor 成员可能已由
                        // AddUser 提交（连接注册表拒绝的 Ghost member，例如并发加入
                        // 恰好把房间撑满）。此时仍要清理 Actor 成员，撤销半提交的
                        // AddUser，使 join_room 的补偿 remove_user 成功（结果确定，
                        // 不产生 Ghost member）。Ghost member 没有连接注册条目，故不
                        // 广播 LeaveRoom（房间内无人可见该成员），也不删除房间。
                        let as_ = ctx.expect_actor_state();
                        if as_.state.members.users.contains(user_id)
                            || as_.state.members.monitors.contains(user_id)
                        {
                            as_.player_data.remove(user_id);
                            as_.display_names.remove(user_id);
                            as_.state.members.users.retain(|id| *id != *user_id);
                            as_.state.members.monitors.retain(|id| *id != *user_id);
                            ok(RoomCommandPayload::UserRemoved {
                                room_id: room_id.clone().to_string(),
                                user_id: *user_id,
                                room_dropped: false,
                            })
                        } else {
                            err("user not found in room")
                        }
                    }
                }
            }

            RoomActorCommand::SetLive { room_id, live, .. } => {
                let as_ = ctx.expect_actor_state();
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                let changed = as_.state.live != *live;
                as_.state.live = *live;
                if changed && *live {
                    tracing::info!(room = %room_id, "room goes live via set_live");
                }
                ok(RoomCommandPayload::LiveChanged {
                    room_id: room_id.clone().to_string(),
                    live: *live,
                })
            }

            RoomActorCommand::SendChat { user, content, .. } => {
                // Chat is a broadcast-only command: it does not mutate room
                // state and therefore does not bump the room sequence. It is
                // still serialized through the mailbox so it cannot overtake a
                // concurrent member removal or room close.
                let as_ = ctx.expect_actor_state();
                if !as_.state.members.users.contains(user)
                    && !as_.state.members.monitors.contains(user)
                    && *user != 0
                {
                    return err("user not in room");
                }
                lc.send_msg(Message::Chat {
                    user: *user,
                    content: content.clone(),
                })
                .await;
                ok(RoomCommandPayload::Empty)
            }

            RoomActorCommand::SetDegraded {
                room_id, degraded, ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 设置房间 degraded 标志——Join 补偿失败时置 true
                //（AddUser 将拒绝新的 Join，直到操作员 / 未来的 reconcile 清空），
                // 也可由操作员显式置回 false 恢复 Join。
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                let changed = as_.state.degraded != *degraded;
                as_.state.degraded = *degraded;
                if changed {
                    tracing::warn!(
                        room = %room_id,
                        degraded = *degraded,
                        "room degraded flag changed via set_degraded"
                    );
                }
                ok(RoomCommandPayload::Empty)
            }

            RoomActorCommand::SetTournament {
                room_id,
                tournament,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 赛事模式房间（房间级配置）：置位后禁用 PMP 默认交互行为，
                // 交 PPB 编排。权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.control.tournament = *tournament;
                info!(
                    room = %room_id,
                    tournament = *tournament,
                    "room tournament mode set via set_tournament"
                );
                ok(RoomCommandPayload::Empty)
            }

            RoomActorCommand::SetDisplayName {
                room_id,
                user_id,
                name,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.display_names.insert(*user_id, name.clone());
                ok(RoomCommandPayload::DisplayNameSet {
                    room_id: room_id.clone().to_string(),
                    user_id: *user_id,
                    name: name.clone(),
                })
            }

            RoomActorCommand::SetPersistentEmpty {
                room_id,
                persistent_empty,
                ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 权威状态变更前递增序号。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                as_.state.control.persistent_empty = *persistent_empty;
                ok(RoomCommandPayload::PersistentEmptyChanged {
                    room_id: room_id.clone().to_string(),
                    persistent_empty: *persistent_empty,
                })
            }

            RoomActorCommand::BindAndSnapshot {
                room_id, user_id, ..
            } => {
                let as_ = ctx.expect_actor_state();
                // 原子快照——state/lock/cycle/host/chart/live/ready
                // 全部从 actor 权威状态在同一排序点派生，绝不跨多次独立读取混用
                // 不同时间点。成员列表以 `actor_state.members` 为主，
                // 再并入 room 连接注册表（`lc.users()`/`lc.monitors()`）以覆盖
                // 未走 AddUser 的创建者（`Room::new` 直接加入注册表、从不进
                // actor members 的 pre-existing 差异）。两者都在本命令执行点
                // 读取，仍保持单点一致。
                let state = as_.state.lifecycle.to_client(as_.state.chart);
                let is_ready = matches!(
                    &as_.state.lifecycle,
                    InternalRoomState::WaitForReady { started, .. } if started.contains(user_id)
                );
                let mut users: HashMap<i32, UserInfo> = HashMap::new();
                let member_user_ids = as_.state.members.users.clone();
                let member_monitor_ids = as_.state.members.monitors.clone();
                for id in member_user_ids {
                    let name = match as_.display_names.get(&id).cloned() {
                        Some(name) => name,
                        None => lc
                            .lookup_user_name(id)
                            .await
                            .unwrap_or_else(|| id.to_string()),
                    };
                    users.insert(
                        id,
                        UserInfo {
                            id,
                            name,
                            monitor: false,
                        },
                    );
                }
                for id in member_monitor_ids {
                    let name = match as_.display_names.get(&id).cloned() {
                        Some(name) => name,
                        None => lc
                            .lookup_user_name(id)
                            .await
                            .unwrap_or_else(|| id.to_string()),
                    };
                    users.insert(
                        id,
                        UserInfo {
                            id,
                            name,
                            monitor: true,
                        },
                    );
                }
                // 并入连接注册表（覆盖创建者等未走 AddUser 的成员）。
                // 用 `entry().or_insert_with` 避免 contains_key+insert 双查（map_entry）。
                for u in lc.users().await {
                    users.entry(u.id).or_insert_with(|| {
                        let name = as_
                            .display_names
                            .get(&u.id)
                            .cloned()
                            .unwrap_or_else(|| u.name.clone());
                        UserInfo {
                            id: u.id,
                            name,
                            monitor: u.monitor,
                        }
                    });
                }
                for u in lc.monitors().await {
                    users.entry(u.id).or_insert_with(|| {
                        let name = as_
                            .display_names
                            .get(&u.id)
                            .cloned()
                            .unwrap_or_else(|| u.name.clone());
                        UserInfo {
                            id: u.id,
                            name,
                            monitor: true,
                        }
                    });
                }
                // `execute_with_actor` 返回 `RoomCommandResult`（非 `Result`），
                // 不能使用 `?`——显式 match 处理非法 room id。
                let rid: phira_mp_common::RoomId = match room_id.clone().try_into() {
                    Ok(rid) => rid,
                    Err(_) => return err("invalid room id"),
                };
                let client_state = phira_mp_common::ClientRoomState {
                    id: rid,
                    state,
                    live: as_.state.live,
                    locked: as_.state.control.locked,
                    cycle: as_.state.control.cycle,
                    is_host: as_.state.control.host_id == Some(*user_id),
                    is_ready,
                    users,
                };
                // cutover token：网关 command_seq。快照反映所有
                // `command_id <= token` 命令提交后的权威状态。
                let token = lc.room_command_seq();
                // 快照时刻的权威状态事件序号——认证路径以它
                // 对齐 Gate cutover，绝不使用 Gate 自身序号（两者无关）。
                let snapshot_seq = as_.state.room_event_seq;
                ok(RoomCommandPayload::BindAndSnapshot(BindAndSnapshotData {
                    room_id: room_id.to_string(),
                    state: as_.state.lifecycle.stripped(),
                    chart: as_.state.chart,
                    live: as_.state.live,
                    locked: as_.state.control.locked,
                    cycle: as_.state.control.cycle,
                    is_host: as_.state.control.host_id == Some(*user_id),
                    is_ready,
                    users: client_state
                        .users
                        .into_iter()
                        .map(|(id, info)| BindAndSnapshotUser {
                            id,
                            name: info.name,
                            monitor: info.monitor,
                        })
                        .collect(),
                    token,
                    snapshot_seq,
                }))
            }
            // Telemetry fire-and-forget variants are handled by
            // execute_telemetry on the fast path; they should not arrive here.
            RoomActorCommand::TelemetryTouches { .. }
            | RoomActorCommand::TelemetryJudges { .. } => ok(RoomCommandPayload::TouchesCached {
                room_id: String::new(),
                user_id: 0,
            }),
            // AddTouches/AddJudges are no-op here — telemetry is now handled
            // by the execute_telemetry fast path in the actor.
            RoomActorCommand::AddTouches { .. } | RoomActorCommand::AddJudges { .. } => {
                ok(RoomCommandPayload::TouchesCached {
                    room_id: String::new(),
                    user_id: 0,
                })
            }
            // 内部响应后检查（RemoveUser 触发，fire-and-forget）。
            // 在 Actor 排序点执行 check_all_ready，与其它命令串行；发起方丢弃
            // reply 接收端，无客户端等待。
            RoomActorCommand::CheckAllReady { deadline, .. } => {
                let as_ = ctx.expect_actor_state();
                // check_all_ready 可能推进 lifecycle（开赛/结算），
                // 递增序号保证其广播的 ChangeState 不会被认证 cutover 误删。
                let _seq = bump_room_seq(lc, &mut as_.state).await;
                let _outcome = check_all_ready(lc, as_, *deadline).await;
                ok(RoomCommandPayload::Empty)
            }
        }
    }

    pub(super) fn should_stop_room_mailbox(
        command: &RoomActorCommand,
        result: &RoomCommandResult,
    ) -> bool {
        if command.kind().stops_room_mailbox_after_execution() {
            return true;
        }
        matches!(command, RoomActorCommand::KickUser { .. })
            && result
                .payload()
                .and_then(|value| value.get("room_dropped"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_ordinary_player_promotes_host_only_in_hostless_empty_room() {
        assert!(should_promote_first_player(None, 0, false));
        assert!(
            !should_promote_first_player(None, 0, true),
            "a monitor must never become host"
        );
        assert!(
            !should_promote_first_player(Some(7), 0, false),
            "an existing host must not be replaced by a joiner"
        );
        assert!(
            !should_promote_first_player(None, 1, false),
            "only the first player in a hostless room is promoted"
        );
    }

    #[test]
    fn origin_token_stale_pure_predicate() {
        // Non-session callers (None origin) are never stale — even when the
        // binding generation moved or the bound session is unknown.
        assert!(!origin_token_stale(&None, 0, None));
        assert!(!origin_token_stale(&None, 7, Some(uuid::Uuid::nil())));

        let sid = uuid::Uuid::new_v4();
        // Matching generation AND session id => current.
        assert!(!origin_token_stale(&Some((sid, 3)), 3, Some(sid)));
        // Generation moved (reconnect) => stale.
        assert!(origin_token_stale(&Some((sid, 3)), 4, Some(sid)));
        // Bound session id no longer matches => stale.
        assert!(origin_token_stale(
            &Some((sid, 3)),
            3,
            Some(uuid::Uuid::new_v4())
        ));
        // No bound session => stale.
        assert!(origin_token_stale(&Some((sid, 3)), 3, None));
    }

    #[test]
    fn deadline_refused_returns_matching_error() {
        let result =
            deadline_refused(std::time::Instant::now() - std::time::Duration::from_secs(1));
        assert!(!result.is_ok(), "deadline refusal must be an error result");
        assert_eq!(
            result.error_message().as_deref(),
            Some("command deadline elapsed")
        );
    }

    #[test]
    fn auto_start_matrix_respects_tournament() {
        // Normal rooms keep the official all-ready start.
        assert!(should_auto_start(false, false, true));
        // Tournament rooms wait for an explicit start when everyone is ready.
        assert!(!should_auto_start(true, false, true));
        // An explicit admin start still opens a tournament round.
        assert!(should_auto_start(true, true, true));
        // Admin start does not require every player to be ready.
        assert!(should_auto_start(true, true, false));
        // Incomplete ready sets never auto-start a normal room.
        assert!(!should_auto_start(false, false, false));
    }

    #[test]
    fn host_transfer_matrix_respects_tournament() {
        // Normal rooms promote the next member when the host is removed.
        assert!(should_auto_transfer_host(false, true, false));
        // Tournament rooms leave host assignment to the orchestrator.
        assert!(!should_auto_transfer_host(true, true, false));
        // A non-host removal never changes host control.
        assert!(!should_auto_transfer_host(false, false, false));
        // A dropped room has no host left to transfer.
        assert!(!should_auto_transfer_host(false, true, true));
    }

    #[test]
    fn monitors_are_detected_for_ready_noop() {
        let state = crate::room_actor::actor::RoomActorState::new(
            "room".into(),
            uuid::Uuid::nil().to_string(),
            crate::room_actor::actor::RoomState {
                control: crate::room::RoomControlSnapshot {
                    host_id: None,
                    locked: false,
                    cycle: false,
                    hidden: false,
                    persistent_empty: false,
                    system_host: false,
                    phira_api_endpoint: None,
                    admin_start_pending: false,
                    max_users: 8,
                    generation: 0,
                    tournament: false,
                },
                lifecycle: crate::room::InternalRoomState::SelectChart,
                members: crate::room_actor::actor::RoomMembers {
                    users: vec![1],
                    monitors: vec![7],
                },
                chart: None,
                chart_name: None,
                round: crate::room_actor::actor::RoundInfo {
                    round_id: None,
                    round_uuid: None,
                },
                live: false,
                degraded: false,
                ready_countdown_started_at: None,
                playing_timeout_deadline: None,
                chart_duration: None,
                chart_duration_state: ChartDurationState::Pending,
                playing_started_at: None,
                progress_subscribers: Default::default(),
                progress_notice_state: Default::default(),
                room_event_seq: 0,
            },
            0,
        );
        assert!(is_room_monitor(&state, 7));
        assert!(!is_room_monitor(&state, 1));
    }

    #[test]
    fn deadline_refused_never_commits() {
        // A future deadline is NOT refused; a past deadline IS refused. This
        // pins the precondition used at the SetReady/HostStart commit
        // points.
        let future = crate::official_client_compat::timing::deadline_expired(
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert!(!future);
        let past = crate::official_client_compat::timing::deadline_expired(
            std::time::Instant::now() - std::time::Duration::from_millis(1),
        );
        assert!(past);
    }
}
