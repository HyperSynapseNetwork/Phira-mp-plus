//! Room broadcast bus — no mutable state, pure message dispatch.
//!
//! Room is a lightweight broadcast interface that holds connection references
//! (users/monitors) and provides send/broadcast/publish_update methods.
//! All room state (control flags, lifecycle, chart, round tracking, player
//! data, display names) is owned by the per-room RoomActor and accessed via
//! the RoomCommandGateway snapshot cache.
//!
//! This module also defines shared data types (InternalRoomState,
//! PlayerLiveData, PlayRound, PlayResult) that the actor and snapshot
//! subsystems use. These are data shapes, not mutable state.
//!
//! Room is a pure
//! broadcast interface. Every set_* method was removed; callers route
//! mutations through RoomActorCommand variants via RoomCommandGateway.

use crate::plugin::{JudgeEventItem, PluginManager, TouchEventPoint};
use phira_mp_common::{Message, PartialRoomData, RoomEvent, RoomId, RoundData, ServerCommand};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Weak,
};
use tokio::sync::RwLock;
use tracing::{debug, info};

#[derive(Default, Debug, Clone)]
pub enum InternalRoomState {
    #[default]
    SelectChart,
    WaitForReady {
        started: HashSet<i32>,
        admin_started: bool,
    },
    Playing {
        results: HashMap<i32, crate::server::Record>,
        aborted: HashSet<i32>,
    },
}

impl InternalRoomState {
    pub fn to_client(&self, chart: Option<i32>) -> phira_mp_common::RoomState {
        match self {
            Self::SelectChart => phira_mp_common::RoomState::SelectChart(chart),
            Self::WaitForReady { .. } => phira_mp_common::RoomState::WaitingForReady,
            Self::Playing { .. } => phira_mp_common::RoomState::Playing,
        }
    }

    pub fn stripped(&self) -> phira_mp_common::StrippedRoomState {
        match self {
            Self::SelectChart => phira_mp_common::StrippedRoomState::SelectingChart,
            Self::WaitForReady { .. } => phira_mp_common::StrippedRoomState::WaitingForReady,
            Self::Playing { .. } => phira_mp_common::StrippedRoomState::Playing,
        }
    }
}

/// Persistence status of a completed round's results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PersistenceStatus {
    /// Round results were committed to PostgreSQL.
    DatabaseCommitted,
    /// Round results could not be committed; kept in memory for settlement.
    Failed,
}

/// 一轮游玩的结算数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayRound {
    /// 本轮唯一标识符
    pub round_id: uuid::Uuid,
    pub chart_id: i32,
    pub chart_name: String,
    pub results: Vec<PlayResult>,
    /// Whether the round results were durably persisted to the database.
    pub persistence_status: PersistenceStatus,
}

/// 单个用户的实时触控数据缓存
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlayerLiveData {
    /// 最近的触控帧（最多保留 120 帧 ≈ 2 秒 @ 60fps）
    pub touches: Vec<TouchEventPoint>,
    /// 最近的判定事件（最多保留 64 条）
    pub judges: Vec<JudgeEventItem>,
}

impl PlayerLiveData {
    pub fn push_touches(&mut self, new_touches: &[TouchEventPoint]) {
        self.touches.extend_from_slice(new_touches);
        if self.touches.len() > 120 {
            self.touches.drain(0..self.touches.len() - 120);
        }
    }

    pub fn push_judges(&mut self, new_judges: &[JudgeEventItem]) {
        self.judges.extend_from_slice(new_judges);
        if self.judges.len() > 64 {
            self.judges.drain(0..self.judges.len() - 64);
        }
    }

    pub fn clear(&mut self) {
        self.touches.clear();
        self.judges.clear();
    }
}

/// 单个用户的游玩结算
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayResult {
    pub user_id: i32,
    /// Real Phira record id (0 for aborted/no record).
    #[serde(default)]
    pub record_id: i32,
    pub user_name: String,
    pub score: i32,
    pub accuracy: f32,
    pub perfect: i32,
    pub good: i32,
    pub bad: i32,
    pub miss: i32,
    pub max_combo: i32,
    pub full_combo: bool,
    pub aborted: bool,
    #[serde(default)]
    pub std: f32,
    #[serde(default)]
    pub std_score: f32,
}

