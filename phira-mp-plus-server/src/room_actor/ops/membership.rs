use super::super::{
    command::{RoomActorCommand, RoomCommandKind, RoomOrigin},
    RoomCommandGateway, RoomCommandResult,
};
use crate::server::PlusServerState;
use serde_json::Value;
use std::time::Instant;

impl RoomCommandGateway {
    /// Kick a user/monitor from a room.
    pub async fn kick_user(
        &self,
        state: &PlusServerState,
        room_id: &str,
        target_id: i32,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let rid = room_id.to_string();
        let result = self
            .room_mailbox(&rid, None, |reply| RoomActorCommand::KickUser {
                room_id: rid.clone(),
                target_id,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::KickUser.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }

    /// Close and remove a room.
    pub async fn close_room(
        &self,
        state: &PlusServerState,
        room_id: &str,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let result = self
            .room_mailbox(room_id, None, |reply| RoomActorCommand::CloseRoom {
                room_id: room_id.to_string(),
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::CloseRoom.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }

    // ── AddUser ────────────────────────────────────────────────────────────

    pub async fn add_user(
        &self,
        state: &PlusServerState,
        room_id: &str,
        user_id: i32,
        user_name: &str,
        connection: Option<std::sync::Arc<crate::session::User>>,
        monitor: bool,
        deadline: Instant,
        origin: RoomOrigin,
    ) -> Result<Value, String> {
        self.add_user_typed(
            state, room_id, user_id, user_name, connection, monitor, deadline, origin,
        )
        .await
        .into_untyped()
    }

    /// Typed variant: preserves `RoomCommandDelivery::Uncertain` so the join
    /// path can fail closed (close the origin transport) instead of treating a
    /// lost reply as a definite rejection.
    pub async fn add_user_typed(
        &self,
        state: &PlusServerState,
        room_id: &str,
        user_id: i32,
        user_name: &str,
        connection: Option<std::sync::Arc<crate::session::User>>,
        monitor: bool,
        deadline: Instant,
        origin: RoomOrigin,
    ) -> RoomCommandResult {
        let started = Instant::now();
        let rid = room_id.to_string();
        let uname = user_name.to_string();
        let result = self
            .room_mailbox(&rid, Some(deadline), |reply| RoomActorCommand::AddUser {
                room_id: rid.clone(),
                user_id,
                user_name: uname,
                connection,
                monitor,
                deadline,
                origin,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::AddUser.action(),
            room_id,
            started,
            result,
        )
    }

    // ── RemoveUser ──────────────────────────────────────────────────────────

    pub async fn remove_user(
        &self,
        state: &PlusServerState,
        room_id: &str,
        user_id: i32,
        deadline: Option<Instant>,
        origin: RoomOrigin,
    ) -> Result<Value, String> {
        let deadline =
            deadline.unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(30));
        let started = Instant::now();
        let rid = room_id.to_string();
        let result = self
            .room_mailbox(&rid, Some(deadline), |reply| RoomActorCommand::RemoveUser {
                room_id: rid.clone(),
                user_id,
                deadline,
                origin,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::RemoveUser.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }

    // ── SetLive ─────────────────────────────────────────────────────────────

    /// Set the live flag for the room.
    pub async fn set_live(
        &self,
        state: &PlusServerState,
        room_id: &str,
        live: bool,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let rid = room_id.to_string();
        let result = self
            .room_mailbox(&rid, None, |reply| RoomActorCommand::SetLive {
                room_id: rid.clone(),
                live,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::SetLive.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }

    // ── SetDegraded ─────────────────────────────────────────────────────────

    /// 设置房间 degraded 标志。Join 补偿失败后置 true 以阻塞后续
    /// Join（Ghost member 清理延后）；操作员 / 未来的 reconcile 可置 false 恢复。
    pub async fn set_degraded(
        &self,
        state: &PlusServerState,
        room_id: &str,
        degraded: bool,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let rid = room_id.to_string();
        let result = self
            .room_mailbox(&rid, None, |reply| RoomActorCommand::SetDegraded {
                room_id: rid.clone(),
                degraded,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::SetDegraded.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }

    /// 赛事模式房间（房间级配置）。开启后禁用 PMP 默认交互行为，交 PPB 编排。
    pub async fn set_tournament(
        &self,
        state: &PlusServerState,
        room_id: &str,
        tournament: bool,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let rid = room_id.to_string();
        let result = self
            .room_mailbox(&rid, None, |reply| RoomActorCommand::SetTournament {
                room_id: rid.clone(),
                tournament,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::SetTournament.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }

    // ── SendChat ────────────────────────────────────────────────────────────

    /// 广播一条房间聊天消息。消息不改变房间状态，但与其它房间命令共用
    /// 同一条 mailbox，避免与成员变更/关房产生顺序竞态。
    pub async fn send_chat(
        &self,
        state: &PlusServerState,
        room_id: &str,
        user: i32,
        content: String,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let rid = room_id.to_string();
        let result = self
            .room_mailbox(&rid, None, |reply| RoomActorCommand::SendChat {
                room_id: rid.clone(),
                user,
                content,
                reply,
            })
            .await;
        self.finish_command(
            state,
            RoomCommandKind::SendChat.action(),
            room_id,
            started,
            result,
        )
        .into_untyped()
    }
}
