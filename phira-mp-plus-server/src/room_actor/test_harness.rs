//! Deterministic test harness for the room state machine.
//!
//! This module drives the **real** `RoomCommandHandler::execute_with_actor`
//! (and the same `force_start_playing` path used by the ready countdown)
//! against an in-memory `RoomLifecycle`. It exists so behavior tests can cover
//! the user-visible P0 state transitions without booting PostgreSQL,
//! the plugin host, or network sessions.
//!
//! Production code does not use this module; it is `#[doc(hidden)]` and only
//! referenced by `tests/room_state_machine_tests.rs`.

use super::actor::{ChartDurationState, RoomActorState, RoomMembers, RoomState, RoundInfo};
use super::command::RoomActorCommand;
use super::context::RoomCommandContext;
use super::handler::{force_start_playing, RoomCommandHandler};
use super::lifecycle::{RoomLifecycle, RoomMember};
use crate::event_bus::MpEvent;
use crate::persistence::PersistenceEvent;
use crate::plugin::PluginEvent;
use crate::room::{InternalRoomState, Room, RoomControlSnapshot};
use crate::round_store::{RoundMeta, RoundStoreBackend};
use crate::session::User;
use async_trait::async_trait;
use phira_mp_common::{Message, PartialRoomData, RoomEvent, RoomId, ServerCommand};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

/// In-memory round store with a controllable `open_round` failure switch.
pub struct TestRoundStore {
    fail_open: AtomicBool,
    opens: AtomicUsize,
    opened: Mutex<Vec<RoundMeta>>,
}

impl Default for TestRoundStore {
    fn default() -> Self {
        Self {
            fail_open: AtomicBool::new(false),
            opens: AtomicUsize::new(0),
            opened: Mutex::new(Vec::new()),
        }
    }
}

impl TestRoundStore {
    /// Make subsequent `open_round` calls fail (or succeed again).
    pub fn set_fail_open(&self, fail: bool) {
        self.fail_open.store(fail, Ordering::SeqCst);
    }

    pub fn open_count(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    pub fn opened_rounds(&self) -> Vec<RoundMeta> {
        self.opened
            .lock()
            .expect("test round store poisoned")
            .clone()
    }
}

#[async_trait]
impl RoundStoreBackend for TestRoundStore {
    async fn open_round(&self, meta: &RoundMeta) -> std::io::Result<()> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        if self.fail_open.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected round-open failure"));
        }
        self.opened
            .lock()
            .expect("test round store poisoned")
            .push(meta.clone());
        Ok(())
    }
}

/// In-memory lifecycle implementation for handler behavior tests.
pub struct MockRoomLifecycle {
    room: Arc<Room>,
    players: Mutex<Vec<RoomMember>>,
    monitors: Mutex<Vec<RoomMember>>,
    sent_commands: Mutex<Vec<ServerCommand>>,
    sent_messages: Mutex<Vec<Message>>,
    updates: Mutex<Vec<PartialRoomData>>,
    room_events: Mutex<Vec<RoomEvent>>,
    runtime_events: Mutex<Vec<MpEvent>>,
    persisted_rounds: Mutex<Vec<PersistenceEvent>>,
    /// Direct per-member sends (`User::try_send` equivalent) captured for tests.
    outbox: Arc<Mutex<Vec<ServerCommand>>>,
    plugin_events: AtomicUsize,
    plugin_events_after: AtomicUsize,
    playtime_leaves: AtomicUsize,
    custom_events: AtomicUsize,
    removed: AtomicBool,
    playing_timeout_offset_secs: u64,
}

