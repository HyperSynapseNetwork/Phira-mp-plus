//! Room state-machine behavior tests.
//!
//! These tests drive the real `RoomCommandHandler::execute_with_actor` (and
//! the ready-countdown force-start entry point) through
//! `room_actor::test_harness::RoomHarness`. The harness supplies an in-memory
//! `RoomLifecycle` and round store, so the P0 state transitions below are
//! exercised without PostgreSQL, WAL, plugin host, or network sessions.
//!
//! Selected coverage:
//! - 0 players + monitor cannot open a round (empty `.all()` must not start).
//! - Monitor Ready is a silent no-op; a player Ready can start a normal room.
//! - Tournament rooms never auto-start from the ready set; an explicit admin
//!   start does, and kicking the host releases control to the system host -1.
//! - A failed durable `open_round` reverts to WaitForReady and remains
//!   retryable; the force-start path ends immediately when every player was
//!   aborted.
//! - Rejected SetHost/KickUser leave authoritative membership/host untouched
//!   (the observable "no dirty state" invariant the Uncertain delivery path
//!   relies on; Uncertain itself is decided by the mailbox in `session_room`).

use phira_mp_common::{Message, RoomId, ServerCommand};
use phira_mp_plus_server::benchmark::sandbox::BenchmarkSandbox;
use phira_mp_plus_server::l10n::Language;
use phira_mp_plus_server::room::{InternalRoomState, Room};
use phira_mp_plus_server::room_actor::test_harness::{RoomHarness, TestRoomCommand};
use phira_mp_plus_server::server::config::PlusConfig;
use phira_mp_plus_server::session::User;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

fn wait_for_ready(started: &[i32], admin_started: bool) -> InternalRoomState {
    InternalRoomState::WaitForReady {
        started: started.iter().copied().collect(),
        admin_started,
    }
}

fn ready_message(messages: &[Message], user_id: i32) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::Ready { user } if *user == user_id))
}

fn has_start_playing(messages: &[Message]) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::StartPlaying))
}

fn has_game_end(messages: &[Message]) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::GameEnd))
}

fn has_new_host(messages: &[Message], user_id: i32) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::NewHost { user } if *user == user_id))
}

fn has_chat(messages: &[Message], user_id: i32, content: &str) -> bool {
    messages.iter().any(|message| {
        matches!(message, Message::Chat { user, content: body } if *user == user_id && body == content)
    })
}

#[tokio::test]
async fn zero_players_with_monitor_never_enters_playing() {
    let mut harness = RoomHarness::new("t-zero-players", &[], &[(10, "monitor")]);
    harness.set_chart(7, "chart-7");

    let started = harness.execute(TestRoomCommand::StartRoom).await;
    assert!(
        started.is_ok(),
        "admin start should enqueue the ready phase, got {:?}",
        started.error_message()
    );
    assert!(matches!(
        &harness.actor.state.lifecycle,
        InternalRoomState::WaitForReady {
            admin_started: true,
            ..
        }
    ));
    assert!(
        !harness.is_playing(),
        "0 players must never transition to Playing (empty `.all()` would otherwise pass)"
    );
    assert_eq!(harness.started(), Some(Vec::new()));

    // A monitor Ready must not count as a player Ready or trigger a start.
    let monitor_ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 10 })
        .await;
    assert!(monitor_ready.is_ok());
    assert_eq!(harness.started(), Some(Vec::new()));
    assert!(!harness.is_playing());
    assert!(
        !ready_message(&harness.lifecycle().sent_messages(), 10),
        "monitor Ready must be a silent no-op, not a Ready broadcast"
    );

    let monitor_cancel = harness
        .execute(TestRoomCommand::CancelReady { user_id: 10 })
        .await;
    assert!(monitor_cancel.is_ok());
    assert_eq!(harness.started(), Some(Vec::new()));
    assert!(!harness.is_playing());
}

