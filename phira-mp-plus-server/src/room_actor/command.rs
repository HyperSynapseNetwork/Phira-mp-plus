//! Room actor command envelope types.

use super::RoomCommandResult;
use crate::plugin::{JudgeEventItem, TouchEventPoint};
use crate::session::User;
use std::sync::Arc;
use tokio::sync::oneshot;

/// Origin identity of the Session that issued a room command.
/// Session-originated commands carry `Some((session_id, generation))`; the
/// per-room actor re-validates this against the user's current binding at its
/// commit point, so a reconnect during mailbox wait makes the command stale
/// before any authoritative state is mutated. Non-session callers
/// (CLI/admin/recovery/plugin) pass `None`.
///
/// `pub(crate)`: `session.rs` (outside the `room_actor` module tree) projects a
/// `CommandOrigin` into this token via `CommandOrigin::to_room_origin`.
pub(crate) type RoomOrigin = Option<(uuid::Uuid, u64)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoomCommandKind {
    SetLock,
    SetCycle,
    SetHost,
    SetHidden,
    SetEndpoint,
    SetPersistentEmpty,
    CloseRoom,
    KickUser,
    StartRoom,
    CancelStart,
    HostStart,
    /// CLI `room ready`——进入准备阶段（WaitForReady，admin_started=false），
    /// 等待所有玩家 ready（或 ready_countdown 超时）。与 `StartRoom`（admin 强开）
    /// 不同：不跳过玩家准备检查，不立即开赛。
    EnterReadyPhase,
    SetChart,
    /// 写入/清空当前谱面时长（对局超时计算用）。
    SetChartDuration,
    /// 加入游玩中房间后注册进度通知订阅（每 30 秒推送一次，轮次结束清除）。
    RegisterProgress,
    SetReady,
    CancelReady,
    SubmitResult,
    AbortRound,
    AddUser,
    RemoveUser,
    SetLive,
    /// 设置房间 degraded 标志（Join 补偿失败后阻塞后续 Join，
    /// 直到操作员 / 未来 reconcile 清空）。
    SetDegraded,
    /// 赛事模式房间（房间级配置）：开启后禁用 PMP 默认交互行为，交 PPB 编排。
    SetTournament,
    /// 向房间广播一条系统聊天消息（管理端/状态查询用）。
    SendChat,
    AddTouches,
    AddJudges,
    SetDisplayName,
    TelemetryTouches,
    TelemetryJudges,
    /// 原子认证快照。认证路径经 room mailbox 获取一致快照。
    BindAndSnapshot,
    /// 内部响应后检查（`RemoveUser` 触发，fire-and-forget）。
    CheckAllReady,
}

impl RoomCommandKind {
    pub(super) fn action(self) -> &'static str {
        match self {
            Self::SetLock => "set_lock",
            Self::SetCycle => "set_cycle",
            Self::SetHost => "set_host",
            Self::SetHidden => "set_hidden",
            Self::SetEndpoint => "set_phira_api_endpoint",
            Self::CloseRoom => "close",
            Self::KickUser => "kick",
            Self::StartRoom => "start",
            Self::CancelStart => "cancel",
            Self::HostStart => "host_start",
            Self::EnterReadyPhase => "enter_ready_phase",
            Self::SetChart => "set_chart",
            Self::SetChartDuration => "set_chart_duration",
            Self::RegisterProgress => "register_progress",
            Self::SetReady => "set_ready",
            Self::CancelReady => "cancel_ready",
            Self::SubmitResult => "submit_result",
            Self::AbortRound => "abort_round",
            Self::AddUser => "add_user",
            Self::RemoveUser => "remove_user",
            Self::SetLive => "set_live",
            Self::SetDegraded => "set_degraded",
            Self::SetTournament => "set_tournament",
            Self::SendChat => "send_chat",
            Self::AddTouches => "add_touches",
            Self::AddJudges => "add_judges",
            Self::SetDisplayName => "set_display_name",
            Self::SetPersistentEmpty => "set_persistent_empty",
            Self::TelemetryTouches => "telemetry_touches",
            Self::TelemetryJudges => "telemetry_judges",
            Self::BindAndSnapshot => "bind_and_snapshot",
            Self::CheckAllReady => "check_all_ready",
        }
    }

    pub(super) fn stops_room_mailbox_after_execution(self) -> bool {
        matches!(self, Self::CloseRoom)
    }
}

