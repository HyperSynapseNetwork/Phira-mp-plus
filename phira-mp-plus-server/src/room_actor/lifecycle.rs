//! Room lifecycle trait — abstraction over Room broadcast and Server event
//! dispatch.
//!
//! Replaces the pattern of passing separate `(&PlusServerState, &Arc<Room>)`
//! to handler functions.  Handler functions now take `&dyn RoomLifecycle`,
//! which provides a unified interface for broadcasts, plugin events, runtime
//! events, room updates, and user access.
//!
//! The trait deliberately does not expose `PlusServerState`.  The handful of
//! runtime services the state machine needs (persistence admission, playtime
//! accounting, plugin response-after dispatch) are narrow methods, so tests
//! can drive the real `RoomCommandHandler` with an in-memory lifecycle instead
//! of booting PostgreSQL and the plugin host.
//!
//! ## Usage
//!
//! ```ignore
//! use super::lifecycle::{RoomLifecycle, DefaultRoomLifecycle};
//!
//! let room = Arc::clone(&self.room);
//! let lc = DefaultRoomLifecycle::new(room, Arc::clone(&server_arc));
//! handler::do_something(&lc, &mut as_).await;
//! ```

use crate::event_bus::MpEvent;
use crate::l10n::Language;
use crate::persistence::PersistenceEvent;
use crate::plugin::PluginEvent;
use crate::room::Room;
use crate::server::state::PlusServerState;
use crate::session::User;
use async_trait::async_trait;
use phira_mp_common::{Message, PartialRoomData, RoomEvent, RoomId, ServerCommand};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Lightweight view of a room member.
///
/// Production members wrap the real `User`; test members are inert and only
/// carry the identity the state machine needs (id/name/language/monitor).
#[derive(Clone)]
pub struct RoomMember {
    pub id: i32,
    pub name: String,
    pub lang: Language,
    pub monitor: bool,
    user: Option<Arc<User>>,
    /// Test-only sink for direct `try_send` traffic (e.g. CancelReady).
    outbox: Option<Arc<Mutex<Vec<ServerCommand>>>>,
}

impl RoomMember {
    pub(crate) fn from_user(user: Arc<User>) -> Self {
        let monitor = user.monitor.load(Ordering::SeqCst);
        Self {
            id: user.id,
            name: user.name.clone(),
            lang: user.lang.clone(),
            monitor,
            user: Some(user),
            outbox: None,
        }
    }

    /// Test-only member with no backing session.
    #[allow(dead_code)]
    pub(crate) fn fake(id: i32, name: impl Into<String>, monitor: bool) -> Self {
        Self {
            id,
            name: name.into(),
            lang: Language::default(),
            monitor,
            user: None,
            outbox: None,
        }
    }

    /// Test-only member that records direct sends into `outbox`.
    pub(crate) fn fake_with_outbox(
        id: i32,
        name: impl Into<String>,
        monitor: bool,
        outbox: Arc<Mutex<Vec<ServerCommand>>>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            lang: Language::default(),
            monitor,
            user: None,
            outbox: Some(outbox),
        }
    }

    pub async fn try_send(&self, cmd: ServerCommand, room_seq: Option<u64>) {
        if let Some(user) = &self.user {
            user.try_send(cmd, room_seq).await;
        } else if let Some(outbox) = &self.outbox {
            outbox
                .lock()
                .expect("room member outbox poisoned")
                .push(cmd);
        }
    }

    pub async fn clear_room(&self) {
        if let Some(user) = &self.user {
            *user.room.write().await = None;
        }
    }

    pub fn set_game_time_neg_inf(&self) {
        if let Some(user) = &self.user {
            user.game_time
                .store(f32::NEG_INFINITY.to_bits(), Ordering::Relaxed);
        }
    }

    fn as_user(&self) -> Option<&Arc<User>> {
        self.user.as_ref()
    }
}

/// Lifecycle abstraction for room command handlers.
///
/// All methods take `&self` so the lifecycle can be held behind a shared
/// reference while the actor state is mutated separately.
#[async_trait]
pub trait RoomLifecycle: Send + Sync {
    /// Get a reference to the underlying Room broadcast bus.
    fn room(&self) -> &Arc<Room>;

    // ── Runtime services (narrow, mockable façade over PlusServerState) ──

    /// Configured playing-timeout offset in seconds (0 disables the deadline).
    fn playing_timeout_offset_secs(&self) -> u64;

    /// Account room playtime when a user leaves.
    fn record_playtime_room_leave(&self, user_id: i32);

    /// Publish a low-level runtime event (used for diagnostics/event bus).
    fn publish_custom_event(&self, event: MpEvent);

    /// Current room-command gateway sequence (cutover token).
    fn room_command_seq(&self) -> u64;

    /// Dispatch a plugin event after the actor reply (response-after).
    fn dispatch_plugin_event_after(&self, task_name: String, event: PluginEvent);

    /// Commit a completed round to PostgreSQL. Returns `true` only after the
    /// round transaction committed (or the test sink accepted it).
    async fn enqueue_round_completed(&self, event: PersistenceEvent) -> bool;

    /// Return the origin binding generation + currently bound session id for
    /// a user. `None` means the user is no longer registered.
    async fn origin_binding(&self, user_id: i32) -> Option<(u64, Option<Uuid>)>;