#[tokio::test]
async fn monitor_ready_is_noop_and_player_ready_starts_normal_room() {
    let mut harness = RoomHarness::new("t-monitor-ready", &[(1, "player")], &[(10, "monitor")]);
    harness.set_host(None);
    harness.set_chart(3, "chart-3");

    let phase = harness.execute(TestRoomCommand::EnterReadyPhase).await;
    assert!(phase.is_ok());
    assert_eq!(harness.started(), Some(Vec::new()));

    let monitor_ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 10 })
        .await;
    assert!(monitor_ready.is_ok());
    assert_eq!(
        harness.started(),
        Some(Vec::new()),
        "monitor Ready must not enter the ready set"
    );
    assert!(!harness.is_playing());
    assert!(!ready_message(&harness.lifecycle().sent_messages(), 10));

    let checked = harness.execute(TestRoomCommand::CheckAllReady).await;
    assert!(checked.is_ok());
    assert!(
        !harness.is_playing(),
        "monitor Ready alone must never satisfy the all-ready gate"
    );

    let player_ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 1 })
        .await;
    assert!(
        player_ready.is_ok(),
        "normal room should start on the only player's Ready, got {:?}",
        player_ready.error_message()
    );
    assert!(
        harness.is_playing(),
        "1 ready player in a normal room must transition to Playing"
    );
    assert!(
        has_start_playing(&harness.lifecycle().sent_messages()),
        "start must broadcast StartPlaying"
    );
}

#[tokio::test]
async fn tournament_ready_set_waits_for_explicit_admin_start() {
    let mut harness = RoomHarness::new("t-tour-ready", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));
    harness.set_chart(11, "tournament-chart");
    harness.set_tournament(true);

    let phase = harness.execute(TestRoomCommand::EnterReadyPhase).await;
    assert!(phase.is_ok());
    assert_eq!(
        harness.started(),
        Some(vec![1]),
        "the host is auto-ready when entering the ready phase"
    );

    let second_ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 2 })
        .await;
    assert!(second_ready.is_ok());
    assert_eq!(harness.started(), Some(vec![1, 2]));
    assert!(
        !harness.is_playing(),
        "tournament rooms must not auto-start from a full ready set"
    );

    let checked = harness.execute(TestRoomCommand::CheckAllReady).await;
    assert!(checked.is_ok());
    assert!(
        !harness.is_playing(),
        "check_all_ready must also respect the tournament no-auto-start rule"
    );

    let canceled = harness.execute(TestRoomCommand::CancelStart).await;
    assert!(canceled.is_ok());
    assert!(matches!(
        &harness.actor.state.lifecycle,
        InternalRoomState::SelectChart
    ));

    let admin_start = harness.execute(TestRoomCommand::StartRoom).await;
    assert!(
        admin_start.is_ok(),
        "explicit admin start should open the tournament round, got {:?}",
        admin_start.error_message()
    );
    assert!(
        harness.is_playing(),
        "explicit admin start must override the tournament ready-set gate"
    );
}

#[tokio::test]
async fn kicking_tournament_host_releases_control_to_system_host() {
    let mut harness = RoomHarness::new("t-tour-kick", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));
    harness.set_chart(12, "chart-12");
    harness.set_tournament(true);

    let kicked = harness
        .execute(TestRoomCommand::KickUser { target_id: 1 })
        .await;
    assert!(
        kicked.is_ok(),
        "kicking the tournament host should succeed, got {:?}",
        kicked.error_message()
    );
    assert_eq!(
        harness.actor.state.control.host_id, None,
        "tournament rooms must not promote the next member automatically"
    );
    assert!(
        harness.actor.state.control.system_host,
        "host control must fall back to the system host (-1)"
    );
    assert_eq!(harness.actor.state.members.users, vec![2]);
    assert!(!harness.lifecycle().room_removed());
    assert!(has_new_host(&harness.lifecycle().sent_messages(), -1));
}

#[tokio::test]
async fn failed_round_open_reverts_to_wait_for_ready_and_can_retry() {
    let mut harness = RoomHarness::new("t-round-retry", &[(1, "player")], &[]);
    harness.set_host(None);
    harness.set_chart(21, "chart-21");
    harness.set_lifecycle(wait_for_ready(&[], false));
    harness.round_store().set_fail_open(true);

    let failed = harness
        .execute(TestRoomCommand::SetReady { user_id: 1 })
        .await;
    assert_eq!(
        failed.error_message().as_deref(),
        Some("round start failed"),
        "SetReady must report the failed durable admission"
    );
    assert!(
        matches!(
            &harness.actor.state.lifecycle,
            InternalRoomState::WaitForReady {
                admin_started: false,
                ..
            }
        ),
        "failed open_round must revert to a retryable WaitForReady"
    );
    assert_eq!(
        harness.started(),
        Some(Vec::new()),
        "failed open_round must clear the server-side ready set"
    );
    assert_eq!(harness.actor.state.round.round_id, None);
    assert!(
        !harness.actor.state.control.admin_start_pending,
        "a failed open_round must clear admin_start_pending so the next start is not bricked"
    );
    assert_eq!(harness.actor.state.ready_countdown_started_at, None);
    assert_eq!(harness.round_store().open_count(), 1);
    assert!(
        harness
            .lifecycle()
            .member_commands()
            .iter()
            .any(|command| matches!(
                command,
                ServerCommand::Message(Message::CancelReady { user: 1 })
            )),
        "already-ready clients must be told to cancel Ready after the revert"
    );

    harness.round_store().set_fail_open(false);
    let retried = harness
        .execute(TestRoomCommand::SetReady { user_id: 1 })
        .await;
    assert!(
        retried.is_ok(),
        "the room must be able to start again after open_round recovers, got {:?}",
        retried.error_message()
    );
    assert!(harness.is_playing());
    assert_eq!(harness.round_store().open_count(), 2);
}