pub(crate) enum RoomActorCommand {
    SetLock {
        room_id: String,
        locked: bool,
        actor_user_id: i32,
        /// Absolute actor deadline. The handler refuses the state
        /// transition when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation) that issued this
        /// command; re-validated at the commit point.
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetCycle {
        room_id: String,
        cycle: bool,
        actor_user_id: i32,
        /// Absolute actor deadline.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetHost {
        room_id: String,
        target_id: Option<i32>,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetHidden {
        room_id: String,
        hidden: bool,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetEndpoint {
        room_id: String,
        endpoint: Option<String>,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    #[allow(dead_code)]
    CloseRoom {
        room_id: String,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    KickUser {
        room_id: String,
        target_id: i32,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    StartRoom {
        room_id: String,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 进入准备阶段（CLI `room ready`，admin_started=false）。非会话
    /// （CLI/admin）路径，无 deadline/origin——与 `StartRoom` 同类。
    EnterReadyPhase {
        room_id: String,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    CancelStart {
        room_id: String,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    HostStart {
        room_id: String,
        user_id: i32,
        /// Absolute actor deadline. The handler refuses the state
        /// transition when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetChart {
        room_id: String,
        chart_id: i32,
        chart_name: String,
        actor_user_id: i32,
        /// Absolute actor deadline. The handler refuses to mutate
        /// the selected chart when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 写入/清空当前谱面时长（秒），供对局超时计算（选谱解析、结算释放）。
    SetChartDuration {
        room_id: String,
        duration: Option<f64>,
        /// When present, apply only if this chart is still selected. This
        /// prevents detached duration probes from overwriting a newer chart.
        expected_chart_id: Option<i32>,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 加入游玩中房间后注册进度通知订阅：actor 复核 Playing 后注册并立即
    /// 发送第一次进度通知，之后由 mailbox 周期维护每 30 秒推送一次。
    RegisterProgress {
        room_id: String,
        user_id: i32,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetReady {
        room_id: String,
        user_id: i32,
        /// Absolute actor deadline. The handler refuses to insert
        /// into `started` when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    CancelReady {
        room_id: String,
        user_id: i32,
        /// Absolute actor deadline.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SubmitResult {
        room_id: String,
        user_id: i32,
        /// Round incarnation the caller observed when the result was produced.
        /// The handler refuses the commit if the authoritative round moved
        /// (A ended, B started) while the command waited in the mailbox.
        /// `None` is reserved for non-session callers with no observed round.
        round_id: Option<uuid::Uuid>,
        /// Real Phira record id from the Played{id} command.
        record_id: i32,
        score: i32,
        accuracy: f32,
        perfect: i32,
        good: i32,
        bad: i32,
        miss: i32,
        max_combo: i32,
        full_combo: bool,
        std: f32,
        std_score: f32,
        /// Absolute actor deadline. The handler refuses to insert
        /// into `results` when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    AbortRound {
        room_id: String,
        user_id: i32,
        /// Round incarnation the caller observed. A mismatch (round A ended,
        /// round B started) refuses the abort so the new round is untouched.
        round_id: Option<uuid::Uuid>,
        /// Absolute actor deadline. The handler refuses to insert
        /// into `aborted` when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// Fire-and-forget telemetry variant — no oneshot reply, casts through
    /// a dedicated telemetry channel to avoid control mailbox contention.
    #[allow(dead_code)]
    TelemetryTouches {
        room_id: String,
        user_id: i32,
        touches: Vec<TouchEventPoint>,
    },
    /// Fire-and-forget telemetry variant — no oneshot reply.
    #[allow(dead_code)]
    TelemetryJudges {
        room_id: String,
        user_id: i32,
        judges: Vec<JudgeEventItem>,
    },
    #[allow(dead_code)]
    AddUser {
        room_id: String,
        user_id: i32,
        user_name: String,
        /// Connection reference attached in the same actor turn as the
        /// authoritative membership commit. `None` is used by benchmarks and
        /// internal recovery paths that have no live session.
        connection: Option<Arc<User>>,
        monitor: bool,
        /// Absolute actor deadline. The handler refuses to add the
        /// user when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    RemoveUser {
        room_id: String,
        user_id: i32,
        /// Absolute actor deadline. The handler refuses to remove
        /// the user when the deadline has already passed.
        deadline: std::time::Instant,
        /// Origin Session (id + generation).
        origin: RoomOrigin,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetLive {
        room_id: String,
        live: bool,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 设置房间 degraded 标志。Join 补偿失败后置 true 阻塞后续
    /// Join；操作员 / 未来 reconcile 可置 false 恢复。
    SetDegraded {
        room_id: String,
        degraded: bool,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 赛事模式房间（房间级配置）。开启后禁用 PMP 默认交互行为（准备倒计时
    /// 自动开赛、每轮结算广播、房主自动转移、cycle 自动轮换、Playing 期
    /// late-join 确认、聊天），交 PPB 编排。
    SetTournament {
        room_id: String,
        tournament: bool,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 向房间广播一条聊天消息。消息不修改房间状态，但通过 mailbox 串行化，
    /// 保证与成员变更、房间关闭等命令的顺序一致。
    SendChat {
        user: i32,
        content: String,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    #[allow(dead_code)]
    AddTouches {
        room_id: String,
        user_id: i32,
        touches: Vec<TouchEventPoint>,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    #[allow(dead_code)]
    AddJudges {
        room_id: String,
        user_id: i32,
        judges: Vec<JudgeEventItem>,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetDisplayName {
        room_id: String,
        user_id: i32,
        name: String,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    SetPersistentEmpty {
        room_id: String,
        persistent_empty: bool,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 原子认证快照。Room Actor 在自身的排序点一次性捕获
    /// `ClientRoomState`（state / members / display_names 全部来自
    /// `actor_state`），并返回网关 command_seq 作为 cutover token。认证路径
    /// 用它作为快照切换对齐点（快照切换后 cutover 只剔除 `SnapshotCovered`
    /// 事件）。
    BindAndSnapshot {
        room_id: String,
        user_id: i32,
        reply: oneshot::Sender<RoomCommandResult>,
    },
    /// 内部响应后命令——在 Actor 排序点执行 `check_all_ready`。
    /// fire-and-forget：发起方丢弃 reply 接收端，无客户端等待该回复。
    ///
    /// 暂未构造（RemoveUser 当前同步执行 check_all_ready 以避免 E0391 类型
    /// 循环）；保留供未来在 Actor 排序点异步重入检查使用。
    #[allow(dead_code)]
    CheckAllReady {
        room_id: String,
        /// 响应后检查的绝对 deadline。非会话内部路径，使用 30s 兜底。
        deadline: std::time::Instant,
        /// fire-and-forget：发起方丢弃 reply 接收端，无客户端等待。用
        /// `Sender<()>` 而非 `Sender<RoomCommandResult>`——避免 `RoomActorCommand`
        /// 通过 reply 类型依赖 `RoomCommandResult`（即 `execute_with_actor` 的
        /// 返回类型），消除 async opaque future 的 E0391 类型循环。
        reply: oneshot::Sender<()>,
    },
}

impl RoomActorCommand {
    pub(super) fn kind(&self) -> RoomCommandKind {
        match self {
            Self::SetLock { .. } => RoomCommandKind::SetLock,
            Self::SetCycle { .. } => RoomCommandKind::SetCycle,
            Self::SetHost { .. } => RoomCommandKind::SetHost,
            Self::SetHidden { .. } => RoomCommandKind::SetHidden,
            Self::SetEndpoint { .. } => RoomCommandKind::SetEndpoint,
            Self::CloseRoom { .. } => RoomCommandKind::CloseRoom,
            Self::KickUser { .. } => RoomCommandKind::KickUser,
            Self::StartRoom { .. } => RoomCommandKind::StartRoom,
            Self::EnterReadyPhase { .. } => RoomCommandKind::EnterReadyPhase,
            Self::CancelStart { .. } => RoomCommandKind::CancelStart,
            Self::HostStart { .. } => RoomCommandKind::HostStart,
            Self::SetChart { .. } => RoomCommandKind::SetChart,
            Self::SetChartDuration { .. } => RoomCommandKind::SetChartDuration,
            Self::RegisterProgress { .. } => RoomCommandKind::RegisterProgress,
            Self::SetReady { .. } => RoomCommandKind::SetReady,
            Self::CancelReady { .. } => RoomCommandKind::CancelReady,
            Self::SubmitResult { .. } => RoomCommandKind::SubmitResult,
            Self::AbortRound { .. } => RoomCommandKind::AbortRound,
            Self::AddUser { .. } => RoomCommandKind::AddUser,
            Self::RemoveUser { .. } => RoomCommandKind::RemoveUser,
            Self::SetLive { .. } => RoomCommandKind::SetLive,
            Self::SetDegraded { .. } => RoomCommandKind::SetDegraded,
            Self::SetTournament { .. } => RoomCommandKind::SetTournament,
            Self::SendChat { .. } => RoomCommandKind::SendChat,
            Self::AddTouches { .. } => RoomCommandKind::AddTouches,
            Self::AddJudges { .. } => RoomCommandKind::AddJudges,
            Self::SetDisplayName { .. } => RoomCommandKind::SetDisplayName,
            Self::SetPersistentEmpty { .. } => RoomCommandKind::SetPersistentEmpty,
            Self::TelemetryTouches { .. } => RoomCommandKind::TelemetryTouches,
            Self::TelemetryJudges { .. } => RoomCommandKind::TelemetryJudges,
            Self::BindAndSnapshot { .. } => RoomCommandKind::BindAndSnapshot,
            Self::CheckAllReady { .. } => RoomCommandKind::CheckAllReady,
        }
    }

    pub(super) fn reply_with(self, result: RoomCommandResult) {
        match self {
            Self::SetLock { reply, .. }
            | Self::SetCycle { reply, .. }
            | Self::SetHost { reply, .. }
            | Self::SetHidden { reply, .. }
            | Self::SetEndpoint { reply, .. }
            | Self::CloseRoom { reply, .. }
            | Self::KickUser { reply, .. }
            | Self::StartRoom { reply, .. }
            | Self::EnterReadyPhase { reply, .. }
            | Self::CancelStart { reply, .. }
            | Self::HostStart { reply, .. }
            | Self::SetChart { reply, .. }
            | Self::SetChartDuration { reply, .. }
            | Self::RegisterProgress { reply, .. }
            | Self::SetReady { reply, .. }
            | Self::CancelReady { reply, .. }
            | Self::SubmitResult { reply, .. }
            | Self::AbortRound { reply, .. }
            | Self::AddUser { reply, .. }
            | Self::RemoveUser { reply, .. }
            | Self::SetLive { reply, .. }
            | Self::SetDegraded { reply, .. }
            | Self::SetTournament { reply, .. }
            | Self::SendChat { reply, .. }
            | Self::AddTouches { reply, .. }
            | Self::AddJudges { reply, .. }
            | Self::SetDisplayName { reply, .. }
            | Self::SetPersistentEmpty { reply, .. }
            | Self::BindAndSnapshot { reply, .. } => {
                let _ = reply.send(result);
            }
            // CheckAllReady 是 fire-and-forget（Sender<()>）——确认已执行即可。
            Self::CheckAllReady { reply, .. } => {
                let _ = reply.send(());
            }
            // Telemetry variants are fire-and-forget — no reply channel.
            Self::TelemetryTouches { .. } | Self::TelemetryJudges { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_action_names_are_stable_contract() {
        assert_eq!(RoomCommandKind::SetLock.action(), "set_lock");
        assert_eq!(RoomCommandKind::SetCycle.action(), "set_cycle");
        assert_eq!(RoomCommandKind::SetHost.action(), "set_host");
        assert_eq!(RoomCommandKind::SetHidden.action(), "set_hidden");
        assert_eq!(
            RoomCommandKind::SetEndpoint.action(),
            "set_phira_api_endpoint"
        );
        assert_eq!(RoomCommandKind::CloseRoom.action(), "close");
        assert_eq!(RoomCommandKind::KickUser.action(), "kick");
        assert_eq!(RoomCommandKind::StartRoom.action(), "start");
        assert_eq!(
            RoomCommandKind::EnterReadyPhase.action(),
            "enter_ready_phase"
        );
        assert_eq!(RoomCommandKind::CancelStart.action(), "cancel");
        assert_eq!(
            RoomCommandKind::BindAndSnapshot.action(),
            "bind_and_snapshot"
        );
    }

    #[test]
    fn only_close_stops_room_mailbox_by_default() {
        assert!(RoomCommandKind::CloseRoom.stops_room_mailbox_after_execution());
        assert!(!RoomCommandKind::KickUser.stops_room_mailbox_after_execution());
        assert!(!RoomCommandKind::StartRoom.stops_room_mailbox_after_execution());
        assert!(!RoomCommandKind::CancelStart.stops_room_mailbox_after_execution());
    }
}
