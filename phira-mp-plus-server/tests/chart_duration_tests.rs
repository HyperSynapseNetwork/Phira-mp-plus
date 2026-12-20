//! Chart duration state-machine behavior tests.
//!
//! These drive the real room command handler through `RoomHarness`:
//! - selecting a new chart clears the previous duration and ignores stale probes;
//! - a failed probe marks the duration unavailable (long timeout fallback);
//! - the plausibility gate rejects tiny/absurd probe values, while internal
//!   callers (benchmark injecting a huge duration) keep working;
//! - progress notices report pending/unavailable at most once and resume when
//!   a plausible duration arrives.

use phira_mp_common::{Message, ServerCommand};
use phira_mp_plus_server::room::InternalRoomState;
use phira_mp_plus_server::room_actor::actor::ChartDurationState;
use phira_mp_plus_server::room_actor::test_harness::{RoomHarness, TestRoomCommand};
use phira_mp_plus_server::room_actor::RoomSnapshot;

const CHART_ID: i32 = 7;
const NEXT_CHART_ID: i32 = 8;

fn chat_contents(harness: &RoomHarness) -> Vec<String> {
    harness
        .lifecycle()
        .member_commands()
        .into_iter()
        .filter_map(|command| match command {
            ServerCommand::Message(Message::Chat { user: 0, content }) => Some(content),
            _ => None,
        })
        .collect()
}

fn count_containing(contents: &[String], needle: &str) -> usize {
    contents
        .iter()
        .filter(|content| content.contains(needle))
        .count()
}

async fn select_chart(harness: &mut RoomHarness, chart_id: i32) {
    let result = harness
        .execute(TestRoomCommand::SetChart {
            chart_id,
            chart_name: format!("chart-{chart_id}"),
        })
        .await;
    assert!(
        result.is_ok(),
        "SetChart failed: {:?}",
        result.error_message()
    );
    assert_eq!(harness.actor.state.chart, Some(chart_id));
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Pending,
        "selecting a chart must start from Pending"
    );
    assert!(
        harness.actor.state.chart_duration.is_none(),
        "selecting a chart must not keep the previous chart duration"
    );
}

async fn set_duration(
    harness: &mut RoomHarness,
    duration: Option<f64>,
    expected_chart_id: Option<i32>,
) {
    let result = harness
        .execute(TestRoomCommand::SetChartDuration {
            duration,
            expected_chart_id,
        })
        .await;
    assert!(
        result.is_ok(),
        "SetChartDuration failed: {:?}",
        result.error_message()
    );
}

/// Two-player room with a selected chart, moved into Playing (chart duration
/// still Pending — no probe result has arrived yet).
async fn playing_room(room_id: &str) -> RoomHarness {
    let mut harness = RoomHarness::new(room_id, &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));
    select_chart(&mut harness, CHART_ID).await;
    let phase = harness.execute(TestRoomCommand::EnterReadyPhase).await;
    assert!(
        phase.is_ok(),
        "EnterReadyPhase failed: {:?}",
        phase.error_message()
    );
    let ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 2 })
        .await;
    assert!(
        ready.is_ok(),
        "SetReady failed: {:?}",
        ready.error_message()
    );
    assert!(harness.is_playing(), "two ready players must enter Playing");
    harness
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[tokio::test]
async fn new_chart_resets_duration_and_stale_probe_is_ignored() {
    let mut harness = RoomHarness::new("t-duration-reset", &[(1, "p1")], &[]);
    harness.set_host(Some(1));

    select_chart(&mut harness, CHART_ID).await;
    set_duration(&mut harness, Some(120.0), Some(CHART_ID)).await;
    assert_eq!(harness.actor.state.chart_duration, Some(120.0));
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Ready
    );

    // Switching charts must drop the old value immediately.
    select_chart(&mut harness, NEXT_CHART_ID).await;

    // A late probe for the previous chart must not resurrect the old duration.
    set_duration(&mut harness, Some(99.0), Some(CHART_ID)).await;
    assert_eq!(
        harness.actor.state.chart_duration, None,
        "a stale probe for chart {CHART_ID} must be ignored"
    );
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Pending
    );

    // The probe for the newly selected chart is accepted.
    set_duration(&mut harness, Some(200.0), Some(NEXT_CHART_ID)).await;
    assert_eq!(harness.actor.state.chart_duration, Some(200.0));
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Ready
    );
}