#[tokio::test]
async fn force_start_with_all_players_unready_ends_round_immediately() {
    let mut harness = RoomHarness::new("t-force-abort", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(None);
    harness.set_chart(31, "chart-31");
    harness.set_lifecycle(wait_for_ready(&[], false));

    harness.force_start().await;

    assert!(
        !harness.is_playing(),
        "an all-aborted force start must not leave the room stuck in Playing"
    );
    assert!(matches!(
        &harness.actor.state.lifecycle,
        InternalRoomState::SelectChart
    ));
    assert_eq!(harness.actor.state.round.round_id, None);
    assert_eq!(harness.round_store().open_count(), 1);
    assert_eq!(
        harness.lifecycle().persisted_rounds().len(),
        1,
        "the immediately-ended round must still be settled"
    );
    assert!(
        harness
            .lifecycle()
            .room_events()
            .iter()
            .any(|event| matches!(event, phira_mp_common::RoomEvent::StartRound { .. })),
        "the completed round must be published to monitors"
    );
    assert!(has_game_end(&harness.lifecycle().sent_messages()));
}

#[tokio::test]
async fn countdown_force_start_refuses_zero_players() {
    let mut harness = RoomHarness::new("t-zero-force", &[], &[(10, "monitor")]);
    harness.set_lifecycle(wait_for_ready(&[], false));
    harness.actor.state.ready_countdown_started_at = Some(0);

    harness.force_start().await;

    assert!(
        matches!(
            &harness.actor.state.lifecycle,
            InternalRoomState::WaitForReady { .. }
        ),
        "a monitor-only room must stay in WaitForReady after the countdown"
    );
    assert!(!harness.is_playing());
    assert_eq!(harness.round_store().open_count(), 0);
    assert!(!has_start_playing(&harness.lifecycle().sent_messages()));
}

#[tokio::test]
async fn chat_is_serialized_through_the_room_actor() {
    let mut harness = RoomHarness::new("t-chat", &[(1, "p1")], &[(10, "monitor")]);

    let sent = harness
        .execute(TestRoomCommand::SendChat {
            user: 0,
            content: "hello room".to_string(),
        })
        .await;
    assert!(sent.is_ok(), "system chat should be accepted");
    assert!(
        has_chat(&harness.lifecycle().sent_messages(), 0, "hello room"),
        "chat must be broadcast through the actor lifecycle"
    );

    // A non-member sender is rejected before anything is broadcast.
    let rejected = harness
        .execute(TestRoomCommand::SendChat {
            user: 99,
            content: "nope".to_string(),
        })
        .await;
    assert_eq!(
        rejected.error_message().as_deref(),
        Some("user not in room")
    );
    assert!(!has_chat(&harness.lifecycle().sent_messages(), 99, "nope"));

    // Chat must not mutate authoritative membership or lifecycle.
    assert_eq!(harness.actor.state.members.users, vec![1]);
    assert_eq!(harness.actor.state.members.monitors, vec![10]);
    assert!(matches!(
        &harness.actor.state.lifecycle,
        InternalRoomState::SelectChart
    ));
}

#[tokio::test]
async fn rejected_set_host_and_kick_leave_state_unchanged() {
    let mut harness = RoomHarness::new("t-rejected", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));
    harness.set_chart(41, "chart-41");

    let bad_host = harness
        .execute(TestRoomCommand::SetHost {
            target_id: Some(99),
        })
        .await;
    assert_eq!(
        bad_host.error_message().as_deref(),
        Some("target is not a room member")
    );
    assert_eq!(harness.actor.state.control.host_id, Some(1));
    assert!(!harness.actor.state.control.system_host);

    let bad_kick = harness
        .execute(TestRoomCommand::KickUser { target_id: 99 })
        .await;
    assert_eq!(
        bad_kick.error_message().as_deref(),
        Some("user not in room")
    );
    assert_eq!(harness.actor.state.members.users, vec![1, 2]);
    assert_eq!(harness.actor.state.control.host_id, Some(1));
    assert!(!harness.lifecycle().room_removed());

    // A rejected command must not poison the next valid command.
    let good_host = harness
        .execute(TestRoomCommand::SetHost { target_id: Some(2) })
        .await;
    assert!(good_host.is_ok());
    assert_eq!(harness.actor.state.control.host_id, Some(2));
    assert!(!harness.actor.state.control.system_host);
}

