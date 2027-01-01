//! Room lifecycle and room gameplay command handlers for client sessions.
//!
//! This module is intentionally kept free of socket/authentication details so
//! `session.rs` can become a thin dispatcher before the real Session Actor split.
//!
//! Room is a pure broadcast interface and no longer
//! holds mutable state. All state queries route through the actor snapshot
//! cache (server.room_snapshot()) or Room::control_snapshot(). All state
//! mutations route through RoomCommandGateway.

use crate::phira_client::PhiraRetryNoticeTarget;
use crate::plugin::PluginEvent;
use crate::room_actor::{RoomCommandDelivery, RoomCommandResult};
use crate::session::{CommandOrigin, SessionCategory, User};
use crate::session_auth::resolve_phira_api_endpoint_for_room;
use crate::tl;
use anyhow::{anyhow, bail, Result};

/// Translate known English error strings from room command results.
/// Falls back to the English string if no LANGUAGE scope is set.
fn tr(e: String) -> String {
    let lang = crate::l10n::current_language();
    let id = match e.as_str() {
        "already ready" => Some("already-ready"),
        "already uploaded" => Some("already-uploaded"),
        "not ready" => Some("not-ready"),
        "user aborted" => Some("aborted"),
        "already aborted" => Some("already-aborted"),
        "no chart selected" => Some("start-no-chart-selected"),
        "room is full" => Some("join-room-full"),
        "administrative start is already in progress" => Some("admin-start-in-progress"),
        "room is not selecting a chart" | "cannot set chart outside SelectChart state" => {
            Some("invalid-state")
        }
        "not in WaitForReady state" => Some("invalid-state"),
        "not in Playing state" => Some("invalid-state"),
        "invalid room id" => Some("invalid-room-id"),
        "user not in room" => Some("user-not-in-room"),
        "user not found in room" => Some("user-not-found-in-room"),
        "round start failed" => Some("round-start-failed"),
        "room join reconciliation pending" => Some("room-degraded"),
        _ => None,
    };
    match id {
        Some(id) => crate::l10n::try_translate(&lang.0, id),
        None => e,
    }
}
use phira_mp_common::{JoinRoomResponse, Message, RoomEvent, RoomId, ServerCommand};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
    time::Instant,
};
use tracing::{debug, debug_span, info, trace, warn, Instrument};

/// Why a join request failed the monitor role gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorAdmissionError {
    /// Normal/Console asked for `monitor: true` without being whitelisted.
    MonitorRequiresDedicatedAuth,
    /// A dedicated monitor session tried to join as a regular player.
    MonitorSessionMustRequestMonitor,
}

/// Resolve whether a join request becomes a read-only monitor.
///
/// Pure so the admission matrix can be tested without a live transport; the
/// caller supplies `whitelisted` from the runtime [`crate::server::LiveConfig`]
/// so `config reload` changes take effect immediately.
pub(crate) fn resolve_monitor_role(
    category: SessionCategory,
    requested_monitor: bool,
    whitelisted: bool,
) -> Result<bool, MonitorAdmissionError> {
    let mut effective_monitor = matches!(
        category,
        SessionCategory::RoomMonitor | SessionCategory::GameMonitor
    );
    if requested_monitor && !effective_monitor {
        if category == SessionCategory::Normal && whitelisted {
            effective_monitor = true;
        } else {
            return Err(MonitorAdmissionError::MonitorRequiresDedicatedAuth);
        }
    }
    if !requested_monitor && effective_monitor {
        return Err(MonitorAdmissionError::MonitorSessionMustRequestMonitor);
    }
    Ok(effective_monitor)
}