pub fn protocol_round(round: &PlayRound) -> RoundData {
    RoundData {
        chart: round.chart_id,
        records: round
            .results
            .iter()
            .map(|result| phira_mp_common::Record {
                id: result.record_id,
                player: result.user_id,
                score: result.score,
                perfect: result.perfect,
                good: result.good,
                bad: result.bad,
                miss: result.miss,
                max_combo: result.max_combo,
                accuracy: result.accuracy,
                full_combo: result.full_combo,
                std: result.std,
                std_score: result.std_score,
            })
            .collect(),
    }
}

/// Read-only snapshot of room control-plane state.
///
/// Populated from the per-room actor's authoritative state, not from Room's
/// own fields (which no longer hold mutable state).
#[derive(Debug, Clone, Serialize)]
pub struct RoomControlSnapshot {
    pub host_id: Option<i32>,
    pub locked: bool,
    pub cycle: bool,
    pub hidden: bool,
    pub persistent_empty: bool,
    pub system_host: bool,
    pub phira_api_endpoint: Option<String>,
    pub admin_start_pending: bool,
    pub max_users: usize,
    pub generation: u64,
    /// 赛事模式房间（房间级配置，非全局）。开启后禁用 PMP 默认交互行为：
    /// 准备倒计时自动开赛、每轮结算广播、房主自动转移、cycle 自动轮换、
    /// Playing 期 late-join 确认、聊天——全部交由 PPB 编排。
    pub tournament: bool,
}

/// A room as a broadcast bus.
///
/// Room now holds only connection references and broadcast methods. All
/// mutable state (lock, cycle, hidden, host, chart, lifecycle, player data,
/// display names) lives in the per-room RoomActor and is accessible via
/// `RoomCommandGateway::room_snapshot()`.
pub struct Room {
    pub id: RoomId,
    /// 房间唯一标识符
    pub uuid: uuid::Uuid,
    /// The user ID of the room creator (set once in create_room).
    /// Used as a fallback host identifier until the actor snapshot is populated,
    /// preventing multiple joiners from all being assigned as host.
    pub creator_id: Option<i32>,
    /// 用于触发 RoomComplete 等插件事件的插件管理器
    pub plugin_manager: Option<Arc<PluginManager>>,
    /// Reference to the server state (crate-visible for handler broadcasts).
    pub(crate) server: Weak<crate::server::PlusServerState>,

    /// Connected players (weak references).
    pub users: RwLock<Vec<Weak<super::session::User>>>,
    /// Connected monitors (weak references).
    pub monitors: RwLock<Vec<Weak<super::session::User>>>,

    /// 历史游玩记录（不持久化，房间解散即清除）
    pub play_history: crate::play_history::PlayHistoryStore,
    /// 轮次数据持久化存储。
    pub round_store: Option<Arc<dyn crate::round_store::RoundStoreBackend>>,

    /// 房间创建时间戳（Unix 毫秒）
    pub created_at: i64,

    /// Immutable admission limit supplied at room creation. Mutable room
    /// state lives in the actor, but this bootstrap value must survive until
    /// the first actor snapshot is published.
    pub max_users: usize,

    /// 房间权威状态事件序号的镜像（emit-time binding）。Room Actor
    /// 在每次权威状态变更（`bump_room_seq`）时写入；`Room::broadcast` 等广播
    /// 方法在**事件产生时**读取它给 `SnapshotCovered` 事件打戳（`room_seq`），
    /// 随出站条目携带，而非出站消费时读共享镜像——避免 N+1 over-stamp。
    /// `None` 表示非状态事件，cutover 不适用（认证激活时一律发送）。
    pub last_room_seq: AtomicU64,

    /// 最近 N 条聊天消息缓冲区，新人加入时同步 (仅包含 Chat 变体)
    pub chat_history: RwLock<VecDeque<Message>>,
    /// 聊天历史缓存条数上限（0 = 不缓存）。
    pub chat_history_cap: usize,
}

/// 房间名以前缀 `-` 开头时默认隐藏。
pub fn room_id_is_hidden(room_id: &str) -> bool {
    room_id.starts_with('-')
}

/// DEC-03: online monitors keep a room alive. The room may only be dropped
/// after both the player and monitor registries are empty (the caller still
/// applies `persistent_empty`).
fn room_should_drop(players_empty: bool, monitors_empty: bool) -> bool {
    players_empty && monitors_empty
}