#[tokio::test]
async fn last_player_leave_keeps_room_alive_while_monitor_online() {
    let mut harness = RoomHarness::new("t-monitor-keepalive", &[(1, "p1")], &[(10, "monitor")]);
    harness.set_host(Some(1));

    let kicked = harness
        .execute(TestRoomCommand::KickUser { target_id: 1 })
        .await;
    assert!(
        kicked.is_ok(),
        "kicking the last player must succeed, got {:?}",
        kicked.error_message()
    );
    assert!(
        !harness.lifecycle().room_removed(),
        "DEC-03: an online monitor must keep the room alive after the last player leaves"
    );
    assert_eq!(harness.actor.state.members.users, Vec::<i32>::new());
    assert_eq!(
        harness.actor.state.members.monitors,
        vec![10],
        "the monitor identity must remain in the room"
    );
    assert_eq!(
        harness.actor.state.control.host_id, None,
        "DEC-05: an offline player must not stay host"
    );
    assert!(
        harness.actor.state.control.system_host,
        "host control must fall back to the system host (-1)"
    );

    // The now-empty room is dropped when its last monitor leaves.
    let monitor_left = harness
        .execute(TestRoomCommand::RemoveUser { user_id: 10 })
        .await;
    assert!(
        monitor_left.is_ok(),
        "monitor leave should succeed, got {:?}",
        monitor_left.error_message()
    );
    assert!(
        harness.lifecycle().room_removed(),
        "DEC-03: a monitor leaving an already-empty room must trigger cleanup"
    );
}

#[tokio::test]
async fn monitor_leave_does_not_accrue_playtime_or_delete_players() {
    let mut harness = RoomHarness::new("t-monitor-playtime", &[(1, "p1")], &[(10, "monitor")]);
    harness.set_host(Some(1));

    let monitor_left = harness
        .execute(TestRoomCommand::RemoveUser { user_id: 10 })
        .await;
    assert!(monitor_left.is_ok());
    assert!(
        !harness.lifecycle().room_removed(),
        "the player is still in the room"
    );
    assert_eq!(
        harness.lifecycle().playtime_leaves(),
        0,
        "DEC-04: monitor leave must not accrue playtime"
    );
    assert_eq!(harness.actor.state.members.users, vec![1]);
    assert_eq!(harness.actor.state.members.monitors, Vec::<i32>::new());
    assert_eq!(harness.actor.state.control.host_id, Some(1));

    let player_left = harness
        .execute(TestRoomCommand::RemoveUser { user_id: 1 })
        .await;
    assert!(player_left.is_ok());
    assert!(
        harness.lifecycle().room_removed(),
        "the room drops once both identities are gone"
    );
    assert_eq!(
        harness.lifecycle().playtime_leaves(),
        1,
        "a player leave still accrues playtime"
    );
}

#[tokio::test]
async fn player_and_game_monitor_with_same_account_id_coexist() {
    // GameMonitor connections use the negative id (-n); the ordinary player
    // keeps n. Kicking one identity must not remove the other.
    let mut harness = RoomHarness::new("t-game-monitor-id", &[(1, "p1")], &[(-1, "gm")]);
    harness.set_host(Some(1));

    let monitor_kicked = harness
        .execute(TestRoomCommand::KickUser { target_id: -1 })
        .await;
    assert!(
        monitor_kicked.is_ok(),
        "kicking the GameMonitor should succeed, got {:?}",
        monitor_kicked.error_message()
    );
    assert_eq!(
        harness.actor.state.members.users,
        vec![1],
        "the ordinary player must survive the monitor kick"
    );
    assert_eq!(harness.actor.state.members.monitors, Vec::<i32>::new());
    assert_eq!(harness.actor.state.control.host_id, Some(1));
    assert!(!harness.lifecycle().room_removed());

    let player_kicked = harness
        .execute(TestRoomCommand::KickUser { target_id: 1 })
        .await;
    assert!(player_kicked.is_ok());
    assert!(
        harness.lifecycle().room_removed(),
        "the room is empty and must be dropped"
    );
}