    /// Look up a registered user's display name (actor snapshot fallback).
    async fn lookup_user_name(&self, user_id: i32) -> Option<String>;

    // ── Broadcast / send ──────────────────────────────────────────

    /// Broadcast a `ServerCommand` to all users and monitors.
    async fn broadcast(&self, cmd: ServerCommand);

    /// Send a `Message` to all users and monitors.
    async fn send_msg(&self, msg: Message);

    // ── Room updates ─────────────────────────────────────────────

    /// Publish a `PartialRoomData` update to the monitoring infrastructure.
    async fn publish_update(&self, data: PartialRoomData);

    // ── Plugin events ────────────────────────────────────────────

    /// Dispatch a plugin event inline.
    async fn dispatch_plugin_event(&self, event: PluginEvent);

    // ── Server events ────────────────────────────────────────────

    /// Publish a runtime event.
    fn publish_runtime_event(&self, event: MpEvent) -> usize;

    /// Publish a room event.
    async fn publish_room_event(&self, event: RoomEvent);

    // ── User access ─────────────────────────────────────────────

    /// Get all connected users in the room.
    async fn users(&self) -> Vec<RoomMember>;

    /// Get all connected monitors in the room.
    async fn monitors(&self) -> Vec<RoomMember>;

    // ── User lifecycle ──────────────────────────────────────────

    /// Handle a user leaving the room. Returns `true` if the room should be
    /// dropped (both players and monitors are gone; callers still apply
    /// `persistent_empty`).
    async fn on_user_leave(&self, member: &RoomMember) -> bool;

    /// Remove the room from the server's room registry.
    async fn remove_room(&self, room_id: &RoomId);

    /// Reset in-game timers for all users.
    async fn reset_game_time(&self) {
        for user in self.users().await {
            user.set_game_time_neg_inf();
        }
    }
}

/// Default implementation of [`RoomLifecycle`] that wraps a `Room` broadcast
/// bus and a `PlusServerState` Arc (持有 owned `Arc`，这样插件
/// 事件可以克隆出独立引用放到 Actor reply 之后的后台任务里执行)。
pub struct DefaultRoomLifecycle {
    room: Arc<Room>,
    state: Arc<PlusServerState>,
}

impl DefaultRoomLifecycle {
    pub fn new(room: Arc<Room>, state: Arc<PlusServerState>) -> Self {
        Self { room, state }
    }
}

#[async_trait]
impl RoomLifecycle for DefaultRoomLifecycle {
    fn room(&self) -> &Arc<Room> {
        &self.room
    }

    fn playing_timeout_offset_secs(&self) -> u64 {
        self.state.config.playing_timeout_offset_secs
    }

    fn record_playtime_room_leave(&self, user_id: i32) {
        crate::internal_hooks::playtime_room_leave(user_id, &self.state);
    }

    fn publish_custom_event(&self, event: MpEvent) {
        self.state.event_bus.publish(event);
    }

    fn room_command_seq(&self) -> u64 {
        self.state.room_commands.command_seq()
    }

    fn dispatch_plugin_event_after(&self, task_name: String, event: PluginEvent) {
        let srv = Arc::clone(&self.state);
        crate::supervisor_actor::spawn_named(task_name, async move {
            srv.dispatch_plugin_event(event).await;
        });
    }

    async fn enqueue_round_completed(&self, event: PersistenceEvent) -> bool {
        self.state.persistence_worker.enqueue(event).await.is_ok()
    }

    async fn origin_binding(&self, user_id: i32) -> Option<(u64, Option<Uuid>)> {
        let user = {
            let users = self.state.users.read().await;
            users.get(&user_id).map(Arc::clone)
        }?;
        let binding = user.binding.read().await;
        let session_id = binding
            .session
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map(|s| s.id);
        Some((binding.generation, session_id))
    }

    async fn lookup_user_name(&self, user_id: i32) -> Option<String> {
        let users = self.state.users.read().await;
        users.get(&user_id).map(|user| user.name.clone())
    }

    async fn broadcast(&self, cmd: ServerCommand) {
        self.room.broadcast(cmd).await;
    }

    async fn send_msg(&self, msg: Message) {
        self.room.send(msg).await;
    }

    async fn publish_update(&self, data: PartialRoomData) {
        self.room.publish_update(data).await;
    }

    async fn dispatch_plugin_event(&self, event: PluginEvent) {
        self.state.dispatch_plugin_event(event).await;
    }

    fn publish_runtime_event(&self, event: MpEvent) -> usize {
        self.state.publish_runtime_event(event)
    }

    async fn publish_room_event(&self, event: RoomEvent) {
        self.state.publish_room_event(event).await;
    }

    async fn users(&self) -> Vec<RoomMember> {
        self.room
            .users()
            .await
            .into_iter()
            .map(RoomMember::from_user)
            .collect()
    }

    async fn monitors(&self) -> Vec<RoomMember> {
        self.room
            .monitors()
            .await
            .into_iter()
            .map(RoomMember::from_user)
            .collect()
    }

    async fn on_user_leave(&self, member: &RoomMember) -> bool {
        match member.as_user() {
            Some(user) => self.room.on_user_leave(user.as_ref()).await,
            None => false,
        }
    }

    async fn remove_room(&self, room_id: &RoomId) {
        self.state.rooms.write().await.remove(room_id);
    }
}