pub fn decode_admin_room_command(input: &str) -> String {
    // Phira's room-name input box may not allow spaces. For the in-game admin
    // shortcut, the leading `_` is the command prefix and underscores after it
    // are treated as CLI spaces: `_rooms` => `rooms`, `_room_set_a_lock_true`
    // => `room set a lock true`. A doubled underscore escapes a literal
    // underscore: `_room_info_my__room` => `room info my_room`.
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            if matches!(chars.peek(), Some('_')) {
                chars.next();
                out.push('_');
            } else {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// Check if `user` is the room's host (via actor snapshot).
async fn is_host_for_room(room: &Arc<crate::room::Room>, user: &User) -> bool {
    let host = room.control_snapshot().host_id;
    host == Some(user.id)
}

async fn current_room(user: &Arc<User>) -> Result<Arc<crate::room::Room>> {
    user.room
        .read()
        .await
        .as_ref()
        .map(Arc::clone)
        .ok_or_else(|| anyhow!("{}", tl!("no-room")))
}

async fn current_room_in_select_chart(user: &Arc<User>) -> Result<Arc<crate::room::Room>> {
    let room = current_room(user).await?;
    // Read room lifecycle state from actor snapshot cache.
    if let Some(snap) = user.server.room_snapshot(&room.id.to_string()) {
        if !matches!(
            snap.stripped,
            phira_mp_common::StrippedRoomState::SelectingChart
        ) {
            bail!("{}", tl!("invalid-state"));
        }
    } else {
        // No snapshot yet — fall back to assuming SelectChart for new rooms.
    }
    Ok(room)
}

/// Build a ClientRoomState from the actor snapshot and room user list.
pub(crate) async fn build_client_room_state(
    room: &crate::room::Room,
    user: &User,
) -> phira_mp_common::ClientRoomState {
    let control = room.control_snapshot();
    let snap = if let Some(server) = room.server.upgrade() {
        server.room_snapshot(&room.id.to_string())
    } else {
        None
    };
    let is_ready = snap
        .as_ref()
        .and_then(|s| s.ready_set.as_ref().map(|ready| ready.contains(&user.id)))
        .unwrap_or(false);
    let state = if let Some(ref snap) = snap {
        match snap.stripped {
            phira_mp_common::StrippedRoomState::SelectingChart => {
                phira_mp_common::RoomState::SelectChart(snap.chart)
            }
            phira_mp_common::StrippedRoomState::WaitingForReady => {
                phira_mp_common::RoomState::WaitingForReady
            }
            phira_mp_common::StrippedRoomState::Playing => phira_mp_common::RoomState::Playing,
        }
    } else {
        phira_mp_common::RoomState::SelectChart(None)
    };

    let users = room
        .users()
        .await
        .into_iter()
        .chain(room.monitors().await)
        .map(|u| (u.id, u.to_info()))
        .collect();

    phira_mp_common::ClientRoomState {
        id: room.id.clone(),
        state,
        live: room.is_live(),
        locked: control.locked,
        cycle: control.cycle,
        is_host: control.host_id == Some(user.id),
        is_ready,
        users,
    }
}

/// Build a RoomData from the actor snapshot and room state.
pub(crate) async fn build_room_data(room: &crate::room::Room) -> phira_mp_common::RoomData {
    let control = room.control_snapshot();
    let snap = if let Some(server) = room.server.upgrade() {
        server.room_snapshot(&room.id.to_string())
    } else {
        None
    };
    let host = if control.system_host {
        -1
    } else {
        control.host_id.unwrap_or(-1)
    };
    let users: Vec<i32> = room.users().await.into_iter().map(|u| u.id).collect();
    let chart = snap.as_ref().and_then(|s| s.chart);
    let state = snap
        .as_ref()
        .map_or(phira_mp_common::StrippedRoomState::SelectingChart, |s| {
            s.stripped
        });
    let rounds = room
        .play_history
        .all()
        .await
        .iter()
        .map(|r| crate::room::protocol_round(r))
        .collect();
    phira_mp_common::RoomData {
        host,
        users,
        lock: control.locked,
        cycle: control.cycle,
        chart,
        state,
        rounds,
    }
}

pub async fn create_room(
    user: Arc<User>,
    id: RoomId,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    // 绝对预算已耗尽时拒绝创建——不得在客户端已超时之后
    // 拿到 user.room 写锁或写入 rooms 注册表。
    if crate::official_client_compat::timing::deadline_expired(deadline) {
        crate::official_client_compat::protocol_trace::ProtocolTrace::get()
            .late_commit
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        bail!("create room timed out");
    }
    let id_text = id.to_string();
    if let Some(command) = id_text.strip_prefix('_') {
        if user.server.is_admin_id(user.id).await {
            let command = decode_admin_room_command(command);
            let command = {
                let mut pending = user.admin_cli_pending.lock().await;
                match crate::cli::collect_cli_continuation(&mut *pending, command) {
                    Ok(Some(command)) => command,
                    Ok(None) => {
                        user.try_send(
                            ServerCommand::Message(Message::Chat {
                                user: 0,
                                content: crate::message_display::cli_message(
                                    &user.lang,
                                    &crate::l10n::translate_system(
                                        &user.lang,
                                        "cli-continuation-pending",
                                        &fluent::FluentArgs::new(),
                                    ),
                                ),
                            }),
                            None,
                        )
                        .await;
                        bail!("admin CLI command pending");
                    }
                    Err(_err) => {
                        user.try_send(
                            ServerCommand::Message(Message::Chat {
                                user: 0,
                                content: crate::message_display::cli_message(
                                    &user.lang,
                                    &crate::l10n::translate_system(
                                        &user.lang,
                                        "cli-continuation-error",
                                        &fluent::FluentArgs::new(),
                                    ),
                                ),
                            }),
                            None,
                        )
                        .await;
                        bail!("admin CLI continuation error");
                    }
                }
            };
            if command.is_empty() {
                user.try_send(
                    ServerCommand::Message(Message::Chat {
                        user: 0,
                        content: crate::message_display::cli_message(
                            &user.lang,
                            &crate::l10n::translate_system(
                                &user.lang,
                                "cli-empty-command",
                                &fluent::FluentArgs::new(),
                            ),
                        ),
                    }),
                    None,
                )
                .await;
                bail!("empty admin command");
            }
            crate::history::record_input("admin", &command);
            let lines =
                crate::cli::execute_cli_once(Arc::clone(&user.server), command.clone()).await;
            for content in crate::message_display::cli_chat_messages(&user.lang, &command, &lines)
            {
                user.try_send(
                    ServerCommand::Message(Message::Chat {
                        user: 0,
                        content,
                    }),
                    None,
                )
                .await;
            }
            bail!("admin CLI command executed");
        }
    }

    let mut room_guard = user.room.write().await;
    if room_guard.is_some() {
        bail!("{}", tl!("already-in-room"));
    }

    let mut map_guard = user.server.rooms.write().await;
    if map_guard.contains_key(&id) {
        bail!("{}", tl!("create-id-occupied"));
    }
    if let Some(limit) = user.server.config.max_rooms {
        if map_guard.len() >= limit {
            bail!(
                "{}",
                tl!("server-room-limit-reached", limit => limit.to_string())
            );
        }
    }
    if !user
        .server
        .room_creation_enabled
        .load(std::sync::atomic::Ordering::Acquire)
        && !user.server.is_admin_id(user.id).await
    {
        bail!("{}", tl!("room-creation-disabled"));
    }
    let max_users = user.server.config.max_users_per_room.unwrap_or(100);
    let room = Arc::new(crate::room::Room::new(
        id.clone(),
        Arc::downgrade(&user),
        Some(Arc::clone(&user.server.plugin_manager)),
        Arc::downgrade(&user.server),
        max_users,
        Some(Arc::clone(&user.server.round_store) as Arc<dyn crate::round_store::RoundStoreBackend>),
        Some(user.id),
        user.server.config.play_history_cache_size,
        user.server.config.chat_history_limit,
    ));
    map_guard.insert(id.clone(), Arc::clone(&room));
    let room_uuid = room.uuid;
    // Drop write lock so subsequent reads don't hang.
    drop(map_guard);
    // NOTE: Room::new() already adds the creator as a user (users: vec![host]).
    // Do NOT call room.add_user() here or the creator will be double-counted
    // in room.users(), causing a 2-person room to appear as 3 or the welcome
    // message to report 2 users when there is only 1.
    *room_guard = Some(Arc::clone(&room));
    // Host is set at actor init from creator_id (player-created rooms) or via
    // SetHost (admin). Server-created empty rooms keep host_id = None and
    // report host -1 (system host); joining an empty room never makes the
    // joiner host.
    // CreateRoom(Ok) establishes client room state; do not emit a room event to
    // the creator before that response.
    drop(room_guard);

    // The official CreateRoom(Ok) + Message::CreateRoom sequence must not
    // wait on PMP extension work. Room-event persistence, room history, plugin
    // events, runtime telemetry and mailbox pre-creation are all moved to a
    // response-after task bound to the create origin. The authoritative commit
    // (Room::new + registry insert + user.room) above stays synchronous because
    // the response and subsequent client commands depend on it.
    let origin = origin.clone();
    let server = Arc::clone(&user.server);
    let room_id = id.clone();
    let room_arc = Arc::clone(&room);
    let uid = user.id;
    crate::supervisor_actor::spawn_named(format!("create-room-post-{uid}"), async move {
        if !origin.is_current().await {
            tracing::debug!(
                user = uid,
                "post-create extension work runs for a superseded session"
            );
        }
        server
            .publish_room_event(RoomEvent::CreateRoom {
                room: room_id.clone(),
                data: build_room_data(&room_arc).await,
            })
            .await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        server
            .record_user_room_history(uid, room_id.to_string(), room_uuid.to_string(), now)
            .await;
        tracing::info!(user = uid, room = room_id.to_string(), room_uuid = %room_uuid, "user create room");
        tracing::info!("房间 '{}' 唯一标识: {}", room_id, room_uuid);
        server
            .dispatch_plugin_event(PluginEvent::RoomCreate {
                user_id: uid,
                room_id: room_id.to_string(),
            })
            .await;
        server.publish_runtime_event(crate::event_bus::MpEvent::RoomCreated {
            room_id: room_id.clone(),
            room_uuid,
        });
        // Pre-create the mailbox so the first join doesn't pay creation latency.
        let _ = server
            .room_commands
            .set_live(&server, &room_id.to_string(), true)
            .await;
    });

    Ok(())
}

/// Join 补偿守护——future 被取消（run_or_deadline 超时）时在 Drop
/// 中派发补偿 remove_user，杜绝 Ghost member。在连接映射成功
/// 后 disarm，避免双重补偿。
///
/// async Drop 不可用，因此 Drop 体通过 `supervisor_actor::spawn_named` 派发一个
/// best-effort 任务执行补偿；若补偿也失败，房间置 degraded，阻塞后续 Join 直到
/// 操作员 / 未来 reconcile 清空。
struct JoinCompensationGuard {
    server: Arc<crate::server::PlusServerState>,
    room_id: String,
    user_id: i32,
    /// 补偿 remove_user 携带的 room-actor origin token。保留原始 origin 使补偿
    /// 与 join 同源：若会话仍绑定则该补偿通过 stale 检查；若会话已被
    /// reconnect 取代则被拒绝 → 房间置 degraded（安全兜底）。
    room_origin: crate::room_actor::command::RoomOrigin,
    /// Actor AddUser 已提交成员——只有从此刻起的取消才需要补偿。
    committed: bool,
    /// 连接映射成功（或补偿已同步完成）——撤销 Drop 补偿，避免双重补偿。
    disarmed: bool,
}

impl JoinCompensationGuard {
    fn new(
        server: Arc<crate::server::PlusServerState>,
        room_id: String,
        user_id: i32,
        room_origin: crate::room_actor::command::RoomOrigin,
    ) -> Self {
        Self {
            server,
            room_id,
            user_id,
            room_origin,
            committed: false,
            disarmed: false,
        }
    }

    /// Actor AddUser 已提交成员——从现在起，任何提前取消都必须补偿。
    fn mark_committed(&mut self) {
        self.committed = true;
    }

    /// The mailbox reply was lost/timed out after enqueue. The actor may have
    /// committed, so the drop guard must still issue the idempotent removal.
    fn mark_uncertain(&mut self) {
        self.committed = true;
    }

    /// 连接映射成功（或补偿已同步完成）——撤销 Drop 补偿，避免双重补偿。
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for JoinCompensationGuard {
    fn drop(&mut self) {
        if !self.committed || self.disarmed {
            return;
        }
        let server = Arc::clone(&self.server);
        let room_id = self.room_id.clone();
        let user_id = self.user_id;
        let room_origin = self.room_origin;
        warn!(
            user = user_id,
            room = %room_id,
            "join_room cancelled mid-flight; spawning compensating remove_user"
        );
        crate::supervisor_actor::spawn_named(
            format!("join-compensate-{user_id}-{room_id}"),
            async move {
                // 补偿使用「内部清理 deadline」（200ms）而非命令原始
                // deadline——补偿必须在 handler 内完整跑完，绝不能被响应预算或外层
                // run_or_deadline 超时取消（取消会留下 Ghost member）。
                let cleanup_deadline = Instant::now() + std::time::Duration::from_millis(200);
                let compensation = server
                    .room_commands
                    .remove_user(
                        &server,
                        &room_id,
                        user_id,
                        Some(cleanup_deadline),
                        room_origin,
                    )
                    .await;
                if let Err(error) = compensation {
                    // A never-committed AddUser leaves no member to remove; the
                    // idempotent "not found" result is expected and must not
                    // degrade the room.
                    if !error.contains("not found") {
                        warn!(
                            user = user_id,
                            room = %room_id,
                            "drop-guard compensating remove_user failed; marking room degraded"
                        );
                        let _ = server
                            .room_commands
                            .set_degraded(&server, &room_id, true)
                            .await;
                    }
                }
            },
        );
    }
}

static JOIN_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// RAII reservation for a JoinRoom in progress. Clears the slot only when the
/// token still belongs to this join, so a stale guard cannot release a newer
/// join's reservation.
struct JoinReservation {
    user: Arc<User>,
    token: u64,
}

impl Drop for JoinReservation {
    fn drop(&mut self) {
        let mut joining = self
            .user
            .joining_room
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *joining == Some(self.token) {
            *joining = None;
        }
    }
}

pub async fn join_room(
    user: Arc<User>,
    category: SessionCategory,
    id: RoomId,
    monitor: bool,
    deadline: Instant,
    response_deadline: Instant,
    received_at: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    // `deadline` 是 COMMIT deadline（= response deadline 减去
    // `commit_response_reserve_ms`）——所有权威状态提交（add_user 等）必须在它
    // 之前完成；`response_deadline` 是 RESPONSE deadline，供最低响应时延等待与
    // JoinRoom(Ok) flush 使用（响应预算独立于提交预算）。
    // A late Join must never mutate authoritative room state. Every
    // pre-check step re-tests the commit deadline; an expired deadline bails
    // with a deterministic error response (no commit, no connection close).
    macro_rules! check_deadline {
        () => {
            if crate::official_client_compat::timing::deadline_expired(deadline) {
                bail!("join request timed out");
            }
        };
    }
    check_deadline!();

    // Do not hold user.room.write() across room-actor awaits: that forms an
    // AB-BA cycle with CloseRoom/KickUser write-lock paths. Reserve the join
    // slot instead; user.room stays None until the actor commit succeeds.
    if user.room.read().await.is_some() {
        bail!("{}", tl!("already-in-room"));
    }
    let token = JOIN_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut joining = user
            .joining_room
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if joining.is_some() {
            bail!("join already in progress");
        }
        *joining = Some(token);
    }
    let _join_reservation = JoinReservation {
        user: Arc::clone(&user),
        token,
    };
    check_deadline!();
    let room = user.server.rooms.read().await.get(&id).map(Arc::clone);
    let Some(room) = room else {
        bail!("{}", tl!("room-not-found"))
    };
    check_deadline!();
    // Role matrix: RoomMonitor never joins (permission gate), GameMonitor must
    // request monitor:true, and Normal may join as a read-only monitor only
    // when explicitly whitelisted (official TeamFlos/phira-monitor).
    //
    // The whitelist is read from `LiveConfig` so `config reload` takes effect
    // for the next join without a restart (UDS-04). The startup
    // `server.config.monitors` snapshot must not be consulted here.
    let monitor_whitelisted = {
        let live = user.server.live_config.read().await;
        live.monitors.contains(&user.id)
    };
    let effective_monitor = match resolve_monitor_role(category, monitor, monitor_whitelisted) {
        Ok(effective) => effective,
        Err(MonitorAdmissionError::MonitorRequiresDedicatedAuth) => {
            bail!("monitor access requires dedicated monitor authentication")
        }
        Err(MonitorAdmissionError::MonitorSessionMustRequestMonitor) => {
            bail!("monitor sessions must join with monitor: true")
        }
    };
    check_deadline!();

    // Monitors bypass player-only lock/ban/game-state gates.
    // No whitelist check — authentication at connection time is sufficient.
    let mut late_join = false;
    let mut need_abort = false;
    if !effective_monitor {
        // Use control_snapshot for lock check (actor-authoritative)
        let control = room.control_snapshot();
        if control.locked {
            bail!("{}", tl!("join-room-locked"));
        }
        check_deadline!();
        if user
            .server
            .ban_manager
            .is_room_banned(&room.uuid.to_string(), user.id)
            .await
        {
            bail!("{}", tl!("join-room-banned"));
        }
        // 白名单：非空时仅名单内用户（+ 房主 + 管理员）可加入。
        if !user
            .server
            .ban_manager
            .is_room_whitelisted(&room.uuid.to_string(), user.id)
            .await
            && Some(user.id) != control.host_id
            && !user.server.is_admin_id(user.id).await
        {
            bail!("{}", tl!("join-room-not-whitelisted"));
        }
        check_deadline!();
        // Read room lifecycle from actor snapshot for game state check.
        let stripped = if let Some(server) = room.server.upgrade() {
            server
                .room_snapshot(&room.id.to_string())
                .map(|s| s.stripped)
        } else {
            None
        };
        match stripped {
            Some(phira_mp_common::StrippedRoomState::SelectingChart) | None => {}
            Some(phira_mp_common::StrippedRoomState::WaitingForReady) => {
                // ProtocolHack: 断线重连进 WaitForReady 时客户端不知道谱面 ID，
                // 先以 SelectChart 响应让客户端拿到谱面，再异步切回 WaitForReady。
                // 这样客户端能正常显示谱面信息，同时知道需要准备。
                if category != SessionCategory::Normal {
                    bail!("{}", tl!("join-game-ongoing"));
                }
            }
            Some(phira_mp_common::StrippedRoomState::Playing) => {
                // 赛事模式：禁止 late-join——对局进行中不允许中途加入。
                if control.tournament {
                    bail!("{}", tl!("join-game-ongoing"));
                }
                let mut pending = user.join_pending_game.write().await;
                if pending.as_ref().map(|s| s.as_str()) == Some(id.to_string().as_str()) {
                    pending.take();
                    late_join = true;
                    need_abort = true;
                } else {
                    *pending = Some(id.to_string());
                    let _ = origin
                        .try_send(ServerCommand::Message(Message::Chat {
                            user: 0,
                            content: crate::message_display::system_message(
                                &user.lang,
                                &crate::l10n::translate_system(
                                    &user.lang,
                                    "join-game-ongoing-warning",
                                    &fluent::FluentArgs::new(),
                                ),
                            ),
                        }))
                        .await;
                    bail!("{}", tl!("join-game-ongoing"));
                }
            }
        }
        check_deadline!();
        if need_abort {
            // Route the abort through the actor mailbox (best-effort; the abort
            // of a stale game must not block the join or outlive its deadline).
            // Pin it to the round the session observed so a round change during
            // the mailbox wait cannot abort the new round.
            let round_id = user
                .server
                .room_commands
                .room_snapshot(&room.id.to_string())
                .and_then(|snapshot| snapshot.round_id);
            user.server
                .room_commands
                .abort_round(
                    &user.server,
                    &room.id.to_string(),
                    user.id,
                    round_id,
                    Some(deadline),
                    origin.to_room_origin(),
                )
                .await
                .ok();
        }
    }
    check_deadline!();

    // Verify the origin is still current before the AddUser commit point.
    // A superseded session (reconnect bumped the generation) must never mutate
    // authoritative room state — bail with a deterministic error.
    if !origin.is_current().await {
        bail!("stale session origin; refusing to join");
    }
    check_deadline!();

    // Room-full pre-check BEFORE the actor AddUser so a full room bails
    // deterministically instead of running actor AddUser + registry rollback.
    if !effective_monitor {
        let max_users = room.control_snapshot().max_users;
        if room.users().await.len() >= max_users {
            bail!("{}", tl!("join-room-full"));
        }
    }
    check_deadline!();

    // Join 补偿守护——arm 于 Actor AddUser 提交之前。若
    // `run_or_deadline` 在 AddUser 提交后、连接映射完成前取消本 future，Drop 会
    // 派发补偿 remove_user（AddUser 与连接映射是两个操作，取消发生在
    // 两者之间时原有补偿代码不运行，会留下 Ghost member）。连接映射成功后 disarm。
    let mut join_guard = JoinCompensationGuard::new(
        Arc::clone(&user.server),
        id.to_string(),
        user.id,
        origin.to_room_origin(),
    );

    // Route user/monitor add through mailbox for actor_state.members tracking.
    // This is the authoritative source — Room.users is derived for broadcast only.
    let add_result = user
        .server
        .room_commands
        .add_user_typed(
            &user.server,
            &id.to_string(),
            user.id,
            &user.name,
            Some(Arc::clone(&user)),
            effective_monitor,
            deadline,
            origin.to_room_origin(),
        )
        .await;
    match add_result {
        RoomCommandResult::Ok { .. } => join_guard.mark_committed(),
        RoomCommandResult::Err {
            delivery: RoomCommandDelivery::Uncertain,
            error,
        } => {
            // The actor may or may not have committed. Mark the guard so the
            // idempotent compensation runs on drop, then close the origin so the
            // client reconnects.
            join_guard.mark_uncertain();
            origin.close_uncertain().await;
            bail!("{}", tr(error));
        }
        RoomCommandResult::Err { error, .. } => bail!("{}", tr(error)),
    }
    // NOTE: after the actor AddUser commits, `deadline`（commit）不再是预检查。
    // 后续 flush 使用 `response_deadline` 的 remaining-budget
    // 超时 → close_uncertain + bail（uncertain-after-commit），绝不普通
    // bail——那会让用户已提交而客户端被误导。

    info!(
        user = user.id,
        room = id.to_string(),
        monitor = effective_monitor,
        "user join room"
    );
    user.monitor.store(effective_monitor, Ordering::SeqCst);

    {
        let mut room_slot = user.room.write().await;
        if room_slot.is_some() {
            // A concurrent force-move/join installed a room first. Bail before
            // disarming the compensation guard so the actor membership is
            // rolled back on drop.
            bail!("{}", tl!("already-in-room"));
        }
        *room_slot = Some(Arc::clone(&room));
    }
    // The actor command attached the connection and committed membership as a
    // single serialized operation. Keep the compensation guard armed until
    // the user-to-room binding is also installed; cancellation before this
    // point must remove the actor membership and registry entry.
    join_guard.disarm();

    // The actor AddUser promotes the first ordinary player in a hostless room
    // to host WITHOUT broadcasting ChangeHost(true). Run this only after the
    // user.room slot commit: a failed commit must not leave a host behind.
    // `became_host` is true when AddUser promoted this user; the single
    // ChangeHost(true) is deferred to the post-response queue so it cannot
    // arrive before JoinRoom(Ok). Cancellation from here on leaves the user
    // joined (the guard is disarmed) and a later join can still promote a host.
    let became_host = user
        .server
        .assign_room_host_if_missing(&room, &user, monitor, false)
        .await;
    tracing::debug!(user = user.id, room = %room.id, became_host, "join became_host");

    // 清除进行中游戏加入确认标记
    user.join_pending_game.write().await.take();

    let join = ServerCommand::OnJoinRoom(user.to_info());
    let message = ServerCommand::Message(Message::JoinRoom {
        user: user.id,
        name: user.name.clone(),
    });
    // Official phira-mp broadcasts OnJoinRoom then Message::JoinRoom to ALL
    // room members (including the joiner) BEFORE returning JoinRoom(Ok). The
    // joiner's client updates its roster from these packets and the response
    // carries the full snapshot, but the packet ORDER must match the official
    // server. broadcast_except would drop these two packets for the joiner.
    room.broadcast(join).await;
    room.broadcast(message).await;

    let mut users = room.users().await;
    if category != SessionCategory::GameMonitor {
        users.extend(room.monitors().await);
    }

    // ProtocolHack: 断线重连时，如果房间在 WaitForReady，先以 SelectChart
    // 响应让客户端拿到谱面 ID，再异步切回 WaitingForReady（Phira 客户端在
    // WaitingForReady 状态下不直接包含谱面 ID）。
    let (room_state, deferred_wfr) = if late_join {
        let chart = if let Some(server) = room.server.upgrade() {
            server
                .room_snapshot(&room.id.to_string())
                .and_then(|s| s.chart)
        } else {
            None
        };
        (phira_mp_common::RoomState::SelectChart(chart), false)
    } else {
        let client_state = build_client_room_state(&room, &user).await;
        let is_waiting = matches!(
            client_state.state,
            phira_mp_common::RoomState::WaitingForReady
        );
        (client_state.state, is_waiting)
    };

    // 先发送 JoinRoom(Ok) 响应，确保客户端先拿到完整快照。
    let response = JoinRoomResponse {
        state: room_state,
        users: users.into_iter().map(|user| user.to_info()).collect(),
        live: room.is_live(),
    };
    // JoinRoom(Ok) must not arrive before the minimum response latency
    // window (the official client installs its callback after send).
    // 最低响应时延等待与 JoinRoom(Ok) flush 共用 RESPONSE deadline
    //（`response_deadline`，完整预算）——权威提交已用 `deadline`（commit），
    // 响应预算独立保留给本 flush，避免「服务端已提交、客户端已超时」。
    crate::official_client_compat::timing::CompatTiming::from_config(&user.server.config)
        .wait_until_minimum_bounded(received_at, Some(response_deadline))
        .await;

    // The JoinRoom(Ok) flush uses the RESPONSE deadline — remaining
    // budget only, never an independent 5s constant. The flush is bound to
    // the ORIGIN session, so after a reconnect it can never reach (or close)
    // the new session.
    let remaining = response_deadline.saturating_duration_since(Instant::now());
    let flushed = match tokio::time::timeout(
        remaining,
        origin.send_and_flush(ServerCommand::JoinRoom(Ok(response))),
    )
    .await
    {
        Ok(Ok(())) => {
            let trace = crate::official_client_compat::protocol_trace::ProtocolTrace::get();
            trace.response_queued.fetch_add(1, Ordering::Relaxed);
            trace.response_flushed.fetch_add(1, Ordering::Relaxed);
            trace.record_response_latency(received_at);
            true
        }
        _ => {
            // After the official join sequence was already broadcast,
            // a flush failure or timeout is UNCERTAIN. Never run an incomplete
            // transaction rollback (remove_user would broadcast Leave to a
            // client that may already have installed the room). Close the origin
            // transport and bail; the reconnect Authenticate restores state.
            warn!(
                user = user.id,
                room = %id,
                "JoinRoom send_and_flush failed within deadline; closing origin transport"
            );
            origin.close_uncertain().await;
            bail!("failed to deliver JoinRoom response to client");
        }
    };
    let _ = flushed;

    // ── After the official response is proven flushed ────────────────────
    // Compensations and extension work are response-after. Same
    // origin compensations are emitted in fixed PostResponseKind order
    // (ChangeHost before ChangeState) by the compat queue.
    let mut compensations = Vec::new();
    if became_host {
        compensations.push(
            crate::official_client_compat::post_response::PostResponseItem::to_origin(
                origin.clone(),
                crate::official_client_compat::post_response::PostResponseKind::ChangeHost,
                ServerCommand::ChangeHost(true),
                "first-user-host",
            ),
        );
    }
    if deferred_wfr {
        // ProtocolHack: 客户端刚收到 SelectChart 快照，需在官方响应 flush
        // 之后发送 GameStart 让客户端切换到 WaitingForReady 并显示准备按钮。
        compensations.push(
            crate::official_client_compat::post_response::PostResponseItem::to_origin(
                origin.clone(),
                crate::official_client_compat::post_response::PostResponseKind::ChangeState,
                ServerCommand::Message(Message::GameStart { user: 0 }),
                "join-reconnect-wait-for-ready",
            ),
        );
    }
    if !compensations.is_empty() {
        crate::official_client_compat::post_response::schedule_post_response(
            &user.server.config,
            compensations,
        );
    }

    // 再发送聊天历史（仅 Chat 消息），让客户端在完整快照后接收增量消息。
    // Delivery is bound to the join's origin, never the user's current session.
    {
        let history = room.chat_history.read().await;
        for msg in history.iter() {
            if let Message::Chat {
                user: chat_user,
                content,
            } = msg
            {
                let _ = origin
                    .try_send(ServerCommand::Message(Message::Chat {
                        user: *chat_user,
                        content: content.clone(),
                    }))
                    .await;
            }
        }
    }

    // 记录进房时间（游玩时长按房间内时间统计）。Monitors never count.
    if !effective_monitor {
        crate::internal_hooks::playtime_room_enter(user.id, &user.server);
    }

    // 加入游玩中房间 → 注册进度通知订阅（actor 复核 Playing 后立即推送
    // 第一次，之后每 30 秒由 mailbox 周期推送；轮次结束/离开房间自动停止）。
    // 响应后 spawn，不阻塞 join 主路径。
    if late_join {
        let server = Arc::clone(&user.server);
        let room_id = id.to_string();
        let uid = user.id;
        tokio::spawn(async move {
            let _ = server
                .room_commands
                .register_progress(&server, &room_id, uid)
                .await;
        });
    }

    // Room event / plugin / runtime telemetry / history / metadata / live /
    // display-name are extension work — never block the JoinRoom(Ok) flush or
    // the actor task. All of it runs in a response-after task.
    let server = Arc::clone(&user.server);
    let room_id = id.clone();
    let room_arc = Arc::clone(&room);
    let uid = user.id;
    let uname = user.name.clone();
    let is_normal = category == SessionCategory::Normal;
    let joined_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    crate::supervisor_actor::spawn_named(format!("join-post-{uid}"), async move {
        if !monitor {
            server
                .publish_room_event(RoomEvent::JoinRoom {
                    room: room_id.clone(),
                    user: uid,
                })
                .await;
        }
        // Protocol-only game monitors are not exposed as players to plugins.
        if is_normal {
            server
                .dispatch_plugin_event(PluginEvent::RoomJoin {
                    user_id: uid,
                    room_id: room_id.to_string(),
                    is_monitor: monitor,
                })
                .await;
            server.publish_runtime_event(crate::event_bus::MpEvent::RoomJoined {
                room_id: room_id.clone(),
                user_id: uid,
            });
        }
        server
            .record_user_room_history(
                uid,
                room_id.to_string(),
                room_arc.uuid.to_string(),
                joined_at,
            )
            .await;
        server.refresh_room_display_metadata_background(&room_arc);
        // Route SetLive(true) and set_display_name through mailbox — fire-and-forget.
        let _ = server
            .room_commands
            .set_live(&server, &room_id.to_string(), true)
            .await;
        let _ = server
            .room_commands
            .set_display_name(&server, &room_id.to_string(), uid, &uname)
            .await;
    });

    Ok(())
}

pub async fn leave_room(
    user: Arc<User>,
    category: SessionCategory,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    user.join_pending_game.write().await.take();
    let room = current_room(&user).await?;
    let room_id = room.id.clone();
    info!(
        user = user.id,
        room = room.id.to_string(),
        "user leave room"
    );
    // Route through mailbox for actor_state.members update and Room cleanup.
    let result = user
        .server
        .room_commands
        .remove_user(
            &user.server,
            &room.id.to_string(),
            user.id,
            Some(deadline),
            origin.to_room_origin(),
        )
        .await;
    // Actor RemoveUser 失败时返回 Err，不再走 direct fallback。
    if result.is_err() {
        let err_msg = format!("Actor RemoveUser failed for user {}", user.id);
        warn!("{}", err_msg);
        return Err(anyhow::anyhow!(err_msg));
    }
    // Host transfer on leave is handled inside the actor's RemoveUser handler
    // (the single choke point shared by explicit LeaveRoom, host disconnect,
    // dangle-grace, and kick) — the previous block here only covered the
    // explicit-leave path and was broken because `host_id` was never cleared,
    // so assign_room_host_if_missing bailed when `host_id.is_some()`.
    // LeaveRoom is published once by the RoomActor RemoveUser choke point;
    // publishing here as well duplicated the event for every explicit leave.

    if category == SessionCategory::Normal {
        user.server
            .dispatch_plugin_event(PluginEvent::RoomLeave {
                user_id: user.id,
                room_id: room_id.to_string(),
            })
            .await;
        user.server
            .publish_runtime_event(crate::event_bus::MpEvent::RoomLeft {
                room_id: room.id.clone(),
                user_id: user.id,
            });
    }

    Ok(())
}

pub async fn lock_room(
    user: Arc<User>,
    lock: bool,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    let room = current_room(&user).await?;
    if !is_host_for_room(&room, &user).await {
        bail!("{}", tl!("only-host-can-do"));
    }
    info!(
        user = user.id,
        room = room.id.to_string(),
        lock,
        "lock room"
    );
    user.server
        .room_commands
        .set_lock_as(
            &user.server,
            &room.id.to_string(),
            lock,
            user.id,
            Some(deadline),
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    // Broadcast to all users including the sender (host): the host's client
    // needs Message::LockRoom to update its local lock state in the UI.
    room.send(Message::LockRoom { lock }).await;
    Ok(())
}

pub async fn cycle_room(
    user: Arc<User>,
    cycle: bool,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    let room = current_room(&user).await?;
    if !is_host_for_room(&room, &user).await {
        bail!("{}", tl!("only-host-can-do"));
    }
    info!(
        user = user.id,
        room = room.id.to_string(),
        cycle,
        "cycle room"
    );
    user.server
        .room_commands
        .set_cycle_as(
            &user.server,
            &room.id.to_string(),
            cycle,
            user.id,
            Some(deadline),
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    // See lock_room comment — the host's client needs the event too.
    room.send(Message::CycleRoom { cycle }).await;
    Ok(())
}

pub async fn select_chart(
    user: Arc<User>,
    id: i32,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    let room = current_room_in_select_chart(&user).await?;
    if !is_host_for_room(&room, &user).await {
        bail!("{}", tl!("only-host-can-do"));
    }
    if crate::official_client_compat::timing::deadline_expired(deadline) {
        bail!("select chart timed out");
    }
    let span = debug_span!(
        "select chart",
        user = user.id,
        room = room.id.to_string(),
        chart = id
    );
    async move {
        trace!("fetch");
        // Use live_config endpoint first, falling back to config file.
        let endpoint = resolve_phira_api_endpoint_for_room(&user.server, Some(&room)).await;
        // The external Phira API fetch is bounded by the command's
        // remaining absolute deadline — a slow/blocked API must never let a
        // SelectChart commit after the client already timed out.
        let fetch_budget = deadline.saturating_duration_since(Instant::now());
        let (chart_name, chart_meta, file_url): (
            String,
            Option<(String, String, String, Option<f32>, Option<String>)>,
            Option<String>,
        ) = match tokio::time::timeout(
            fetch_budget,
            user.server.phira_client.get_json::<crate::server::Chart>(
                &endpoint,
                None,
                &format!("/chart/{id}"),
                None,
                crate::phira_client::PhiraRetryNoticeTarget::Silent,
                None,
            ),
        )
        .await
        {
            Ok(Ok(chart)) => (
                chart.name,
                Some((
                    chart.charter,
                    chart.composer,
                    chart.level,
                    chart.rating,
                    chart.chart_updated,
                )),
                chart.file,
            ),
            Ok(Err(_)) => {
                tracing::warn!("failed to fetch chart {id} from Phira API; using ID as name");
                (format!("#{id}"), None, None)
            }
            Err(_) => {
                // Deadline exhausted before the API returned — the client has
                // already timed out. Do not commit the chart.
                bail!("select chart timed out fetching chart metadata");
            }
        };
        debug!("chart name: {chart_name}");

        // Refuse a late commit — the client has already timed out.
        if crate::official_client_compat::timing::deadline_expired(deadline) {
            bail!("select chart timed out");
        }
        // Route state mutation through RoomActor mailbox for serialized access.
        user.server
            .room_commands
            .set_chart(
                &user.server,
                &room.id.to_string(),
                id,
                &chart_name,
                user.id,
                Some(deadline),
                origin.to_room_origin(),
            )
            .await
            .map_err(|e| anyhow!("{}", tr(e)))?;

        // Duration probing is deliberately detached from the SessionActor
        // commit path. It uses the same chart id as the committed selection so
        // a late probe can never overwrite a newer chart selection.
        if let Some(url) = file_url {
            let state = Arc::clone(&user.server);
            let cid = id;
            let rid = room.id.to_string();
            tokio::spawn(async move {
                match state.phira_client.fetch_chart_duration(&url).await {
                    Some(duration) => {
                        if let Err(error) = state
                            .room_commands
                            .set_chart_duration(&state, &rid, Some(duration), Some(cid))
                            .await
                        {
                            warn!(chart = cid, %error, "failed to record chart duration");
                        } else {
                            debug!(chart = cid, duration, "chart duration set");
                        }
                    }
                    None => {
                        // 明确回写失败状态：订阅者只会收到一次“解析失败”提示，
                        // 对局超时继续走长兜底值。
                        if let Err(error) = state
                            .room_commands
                            .set_chart_duration(&state, &rid, None, Some(cid))
                            .await
                        {
                            warn!(chart = cid, %error, "failed to record chart duration failure");
                        }
                        warn!(
                            chart = cid,
                            "chart duration probe failed, using long fallback"
                        );
                    }
                }
            });
        }

        // 广播谱面信息（谱师/曲师/难度/评分）——按用户语言本地化
        if let Some((charter, composer, level, rating, chart_updated)) = chart_meta {
            if !charter.is_empty() || !composer.is_empty() {
                let room_seq = Some(
                    room.last_room_seq
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
                for user in room.users().await.into_iter().chain(room.monitors().await) {
                    let lang = user.lang.clone();
                    let rating_part = rating
                        .map(|r| {
                            let mut a = fluent::FluentArgs::new();
                            a.set("rating", format!("{r:.3}"));
                            crate::l10n::translate_system(&lang, "chart-rating", &a)
                        })
                        .unwrap_or_default();
                    let updated_part = chart_updated
                        .as_deref()
                        .map(|s| {
                            let mut a = fluent::FluentArgs::new();
                            a.set("date", &s[..s.len().min(10)]);
                            crate::l10n::translate_system(&lang, "chart-updated", &a)
                        })
                        .unwrap_or_default();
                    let mut args = fluent::FluentArgs::new();
                    args.set("charter", &charter);
                    args.set("composer", &composer);
                    args.set("level", &level);
                    args.set("rating", &rating_part);
                    args.set("updated", &updated_part);
                    let content = crate::message_display::chart_info_message(
                        &lang,
                        &crate::l10n::translate_system(&lang, "chart-info-line", &args),
                    );
                    user.try_send(
                        ServerCommand::Message(Message::Chat { user: 0, content }),
                        room_seq,
                    )
                    .await;
                }
            }
        }
        Ok(())
    }
    .instrument(span)
    .await
}

pub async fn request_start(
    user: Arc<User>,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    let room = current_room_in_select_chart(&user).await?;
    if !is_host_for_room(&room, &user).await {
        bail!("{}", tl!("only-host-can-do"));
    }
    // Check admin_start_pending via snapshot.
    let control = room.control_snapshot();
    if control.admin_start_pending {
        bail!("{}", tl!("admin-start-in-progress"));
    }
    // Check chart from snapshot.
    let has_chart = if let Some(server) = room.server.upgrade() {
        server
            .room_snapshot(&room.id.to_string())
            .map(|s| s.chart.is_some())
            .unwrap_or(false)
    } else {
        false
    };
    if !has_chart {
        bail!("{}", tl!("start-no-chart-selected"));
    }
    debug!(room = room.id.to_string(), "room wait for ready");
    // Route through per-room mailbox for serialized state mutation.
    user.server
        .room_commands
        .host_start(
            &user.server,
            &room.id.to_string(),
            user.id,
            deadline,
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    Ok(())
}

pub async fn ready(user: Arc<User>, deadline: Instant, origin: &CommandOrigin) -> Result<()> {
    // Monitors are read-only spectators: a silent Ok, never counted in the
    // room-actor ready set and never broadcast (official monitor compatibility).
    if user.monitor.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let room = current_room(&user).await?;
    user.server
        .room_commands
        .set_ready(
            &user.server,
            &room.id.to_string(),
            user.id,
            deadline,
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    Ok(())
}

pub async fn cancel_ready(
    user: Arc<User>,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    // Monitors never entered the ready set; CancelReady is a silent no-op.
    if user.monitor.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let room = current_room(&user).await?;
    user.server
        .room_commands
        .cancel_ready(
            &user.server,
            &room.id.to_string(),
            user.id,
            deadline,
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    Ok(())
}

pub async fn played(
    user: Arc<User>,
    id: i32,
    deadline: Instant,
    origin: &CommandOrigin,
) -> Result<()> {
    let room = current_room(&user).await?;
    // Capture the round incarnation when the Played command is handled, before
    // the remote record fetch. This is the round the finishing client actually
    // played. If the room cycles to the next round while the fetch/mailbox
    // waits, the actor rejects the stale result instead of inserting it into
    // the new round.
    let round_id = user
        .server
        .room_commands
        .room_snapshot(&room.id.to_string())
        .and_then(|snapshot| snapshot.round_id);
    // Use live_config endpoint first, falling back to config file.
    let endpoint = resolve_phira_api_endpoint_for_room(&user.server, Some(&room)).await;
    // The remote record fetch is bounded by the command's remaining
    // absolute deadline — a slow/blocked Phira API must never let Played commit
    // after the client already timed out.
    let fetch_budget = deadline.saturating_duration_since(Instant::now());
    let res: crate::server::Record = tokio::time::timeout(
        fetch_budget,
        user.server.phira_client.get_json(
            &endpoint,
            None,
            &format!("/record/{id}"),
            None,
            PhiraRetryNoticeTarget::User(user.as_ref()),
            None,
        ),
    )
    .await
    .map_err(|_| anyhow!("played record fetch timed out"))??;
    if crate::official_client_compat::timing::deadline_expired(deadline) {
        bail!("played timed out");
    }
    if res.player != user.id {
        bail!("{}", tl!("invalid-record"));
    }
    debug!(
        room = room.id.to_string(),
        user = user.id,
        "user played: {res:?}"
    );
    // Refuse a late commit — the client has already timed out.
    if crate::official_client_compat::timing::deadline_expired(deadline) {
        bail!("played timed out");
    }
    // Route state mutation through RoomActor mailbox. The result is pinned to
    // the incarnation captured above so a round change during the fetch or
    // mailbox wait cannot leak it into the next round.
    user.server
        .room_commands
        .submit_result(
            &user.server,
            &room.id.to_string(),
            user.id,
            round_id,
            res.id,
            res.score,
            res.accuracy,
            res.perfect,
            res.good,
            res.bad,
            res.miss,
            res.max_combo,
            res.full_combo,
            res.std,
            res.std_score,
            Some(deadline),
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    Ok(())
}

pub async fn abort(user: Arc<User>, deadline: Instant, origin: &CommandOrigin) -> Result<()> {
    let room = current_room(&user).await?;
    let round_id = user
        .server
        .room_commands
        .room_snapshot(&room.id.to_string())
        .and_then(|snapshot| snapshot.round_id);
    user.server
        .room_commands
        .abort_round(
            &user.server,
            &room.id.to_string(),
            user.id,
            round_id,
            Some(deadline),
            origin.to_room_origin(),
        )
        .await
        .map_err(|e| anyhow!("{}", tr(e)))?;
    Ok(())
}

/// Whether a room may appear in player-facing room listings.
///
/// Hidden rooms are administrative-only: they remain reachable through the
/// console and the local control socket, but must not be exposed through
/// `QueryRoomInfo` (neither in the room map nor in the user to room index).
fn room_listing_visible(hidden: bool) -> bool {
    !hidden
}

pub async fn query_room_info(user: Arc<User>) -> Result<ServerCommand> {
    let rooms: Vec<(phira_mp_common::RoomId, Arc<crate::room::Room>)> = {
        let rooms_guard = user.server.rooms.read().await;
        rooms_guard
            .iter()
            .map(|(id, room)| (id.clone(), Arc::clone(room)))
            .collect()
    };
    let mut info: HashMap<phira_mp_common::RoomId, phira_mp_common::RoomData> = HashMap::new();
    let mut user_room_map: HashMap<i32, phira_mp_common::RoomId> = HashMap::new();
    for (id, room) in rooms {
        if !room_listing_visible(room.control_snapshot().hidden) {
            continue;
        }
        for u in room.users().await {
            user_room_map.insert(u.id, id.clone());
        }
        info.insert(id.clone(), build_room_data(&room).await);
    }
    Ok(ServerCommand::RoomResponse(Ok((info, user_room_map))))
}

#[cfg(test)]
mod monitor_admission_tests {
    use super::{resolve_monitor_role, MonitorAdmissionError};
    use crate::session::SessionCategory;

    #[test]
    fn normal_without_whitelist_cannot_join_as_monitor() {
        assert_eq!(
            resolve_monitor_role(SessionCategory::Normal, true, false),
            Err(MonitorAdmissionError::MonitorRequiresDedicatedAuth)
        );
    }

    #[test]
    fn whitelisted_normal_may_join_as_monitor() {
        // This is the official TeamFlos/phira-monitor path: a whitelisted
        // Normal account sends JoinRoom{monitor:true}.
        assert_eq!(
            resolve_monitor_role(SessionCategory::Normal, true, true),
            Ok(true)
        );
        // Without the request flag the whitelist must not silently turn a
        // normal player into a monitor.
        assert_eq!(
            resolve_monitor_role(SessionCategory::Normal, false, true),
            Ok(false)
        );
    }

    #[test]
    fn whitelist_does_not_elevate_console() {
        assert_eq!(
            resolve_monitor_role(SessionCategory::Console, true, true),
            Err(MonitorAdmissionError::MonitorRequiresDedicatedAuth)
        );
    }

    #[test]
    fn dedicated_monitor_sessions_must_request_monitor() {
        for category in [SessionCategory::RoomMonitor, SessionCategory::GameMonitor] {
            assert_eq!(
                resolve_monitor_role(category, true, false),
                Ok(true),
                "{category:?} must join as monitor"
            );
            assert_eq!(
                resolve_monitor_role(category, false, false),
                Err(MonitorAdmissionError::MonitorSessionMustRequestMonitor),
                "{category:?} must not join as a player"
            );
        }
    }
}

#[cfg(test)]
mod room_listing_visibility_tests {
    use super::room_listing_visible;

    #[test]
    fn hidden_room_is_not_listed() {
        assert!(!room_listing_visible(true));
    }

    #[test]
    fn normal_room_is_listed() {
        assert!(room_listing_visible(false));
    }
}
