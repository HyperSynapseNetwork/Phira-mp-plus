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

use phira_mp_common::{Message, ServerCommand};
use phira_mp_plus_server::room::InternalRoomState;
use phira_mp_plus_server::room_actor::test_harness::{RoomHarness, TestRoomCommand};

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