#[tokio::test]
async fn implausible_probe_is_rejected_but_internal_duration_is_allowed() {
    let mut harness = RoomHarness::new("t-duration-gate", &[(1, "p1")], &[]);
    harness.set_host(Some(1));
    select_chart(&mut harness, CHART_ID).await;

    for bad in [0.5, 0.0, -10.0, 1.0e9, f64::NAN] {
        set_duration(&mut harness, Some(bad), Some(CHART_ID)).await;
        assert_eq!(
            harness.actor.state.chart_duration_state,
            ChartDurationState::Unavailable,
            "probe duration {bad} must be rejected"
        );
        assert_eq!(harness.actor.state.chart_duration, None);
    }

    // Benchmark/internal callers carry no expected_chart_id and inject a huge
    // duration so the room does not auto-finish; the probe gate must not reject
    // that internal value.
    set_duration(&mut harness, Some(9_000_000.0), None).await;
    assert_eq!(harness.actor.state.chart_duration, Some(9_000_000.0));
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Ready
    );
}

#[tokio::test]
async fn failed_probe_marks_unavailable_without_dropping_state_machine() {
    let mut harness = RoomHarness::new("t-duration-fail", &[(1, "p1")], &[]);
    harness.set_host(Some(1));
    select_chart(&mut harness, CHART_ID).await;

    set_duration(&mut harness, Some(180.0), Some(CHART_ID)).await;
    assert_eq!(harness.actor.state.chart_duration, Some(180.0));

    set_duration(&mut harness, None, Some(CHART_ID)).await;
    assert_eq!(harness.actor.state.chart_duration, None);
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Unavailable
    );

    // A stale failure for an old chart must not overwrite the current state.
    set_duration(&mut harness, Some(240.0), Some(CHART_ID)).await;
    select_chart(&mut harness, NEXT_CHART_ID).await;
    set_duration(&mut harness, None, Some(CHART_ID)).await;
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Pending,
        "stale failure must not mark the new chart unavailable"
    );
}

#[tokio::test]
async fn progress_reports_pending_once_then_resumes_when_ready() {
    let mut harness = playing_room("t-progress-pending").await;

    // Late join registers: one pending notice immediately; the next 1s tick
    // must not send an immediate duplicate, and periodic ticks stay silent
    // while the duration is still pending.
    let register = harness
        .execute(TestRoomCommand::RegisterProgress { user_id: 2 })
        .await;
    assert!(
        register.is_ok(),
        "RegisterProgress failed: {:?}",
        register.error_message()
    );
    let base = now_ms();
    let after_register = chat_contents(&harness);
    assert_eq!(
        count_containing(
            &after_register,
            "[Progress] Chart duration is still loading",
        ),
        1,
        "registering during Pending must send one pending notice"
    );

    harness.tick_progress(base + 1_000).await;
    assert_eq!(
        count_containing(
            &chat_contents(&harness),
            "[Progress] Chart duration is still loading",
        ),
        1,
        "a tick 1s after registration must not duplicate the pending notice"
    );
    harness.tick_progress(base + 31_000).await;
    assert_eq!(
        count_containing(
            &chat_contents(&harness),
            "[Progress] Chart duration is still loading",
        ),
        1,
        "pending must be reported at most once"
    );

    // A plausible probe result switches to Ready and immediately pushes progress.
    set_duration(&mut harness, Some(120.0), Some(CHART_ID)).await;
    assert_eq!(
        count_containing(&chat_contents(&harness), "[Progress] ["),
        1,
        "Ready must push progress to the waiting subscriber immediately"
    );

    harness.tick_progress(base + 62_000).await;
    assert_eq!(
        count_containing(&chat_contents(&harness), "[Progress] ["),
        2,
        "subsequent 30s ticks resume normal progress updates"
    );
}