#[tokio::test]
async fn monitor_cannot_be_promoted_to_host() {
    let mut harness = RoomHarness::new("t-monitor-host", &[(1, "p1")], &[(10, "monitor")]);
    harness.set_host(Some(1));

    let rejected = harness
        .execute(TestRoomCommand::SetHost {
            target_id: Some(10),
        })
        .await;
    assert_eq!(
        rejected.error_message().as_deref(),
        Some("target is not a room member"),
        "DEC-05: only ordinary online players may hold host"
    );
    assert_eq!(harness.actor.state.control.host_id, Some(1));
    assert!(!harness.actor.state.control.system_host);
}

#[tokio::test]
async fn first_player_joining_empty_room_becomes_host() {
    let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
        .expect("benchmark sandbox for room identity test");
    let state = Arc::clone(sandbox.state());
    let player = Arc::new(User::new(
        1,
        "first-player".to_string(),
        Language::default(),
        Arc::clone(&state),
        None,
    ));
    let mut harness = RoomHarness::new("t-first-host", &[], &[]);
    assert_eq!(harness.actor.state.control.host_id, None);
    // Simulate a restored persistent empty room / server-created empty room:
    // hostless with the system host (-1) active.
    harness.actor.state.control.system_host = true;

    // A monitor joining the hostless empty room must not take host.
    let monitor = Arc::new(User::new(
        -1,
        "game-monitor".to_string(),
        Language::default(),
        Arc::clone(&state),
        None,
    ));
    let monitor_added = harness.execute_add_user(Arc::clone(&monitor), true).await;
    assert!(monitor_added.is_ok());
    assert_eq!(
        harness.actor.state.control.host_id, None,
        "DEC-05: a monitor must never become host"
    );

    let added = harness.execute_add_user(Arc::clone(&player), false).await;
    assert!(
        added.is_ok(),
        "AddUser should accept the first player, got {:?}",
        added.error_message()
    );
    assert_eq!(
        harness.actor.state.control.host_id,
        Some(1),
        "DEC-05: the first ordinary player in a hostless room becomes host"
    );
    assert!(!harness.actor.state.control.system_host);
    assert_eq!(harness.actor.state.members.monitors, vec![-1]);
}

#[tokio::test]
async fn real_room_on_user_leave_keeps_monitor_only_rooms_alive_until_monitor_leaves() {
    let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
        .expect("benchmark sandbox for room identity test");
    let state = Arc::clone(sandbox.state());
    let room_id: RoomId = "t-real-room-leave"
        .to_string()
        .try_into()
        .expect("valid room id");
    let room = Room::new_empty(room_id, None, Weak::new(), 100, None, 16, 16);
    let player = Arc::new(User::new(
        1,
        "p1".to_string(),
        Language::default(),
        Arc::clone(&state),
        None,
    ));
    let monitor = Arc::new(User::new(
        -1,
        "gm".to_string(),
        Language::default(),
        state,
        None,
    ));
    monitor.monitor.store(true, Ordering::SeqCst);

    assert!(room.add_user(Arc::downgrade(&player), false).await);
    assert!(room.add_user(Arc::downgrade(&monitor), true).await);
    assert!(
        !room.on_user_leave(&player).await,
        "DEC-03: the room survives the last player while a monitor is online"
    );
    assert!(
        room.on_user_leave(&monitor).await,
        "DEC-03: the monitor leaving the now-empty room triggers cleanup"
    );

    let monitor_only_id: RoomId = "t-real-monitor"
        .to_string()
        .try_into()
        .expect("valid room id");
    let monitor_only = Room::new_empty(monitor_only_id, None, Weak::new(), 100, None, 16, 16);
    let solo_monitor = Arc::new(User::new(
        -2,
        "gm2".to_string(),
        Language::default(),
        Arc::clone(sandbox.state()),
        None,
    ));
    solo_monitor.monitor.store(true, Ordering::SeqCst);
    assert!(
        monitor_only
            .add_user(Arc::downgrade(&solo_monitor), true)
            .await
    );
    assert!(
        monitor_only.on_user_leave(&solo_monitor).await,
        "a monitor-only room is dropped when its last monitor leaves"
    );
}