impl MockRoomLifecycle {
    pub(crate) fn new(
        room: Arc<Room>,
        players: Vec<RoomMember>,
        monitors: Vec<RoomMember>,
        playing_timeout_offset_secs: u64,
        outbox: Arc<Mutex<Vec<ServerCommand>>>,
    ) -> Self {
        Self {
            room,
            players: Mutex::new(players),
            monitors: Mutex::new(monitors),
            sent_commands: Mutex::new(Vec::new()),
            sent_messages: Mutex::new(Vec::new()),
            updates: Mutex::new(Vec::new()),
            room_events: Mutex::new(Vec::new()),
            runtime_events: Mutex::new(Vec::new()),
            persisted_rounds: Mutex::new(Vec::new()),
            outbox,
            plugin_events: AtomicUsize::new(0),
            plugin_events_after: AtomicUsize::new(0),
            playtime_leaves: AtomicUsize::new(0),
            custom_events: AtomicUsize::new(0),
            removed: AtomicBool::new(false),
            playing_timeout_offset_secs,
        }
    }

    pub fn sent_commands(&self) -> Vec<ServerCommand> {
        self.sent_commands
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    pub fn sent_messages(&self) -> Vec<Message> {
        self.sent_messages
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    pub fn state_updates(&self) -> Vec<PartialRoomData> {
        self.updates
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    pub fn room_events(&self) -> Vec<RoomEvent> {
        self.room_events
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    pub fn runtime_events(&self) -> Vec<MpEvent> {
        self.runtime_events
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    pub fn persisted_rounds(&self) -> Vec<PersistenceEvent> {
        self.persisted_rounds
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    /// Direct per-member sends captured from `RoomMember::try_send`.
    pub fn member_commands(&self) -> Vec<ServerCommand> {
        self.outbox.lock().expect("member outbox poisoned").clone()
    }

    pub fn plugin_event_count(&self) -> usize {
        self.plugin_events.load(Ordering::SeqCst) + self.plugin_events_after.load(Ordering::SeqCst)
    }

    pub fn playtime_leaves(&self) -> usize {
        self.playtime_leaves.load(Ordering::SeqCst)
    }

    pub fn custom_event_count(&self) -> usize {
        self.custom_events.load(Ordering::SeqCst)
    }

    pub fn room_removed(&self) -> bool {
        self.removed.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RoomLifecycle for MockRoomLifecycle {
    fn room(&self) -> &Arc<Room> {
        &self.room
    }

    fn playing_timeout_offset_secs(&self) -> u64 {
        self.playing_timeout_offset_secs
    }

    fn record_playtime_room_leave(&self, _user_id: i32) {
        self.playtime_leaves.fetch_add(1, Ordering::SeqCst);
    }

    fn publish_custom_event(&self, _event: MpEvent) {
        self.custom_events.fetch_add(1, Ordering::SeqCst);
    }

    fn room_command_seq(&self) -> u64 {
        0
    }

    fn dispatch_plugin_event_after(&self, _task_name: String, _event: PluginEvent) {
        self.plugin_events_after.fetch_add(1, Ordering::SeqCst);
    }

    async fn enqueue_round_completed(&self, event: PersistenceEvent) -> bool {
        self.persisted_rounds
            .lock()
            .expect("mock lifecycle poisoned")
            .push(event);
        true
    }

    async fn origin_binding(&self, _user_id: i32) -> Option<(u64, Option<Uuid>)> {
        None
    }

    async fn lookup_user_name(&self, user_id: i32) -> Option<String> {
        self.players
            .lock()
            .expect("mock lifecycle poisoned")
            .iter()
            .chain(
                self.monitors
                    .lock()
                    .expect("mock lifecycle poisoned")
                    .iter(),
            )
            .find(|member| member.id == user_id)
            .map(|member| member.name.clone())
    }

    async fn broadcast(&self, cmd: ServerCommand) {
        self.sent_commands
            .lock()
            .expect("mock lifecycle poisoned")
            .push(cmd);
    }

    async fn send_msg(&self, msg: Message) {
        self.sent_messages
            .lock()
            .expect("mock lifecycle poisoned")
            .push(msg);
    }

    async fn publish_update(&self, data: PartialRoomData) {
        self.updates
            .lock()
            .expect("mock lifecycle poisoned")
            .push(data);
    }

    async fn dispatch_plugin_event(&self, _event: PluginEvent) {
        self.plugin_events.fetch_add(1, Ordering::SeqCst);
    }

    fn publish_runtime_event(&self, event: MpEvent) -> usize {
        let mut events = self.runtime_events.lock().expect("mock lifecycle poisoned");
        events.push(event);
        events.len()
    }

    async fn publish_room_event(&self, event: RoomEvent) {
        self.room_events
            .lock()
            .expect("mock lifecycle poisoned")
            .push(event);
    }

    async fn users(&self) -> Vec<RoomMember> {
        self.players
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    async fn monitors(&self) -> Vec<RoomMember> {
        self.monitors
            .lock()
            .expect("mock lifecycle poisoned")
            .clone()
    }

    async fn on_user_leave(&self, member: &RoomMember) -> bool {
        // Mirror Room::on_user_leave: remove only the identity's own role
        // list, and keep the room alive while either identity list is
        // non-empty (DEC-03). The handler still applies persistent_empty.
        if member.monitor {
            self.monitors
                .lock()
                .expect("mock lifecycle poisoned")
                .retain(|monitor| monitor.id != member.id);
        } else {
            self.players
                .lock()
                .expect("mock lifecycle poisoned")
                .retain(|player| player.id != member.id);
        }
        let players_empty = self
            .players
            .lock()
            .expect("mock lifecycle poisoned")
            .is_empty();
        let monitors_empty = self
            .monitors
            .lock()
            .expect("mock lifecycle poisoned")
            .is_empty();
        players_empty && monitors_empty
    }

    async fn remove_room(&self, _room_id: &RoomId) {
        self.removed.store(true, Ordering::SeqCst);
    }
}

/// Test-facing command surface for the real room command handler.
pub enum TestRoomCommand {
    SetReady {
        user_id: i32,
    },
    CancelReady {
        user_id: i32,
    },
    EnterReadyPhase,
    StartRoom,
    CancelStart,
    HostStart {
        user_id: i32,
    },
    SetTournament {
        tournament: bool,
    },
    SendChat {
        user: i32,
        content: String,
    },
    KickUser {
        target_id: i32,
    },
    RemoveUser {
        user_id: i32,
    },
    SetHost {
        target_id: Option<i32>,
    },
    SetChart {
        chart_id: i32,
        chart_name: String,
    },
    SetChartDuration {
        duration: Option<f64>,
        expected_chart_id: Option<i32>,
    },
    RegisterProgress {
        user_id: i32,
    },
    SubmitResult {
        user_id: i32,
        round_id: Option<Uuid>,
    },
    AbortRound {
        user_id: i32,
        round_id: Option<Uuid>,
    },
    CheckAllReady,
}

/// Owns the authoritative actor state, the mock lifecycle, and the round store.
pub struct RoomHarness {
    pub actor: RoomActorState,
    lifecycle: MockRoomLifecycle,
    round_store: Arc<TestRoundStore>,
}

impl RoomHarness {
    pub fn new(room_id: &str, players: &[(i32, &str)], monitors: &[(i32, &str)]) -> Self {
        let round_store = Arc::new(TestRoundStore::default());
        let room_id_value: RoomId = room_id
            .to_string()
            .try_into()
            .expect("test room id must be valid");
        let user_outbox: Arc<Mutex<Vec<ServerCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let room = Arc::new(Room::new_empty(
            room_id_value,
            None,
            Weak::new(),
            100,
            Some(Arc::clone(&round_store) as Arc<dyn RoundStoreBackend>),
            100,
            100,
        ));
        let player_members: Vec<RoomMember> = players
            .iter()
            .map(|(id, name)| {
                RoomMember::fake_with_outbox(*id, *name, false, Arc::clone(&user_outbox))
            })
            .collect();
        let monitor_members: Vec<RoomMember> = monitors
            .iter()
            .map(|(id, name)| {
                RoomMember::fake_with_outbox(*id, *name, true, Arc::clone(&user_outbox))
            })
            .collect();
        let actor = RoomActorState::new(
            room.id.to_string(),
            room.uuid.to_string(),
            RoomState {
                control: RoomControlSnapshot {
                    host_id: players.first().map(|entry| entry.0),
                    locked: false,
                    cycle: false,
                    hidden: false,
                    persistent_empty: false,
                    system_host: false,
                    phira_api_endpoint: None,
                    admin_start_pending: false,
                    max_users: 100,
                    generation: 0,
                    tournament: false,
                },
                lifecycle: InternalRoomState::SelectChart,
                members: RoomMembers {
                    users: players.iter().map(|entry| entry.0).collect(),
                    monitors: monitors.iter().map(|entry| entry.0).collect(),
                },
                chart: None,
                chart_name: None,
                round: RoundInfo {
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
        let lifecycle = MockRoomLifecycle::new(
            Arc::clone(&room),
            player_members,
            monitor_members,
            0,
            user_outbox,
        );
        Self {
            actor,
            lifecycle,
            round_store,
        }
    }

    pub fn lifecycle(&self) -> &MockRoomLifecycle {
        &self.lifecycle
    }

    pub fn round_store(&self) -> &TestRoundStore {
        &self.round_store
    }

    pub fn set_host(&mut self, host: Option<i32>) {
        self.actor.state.control.host_id = host;
        self.actor.state.control.system_host = host.is_none();
    }

    pub fn set_chart(&mut self, chart_id: i32, chart_name: &str) {
        self.actor.state.chart = Some(chart_id);
        self.actor.state.chart_name = Some(chart_name.to_string());
    }

    pub fn set_tournament(&mut self, tournament: bool) {
        self.actor.state.control.tournament = tournament;
    }

    pub fn set_lifecycle(&mut self, lifecycle: InternalRoomState) {
        self.actor.state.lifecycle = lifecycle;
    }

    pub fn add_player(&mut self, id: i32, name: &str) {
        self.actor.state.members.users.push(id);
        self.lifecycle
            .players
            .lock()
            .expect("mock lifecycle poisoned")
            .push(RoomMember::fake_with_outbox(
                id,
                name,
                false,
                Arc::clone(&self.lifecycle.outbox),
            ));
    }

    pub fn add_monitor(&mut self, id: i32, name: &str) {
        self.actor.state.members.monitors.push(id);
        self.lifecycle
            .monitors
            .lock()
            .expect("mock lifecycle poisoned")
            .push(RoomMember::fake_with_outbox(
                id,
                name,
                true,
                Arc::clone(&self.lifecycle.outbox),
            ));
    }

    /// Drive the real `AddUser` handler with a live `User` connection. Used to
    /// cover the DEC-05 first-player host promotion without booting a full
    /// server/session handshake.
    pub async fn execute_add_user(
        &mut self,
        user: Arc<User>,
        monitor: bool,
    ) -> super::RoomCommandResult {
        let deadline = Instant::now() + Duration::from_secs(30);
        let cmd = RoomActorCommand::AddUser {
            room_id: self.actor.room_id.clone(),
            user_id: user.id,
            user_name: user.name.clone(),
            connection: Some(user),
            monitor,
            deadline,
            origin: None,
            reply: reply_sender(),
        };
        let ctx = RoomCommandContext::new(&self.lifecycle, &mut self.actor);
        RoomCommandHandler::execute_with_actor(ctx, &cmd).await
    }

    pub fn is_playing(&self) -> bool {
        matches!(
            &self.actor.state.lifecycle,
            InternalRoomState::Playing { .. }
        )
    }

    pub fn started(&self) -> Option<Vec<i32>> {
        match &self.actor.state.lifecycle {
            InternalRoomState::WaitForReady { started, .. } => {
                let mut ids: Vec<i32> = started.iter().copied().collect();
                ids.sort_unstable();
                Some(ids)
            }
            _ => None,
        }
    }

    pub async fn execute(&mut self, command: TestRoomCommand) -> super::RoomCommandResult {
        let deadline = Instant::now() + Duration::from_secs(30);
        let origin = None;
        let room_id = self.actor.room_id.clone();
        let host_id = self.actor.state.control.host_id.unwrap_or(1);
        let cmd = match command {
            TestRoomCommand::SetReady { user_id } => RoomActorCommand::SetReady {
                room_id,
                user_id,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::CancelReady { user_id } => RoomActorCommand::CancelReady {
                room_id,
                user_id,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::EnterReadyPhase => RoomActorCommand::EnterReadyPhase {
                room_id,
                reply: reply_sender(),
            },
            TestRoomCommand::StartRoom => RoomActorCommand::StartRoom {
                room_id,
                reply: reply_sender(),
            },
            TestRoomCommand::CancelStart => RoomActorCommand::CancelStart {
                room_id,
                reply: reply_sender(),
            },
            TestRoomCommand::HostStart { user_id } => RoomActorCommand::HostStart {
                room_id,
                user_id,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::SetTournament { tournament } => RoomActorCommand::SetTournament {
                room_id,
                tournament,
                reply: reply_sender(),
            },
            TestRoomCommand::SendChat { user, content } => RoomActorCommand::SendChat {
                user,
                content,
                reply: reply_sender(),
            },
            TestRoomCommand::KickUser { target_id } => RoomActorCommand::KickUser {
                room_id,
                target_id,
                reply: reply_sender(),
            },
            TestRoomCommand::RemoveUser { user_id } => RoomActorCommand::RemoveUser {
                room_id,
                user_id,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::SetHost { target_id } => RoomActorCommand::SetHost {
                room_id,
                target_id,
                reply: reply_sender(),
            },
            TestRoomCommand::SetChart {
                chart_id,
                chart_name,
            } => RoomActorCommand::SetChart {
                room_id,
                chart_id,
                chart_name,
                actor_user_id: host_id,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::SetChartDuration {
                duration,
                expected_chart_id,
            } => RoomActorCommand::SetChartDuration {
                room_id,
                duration,
                expected_chart_id,
                reply: reply_sender(),
            },
            TestRoomCommand::RegisterProgress { user_id } => RoomActorCommand::RegisterProgress {
                room_id,
                user_id,
                reply: reply_sender(),
            },
            TestRoomCommand::SubmitResult { user_id, round_id } => RoomActorCommand::SubmitResult {
                room_id,
                user_id,
                round_id,
                record_id: 0,
                score: 1_000_000,
                accuracy: 1.0,
                perfect: 1,
                good: 0,
                bad: 0,
                miss: 0,
                max_combo: 1,
                full_combo: true,
                std: 0.0,
                std_score: 0.0,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::AbortRound { user_id, round_id } => RoomActorCommand::AbortRound {
                room_id,
                user_id,
                round_id,
                deadline,
                origin,
                reply: reply_sender(),
            },
            TestRoomCommand::CheckAllReady => {
                let (reply, _rx) = oneshot::channel();
                RoomActorCommand::CheckAllReady {
                    room_id,
                    deadline,
                    reply,
                }
            }
        };
        let ctx = RoomCommandContext::new(&self.lifecycle, &mut self.actor);
        RoomCommandHandler::execute_with_actor(ctx, &cmd).await
    }

    /// Drive the same periodic progress push used by the mailbox lifecycle tick.
    pub async fn tick_progress(&mut self, now_ms: i64) {
        super::handler::tick_progress_notices(&self.lifecycle, &mut self.actor.state, now_ms)
            .await;
    }

    /// Drive the same force-start entry point used by the ready countdown.
    pub async fn force_start(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        force_start_playing(&self.lifecycle, &mut self.actor.state, deadline).await;
    }
}

fn reply_sender() -> oneshot::Sender<super::RoomCommandResult> {
    let (reply, _rx) = oneshot::channel();
    reply
}