#[tokio::test]
async fn progress_reports_unavailable_once_then_resumes_when_ready() {
    let mut harness = playing_room("t-progress-unavail").await;
    harness
        .execute(TestRoomCommand::RegisterProgress { user_id: 2 })
        .await;
    let base = now_ms();
    assert_eq!(
        count_containing(
            &chat_contents(&harness),
            "[Progress] Chart duration is still loading",
        ),
        1
    );

    // Probe failure transitions Pending -> Unavailable: notify once.
    set_duration(&mut harness, None, Some(CHART_ID)).await;
    assert_eq!(
        count_containing(
            &chat_contents(&harness),
            "[Progress] Chart duration unavailable",
        ),
        1,
        "a failed probe must notify the waiting subscriber once"
    );
    assert_eq!(
        count_containing(&chat_contents(&harness), "you can still play"),
        1,
        "unavailable wording must say the game is still playable"
    );
    harness.tick_progress(base + 31_000).await;
    assert_eq!(
        count_containing(
            &chat_contents(&harness),
            "[Progress] Chart duration unavailable",
        ),
        1,
        "unavailable must not repeat on every 30s tick"
    );

    // Recovery to Ready: progress resumes immediately and on later ticks.
    set_duration(&mut harness, Some(200.0), Some(CHART_ID)).await;
    assert_eq!(
        count_containing(&chat_contents(&harness), "[Progress] ["),
        1,
        "a later Ready state must resume progress updates"
    );
    harness.tick_progress(base + 62_000).await;
    assert_eq!(
        count_containing(&chat_contents(&harness), "[Progress] ["),
        2
    );
}

#[tokio::test]
async fn round_end_clears_duration_and_progress_notice_state() {
    let mut harness = playing_room("t-progress-round-end").await;
    harness
        .execute(TestRoomCommand::RegisterProgress { user_id: 2 })
        .await;
    set_duration(&mut harness, Some(120.0), Some(CHART_ID)).await;
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Ready
    );

    let submit = harness
        .execute(TestRoomCommand::SubmitResult {
            user_id: 1,
            round_id: None,
        })
        .await;
    assert!(
        submit.is_ok(),
        "SubmitResult failed: {:?}",
        submit.error_message()
    );
    let submit = harness
        .execute(TestRoomCommand::SubmitResult {
            user_id: 2,
            round_id: None,
        })
        .await;
    assert!(
        submit.is_ok(),
        "SubmitResult failed: {:?}",
        submit.error_message()
    );

    assert!(
        !matches!(
            &harness.actor.state.lifecycle,
            InternalRoomState::Playing { .. }
        ),
        "both results must finish the round"
    );
    assert_eq!(harness.actor.state.chart_duration, None);
    assert_eq!(
        harness.actor.state.chart_duration_state,
        ChartDurationState::Pending,
        "round end resets duration state for the next chart selection"
    );
    assert!(harness.actor.state.progress_subscribers.is_empty());
    assert!(harness.actor.state.progress_notice_state.is_empty());
}

#[tokio::test]
async fn runtime_duration_is_not_persisted_in_room_snapshot() {
    let mut harness = playing_room("t-snap-duration").await;
    set_duration(&mut harness, Some(200.0), Some(CHART_ID)).await;
    let snapshot = RoomSnapshot::from_actor_state(&harness.actor);
    assert_eq!(snapshot.chart_duration_state.as_str(), "ready");
    assert_eq!(snapshot.chart_duration_secs, Some(200.0));

    let encoded = serde_json::to_string(&snapshot).expect("snapshot serializes");
    assert!(
        !encoded.contains("chart_duration"),
        "runtime chart duration must never enter the persisted snapshot payload: {encoded}"
    );
    let round_trip: RoomSnapshot = serde_json::from_str(&encoded).expect("snapshot round-trips");
    assert_eq!(
        round_trip.chart_duration_state,
        ChartDurationState::Pending,
        "persisted/restored snapshots start without runtime duration"
    );
    assert_eq!(round_trip.chart_duration_secs, None);
}