#[tokio::test]
async fn host_transfers_to_remaining_online_player_on_leave() {
    let mut harness = RoomHarness::new("t-host-transfer", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));

    let left = harness
        .execute(TestRoomCommand::RemoveUser { user_id: 1 })
        .await;
    assert!(
        left.is_ok(),
        "host leave should succeed, got {:?}",
        left.error_message()
    );
    assert_eq!(
        harness.actor.state.control.host_id,
        Some(2),
        "DEC-05: host transfers to the remaining online player"
    );
    assert!(!harness.actor.state.control.system_host);
    assert!(!harness.lifecycle().room_removed());
    assert!(
        harness
            .lifecycle()
            .member_commands()
            .iter()
            .any(|command| matches!(command, ServerCommand::ChangeHost(true))),
        "the new host must receive ChangeHost(true)"
    );
}

/// ARC-06: a late command must carry the round incarnation it was produced
/// for. After A ends and B starts, delivering A's SubmitResult/AbortRound
/// must be rejected without touching B's results/aborted/round_id.
#[tokio::test]
async fn stale_round_commands_do_not_mutate_the_next_round() {
    let mut harness = RoomHarness::new("t-round-incarnation", &[(1, "player")], &[]);
    harness.set_host(None);
    harness.set_chart(41, "chart-41");

    // Round A: normal ready-driven start.
    assert!(harness
        .execute(TestRoomCommand::EnterReadyPhase)
        .await
        .is_ok());
    let started_a = harness
        .execute(TestRoomCommand::SetReady { user_id: 1 })
        .await;
    assert!(
        started_a.is_ok(),
        "round A should start, got {:?}",
        started_a.error_message()
    );
    assert!(harness.is_playing());
    let round_a = harness
        .actor
        .state
        .round
        .round_id
        .expect("round A must have an incarnation id");

    // Finish A with the matched incarnation; the only player submitting ends it.
    let submitted_a = harness
        .execute(TestRoomCommand::SubmitResult {
            user_id: 1,
            round_id: Some(round_a),
        })
        .await;
    assert!(
        submitted_a.is_ok(),
        "matched result for round A must commit, got {:?}",
        submitted_a.error_message()
    );
    assert!(
        !harness.is_playing(),
        "A must end after its only player submits"
    );
    assert_eq!(harness.actor.state.round.round_id, None);

    // Round B starts.
    assert!(harness
        .execute(TestRoomCommand::EnterReadyPhase)
        .await
        .is_ok());
    let started_b = harness
        .execute(TestRoomCommand::SetReady { user_id: 1 })
        .await;
    assert!(
        started_b.is_ok(),
        "round B should start, got {:?}",
        started_b.error_message()
    );
    let round_b = harness
        .actor
        .state
        .round
        .round_id
        .expect("round B must have an incarnation id");
    assert_ne!(round_a, round_b, "each round must get a fresh incarnation");

    // A's late result: explicit stale-round error, B untouched.
    let stale_result = harness
        .execute(TestRoomCommand::SubmitResult {
            user_id: 1,
            round_id: Some(round_a),
        })
        .await;
    assert!(!stale_result.is_ok(), "A's result must not commit into B");
    assert!(
        stale_result
            .error_message()
            .unwrap_or_default()
            .contains("stale round"),
        "error must identify the stale round, got {:?}",
        stale_result.error_message()
    );

    // A's late abort: explicit stale-round error, B untouched.
    let stale_abort = harness
        .execute(TestRoomCommand::AbortRound {
            user_id: 1,
            round_id: Some(round_a),
        })
        .await;
    assert!(!stale_abort.is_ok(), "A's abort must not commit into B");
    assert!(
        stale_abort
            .error_message()
            .unwrap_or_default()
            .contains("stale round"),
        "error must identify the stale round, got {:?}",
        stale_abort.error_message()
    );

    assert_eq!(
        harness.actor.state.round.round_id,
        Some(round_b),
        "B's incarnation must survive the stale commands"
    );
    assert!(harness.is_playing(), "stale commands must not end round B");
    match &harness.actor.state.lifecycle {
        InternalRoomState::Playing { results, aborted } => {
            assert!(results.is_empty(), "B's results must stay empty");
            assert!(aborted.is_empty(), "B's aborted set must stay empty");
        }
        other => panic!("expected round B to remain Playing, got {other:?}"),
    }
}