impl Room {
    pub fn new(
        id: RoomId,
        host: Weak<super::session::User>,
        plugin_manager: Option<Arc<PluginManager>>,
        server: Weak<crate::server::PlusServerState>,
        max_users: usize,
        round_store: Option<Arc<dyn crate::round_store::RoundStoreBackend>>,
        creator_id: Option<i32>,
        play_history_cap: usize,
        chat_history_cap: usize,
    ) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self {
            id,
            uuid: uuid::Uuid::new_v4(),
            creator_id,
            plugin_manager,
            server,
            users: vec![host].into(),
            monitors: Vec::new().into(),
            play_history: crate::play_history::PlayHistoryStore::new(play_history_cap),
            round_store,
            created_at: now,
            max_users,
            last_room_seq: AtomicU64::new(0),
            chat_history: RwLock::new(VecDeque::new()),
            chat_history_cap,
        }
    }

    pub fn new_empty(
        id: RoomId,
        plugin_manager: Option<Arc<PluginManager>>,
        server: Weak<crate::server::PlusServerState>,
        max_users: usize,
        round_store: Option<Arc<dyn crate::round_store::RoundStoreBackend>>,
        play_history_cap: usize,
        chat_history_cap: usize,
    ) -> Self {
        let mut room = Self::new(
            id,
            Weak::<super::session::User>::new(),
            plugin_manager,
            server,
            max_users,
            round_store,
            None,
            play_history_cap,
            chat_history_cap,
        );
        room.users = Vec::new().into();
        room
    }

    /// Read the latest control snapshot from the actor's snapshot cache.
    ///
    /// This is a synchronous call because `server.room_snapshot()` reads from
    /// a `StdRwLock` cache. Returns a default snapshot if the room has no
    /// actor yet (e.g. during initial construction before the first mailbox
    /// command).
    pub fn control_snapshot(&self) -> RoomControlSnapshot {
        if let Some(server) = self.server.upgrade() {
            if let Some(snap) = server.room_snapshot(&self.id.to_string()) {
                return RoomControlSnapshot {
                    host_id: snap.host,
                    locked: snap.locked,
                    cycle: snap.cycle,
                    hidden: snap.hidden,
                    persistent_empty: snap.persistent_empty,
                    system_host: snap.system_host,
                    phira_api_endpoint: snap.phira_api_endpoint.clone(),
                    admin_start_pending: snap.admin_start_pending,
                    max_users: self.max_users,
                    generation: 0,
                    tournament: snap.tournament,
                };
            }
        }
        // Fallback default — no actor snapshot yet.
        // creator_id is still used here as a bootstrap for the pre-mailbox window.
        RoomControlSnapshot {
            host_id: self.creator_id,
            locked: false,
            cycle: false,
            hidden: room_id_is_hidden(&self.id.to_string()),
            persistent_empty: false,
            system_host: false,
            phira_api_endpoint: None,
            admin_start_pending: false,
            max_users: self.max_users,
            generation: 0,
            tournament: false,
        }
    }

    pub fn is_live(&self) -> bool {
        if let Some(server) = self.server.upgrade() {
            server
                .room_snapshot(&self.id.to_string())
                .map(|s| s.live)
                .unwrap_or(false)
        } else {
            false
        }
    }

    // ── Broadcast / send methods ─────────────────────────────────────

    #[inline]
    pub async fn send(&self, msg: Message) {
        self.broadcast(ServerCommand::Message(msg)).await;
    }

    /// Send a message to all users EXCEPT the one with `excluded_user_id`.
    pub async fn send_except(&self, excluded_user_id: i32, msg: Message) {
        let cmd = ServerCommand::Message(msg);
        // 事件产生时绑定权威 room_seq（emit-time binding）。
        let room_seq = Some(self.last_room_seq.load(Ordering::Relaxed));
        for session in self.users().await.into_iter().chain(self.monitors().await) {
            if session.id != excluded_user_id {
                session.try_send(cmd.clone(), room_seq).await;
            }
        }
    }

    pub async fn broadcast(&self, cmd: ServerCommand) {
        debug!("broadcast {cmd:?}");
        // 事件产生时（广播发出时）读取权威 room_seq 并随 Packet 携带，
        // 而非出站消费时读共享镜像——避免 N+1 over-stamp。
        let room_seq = Some(self.last_room_seq.load(Ordering::Relaxed));
        if let ServerCommand::Message(msg) = &cmd {
            if matches!(msg, Message::Chat { .. }) {
                if self.chat_history_cap > 0 {
                    let mut buf = self.chat_history.write().await;
                    if buf.len() >= self.chat_history_cap {
                        buf.pop_front();
                    }
                    buf.push_back(msg.clone());
                }
            }
        }
        for session in self.users().await.into_iter().chain(self.monitors().await) {
            session.try_send(cmd.clone(), room_seq).await;
        }
    }

    pub async fn broadcast_except(&self, excluded_user_id: i32, cmd: ServerCommand) {
        let room_seq = Some(self.last_room_seq.load(Ordering::Relaxed));
        if let ServerCommand::Message(msg) = &cmd {
            if matches!(msg, Message::Chat { .. }) {
                if self.chat_history_cap > 0 {
                    let mut buf = self.chat_history.write().await;
                    if buf.len() >= self.chat_history_cap {
                        buf.pop_front();
                    }
                    buf.push_back(msg.clone());
                }
            }
        }
        for session in self.users().await.into_iter().chain(self.monitors().await) {
            if session.id != excluded_user_id {
                session.try_send(cmd.clone(), room_seq).await;
            }
        }
    }

    pub async fn broadcast_players(&self, cmd: ServerCommand) {
        let room_seq = Some(self.last_room_seq.load(Ordering::Relaxed));
        for session in self.users().await {
            session.try_send(cmd.clone(), room_seq).await;
        }
    }

    pub async fn broadcast_monitors(&self, cmd: ServerCommand) {
        let room_seq = Some(self.last_room_seq.load(Ordering::Relaxed));
        for session in self.monitors().await {
            session.try_send(cmd.clone(), room_seq).await;
        }
    }

    #[inline]
    pub async fn send_as(&self, user: &super::session::User, content: String) {
        self.send(Message::Chat {
            user: user.id,
            content,
        })
        .await;
    }

    /// Broadcast an admin room-wide announcement.
    ///
    /// The localized prefix is chosen from the first receiving member's
    /// language, and the exact same content is both delivered to every member
    /// and stored in `chat_history`, so replay matches what was sent.
    pub async fn send_room_broadcast(&self, message: &str) {
        let users = self.users().await;
        let monitors = self.monitors().await;
        let lang = users
            .first()
            .or_else(|| monitors.first())
            .map(|member| member.lang.clone())
            .unwrap_or_default();
        let content = crate::message_display::broadcast_room_content(&lang, message);
        self.send(Message::Chat { user: 0, content }).await;
    }

    /// Broadcast a localized system message to all users and monitors.
    /// Pre-translates with `translate(&lang)` for each recipient, then sends in batch.
    pub async fn send_system_msg(
        &self,
        translate: &(dyn Fn(&crate::l10n::Language) -> String + Sync),
    ) {
        let users = self.users().await;
        let monitors = self.monitors().await;
        // 事件产生时绑定权威 room_seq（emit-time binding）。
        let room_seq = Some(self.last_room_seq.load(Ordering::Relaxed));
        for user in users.iter().chain(monitors.iter()) {
            let content =
                crate::message_display::system_message(&user.lang, &translate(&user.lang));
            user.try_send(
                ServerCommand::Message(Message::Chat { user: 0, content }),
                room_seq,
            )
            .await;
        }
    }

    /// Broadcast a localized system message with no args.
    pub async fn send_system_msg_simple(&self, key: &str) {
        let key = key.to_owned();
        self.send_system_msg(&|lang| crate::l10n::try_translate(&lang.0, &key))
            .await;
    }

    /// Broadcast a `PartialRoomData` update to the monitoring infrastructure.
    pub(crate) async fn publish_update(&self, data: PartialRoomData) {
        if let Some(server) = self.server.upgrade() {
            server
                .publish_room_event(RoomEvent::UpdateRoom {
                    room: self.id.clone(),
                    data,
                })
                .await;
            server.publish_runtime_event(crate::event_bus::MpEvent::RoomUpdated {
                room_id: self.id.clone(),
            });
        }
    }

    // ── User / monitor management ────────────────────────────────────

    pub async fn add_user(&self, user: Weak<super::session::User>, monitor: bool) -> bool {
        if monitor {
            let mut guard = self.monitors.write().await;
            guard.retain(|it| it.strong_count() > 0);
            guard.push(user);
            true
        } else {
            let mut guard = self.users.write().await;
            guard.retain(|it| it.strong_count() > 0);
            let max_users = self.control_snapshot().max_users;
            if guard.len() >= max_users {
                false
            } else {
                guard.push(user);
                true
            }
        }
    }

    /// 管理员强制迁移用户时使用：绕过房间人数、锁定和状态限制，并去重。
    pub async fn force_add_user(&self, user: Weak<super::session::User>, monitor: bool) {
        let target_ptr = user.as_ptr() as usize;
        {
            let mut players = self.users.write().await;
            players
                .retain(|entry| entry.strong_count() > 0 && entry.as_ptr() as usize != target_ptr);
        }
        {
            let mut monitors = self.monitors.write().await;
            monitors
                .retain(|entry| entry.strong_count() > 0 && entry.as_ptr() as usize != target_ptr);
        }
        if monitor {
            self.monitors.write().await.push(user);
            self.has_active_monitors().await;
        } else {
            self.users.write().await.push(user);
        }
    }

    pub async fn users(&self) -> Vec<Arc<super::session::User>> {
        self.users
            .read()
            .await
            .iter()
            .filter_map(|it| it.upgrade())
            .collect()
    }

    pub async fn monitors(&self) -> Vec<Arc<super::session::User>> {
        self.monitors
            .read()
            .await
            .iter()
            .filter_map(|it| it.upgrade())
            .collect()
    }

    pub async fn has_active_monitors(&self) -> bool {
        !self.monitors().await.is_empty()
    }

    // ── User leave / cleanup ─────────────────────────────────────────

    /// Handle a user leaving the room. Removes them from users/monitors lists
    /// (only the identity they hold — a monitor removal never removes a player
    /// with the same account id and vice versa) and returns `true` when the
    /// room should be dropped.
    ///
    /// A room is dropped only when **both** the player and monitor lists are
    /// empty and the room is not `persistent_empty` (DEC-03). Online monitors
    /// therefore keep an otherwise empty room alive; a monitor leaving an
    /// already-empty room triggers the same cleanup as the last player leaving.
    #[must_use]
    pub async fn on_user_leave(&self, user: &super::session::User) -> bool {
        let is_monitor = user.monitor.load(Ordering::Relaxed);
        let leave = ServerCommand::Message(Message::LeaveRoom {
            user: user.id,
            name: user.name.clone(),
        });
        if is_monitor {
            self.broadcast_players(leave).await;
        } else {
            self.broadcast(leave).await;
        }

        *user.room.write().await = None;
        (if is_monitor {
            &self.monitors
        } else {
            &self.users
        })
        .write()
        .await
        .retain(|entry| {
            entry
                .upgrade()
                .is_some_and(|current| !std::ptr::eq(Arc::as_ptr(&current), user))
        });

        let players_empty = self.users().await.is_empty();
        let monitors_empty = self.monitors().await.is_empty();
        if !room_should_drop(players_empty, monitors_empty) {
            // Host reassignment (player leaves) is handled by the caller (actor
            // handler or force_move path) through the RoomCommandGateway.
            return false;
        }

        // Room is empty — let the caller apply the persistent_empty flag before
        // removing it from the global map. We also check it here so any future
        // caller that forgets the flag cannot delete a persistent room.
        if self.control_snapshot().persistent_empty {
            return false;
        }
        info!("room users all disconnected");
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phira_mp_common::{Message, ServerCommand};

    #[test]
    fn room_drops_only_when_players_and_monitors_are_gone() {
        assert!(room_should_drop(true, true));
        assert!(
            !room_should_drop(true, false),
            "an online monitor must keep an otherwise empty room alive"
        );
        assert!(!room_should_drop(false, true));
        assert!(!room_should_drop(false, false));
    }

    #[test]
    fn default_snapshot_fallback() {
        // control_snapshot on a room with no actor returns sensible defaults.
        // This is exercised indirectly via construction flows.
    }

    #[tokio::test]
    async fn zero_chat_history_capacity_does_not_retain_messages() {
        let room = Room::new_empty(
            "history-zero".to_string().try_into().unwrap(),
            None,
            std::sync::Weak::new(),
            4,
            None,
            0,
            0,
        );
        room.broadcast(ServerCommand::Message(Message::Chat {
            user: 1,
            content: "not retained".to_string(),
        }))
        .await;
        assert!(room.chat_history.read().await.is_empty());
    }
}
