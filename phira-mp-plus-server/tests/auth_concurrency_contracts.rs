//! Structural regression contracts for the authentication critical path.
//!
//! These guards protect two concurrency invariants that are hard to reproduce
//! deterministically without a live client/TCP harness:
//!
//! 1. `rollback_failed_auth` must finish restoring the previous binding and
//!    flushing `Authenticate(Err)` **before** it marks the session failed and
//!    wakes `accept`. Waking early lets `accept` close the stream in the middle
//!    of the rollback.
//! 2. The auth snapshot path must clone the room handle and drop the
//!    `user.room` read guard before awaiting `bind_and_snapshot`, otherwise it
//!    can deadlock against `CloseRoom` / `KickUser` write-lock paths.

use std::path::PathBuf;

fn session_source() -> String {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(manifest.join("src/session.rs"))
        .expect("src/session.rs should be readable")
}

fn rollback_body(source: &str) -> &str {
    let start = source
        .find("async fn rollback_failed_auth(")
        .expect("rollback_failed_auth must exist");
    let rest = &source[start..];
    let end = rest
        .find("/// A stable handle to the Session")
        .expect("rollback_failed_auth must be followed by CommandOrigin");
    &rest[..end]
}

#[test]
fn rollback_marks_failed_only_after_rejection_flush() {
    let source = session_source();
    let body = rollback_body(&source);

    let store = body
        .find("activation_state.store(2")
        .expect("rollback must mark the session failed exactly once");
    let rejection = body
        .find("send_auth_rejection(")
        .expect("rollback must send an auth rejection");

    assert!(
        store > rejection,
        "activation_state=2 must be written after send_auth_rejection; \
         waking accept earlier closes the stream mid-rollback"
    );
    assert_eq!(
        body.matches("activation_state.store(2").count(),
        1,
        "rollback must have a single failure-activation point"
    );
}

#[test]
fn auth_snapshot_does_not_hold_room_read_guard_across_await() {
    let source = session_source();

    // Pre-fix shape: the read guard borrowed from a temporary lives across the
    // `bind_and_snapshot().await` call.
    assert!(
        !source.contains("user.room.read().await.as_ref()"),
        "auth path must clone the room handle and drop the read guard before \
         bind_and_snapshot().await"
    );
    assert!(
        source.contains("guard.as_ref().map(Arc::clone)"),
        "auth path must clone the room Arc out of the read guard"
    );
}

#[test]
fn reconnect_takes_dangle_mark_and_rearms_on_failure() {
    let source = session_source();

    // Pre-fix shape: reconnect cleared the mark with `= None`, so a failed
    // handoff left the user online with no grace timer.
    assert!(
        !source.contains("*existing.dangle_mark.lock().await = None"),
        "reconnect must take the pending dangle mark instead of clearing it"
    );
    assert!(
        source.contains("previous_was_dangling"),
        "reconnect must remember whether the old session was dangling"
    );

    let body = rollback_body(&source);
    assert!(
        body.contains("previous_was_dangling") && body.contains("rearm_dangle_grace("),
        "failed reconnect rollback must re-arm the old dangle grace"
    );
}

#[test]
fn accept_timeout_restores_previous_binding_or_removes_new_user() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(manifest.join("src/server/accept.rs"))
        .expect("src/server/accept.rs should be readable");

    assert!(
        source.contains(".previous_binding"),
        "accept timeout must restore the previous binding"
    );
    assert!(
        source.contains(".newly_created"),
        "accept timeout must remove a newly created user"
    );
    assert!(
        source.contains("replace_binding_if_matches"),
        "accept timeout must use the atomic binding restore helper"
    );
}

#[test]
fn room_monitor_cannot_join_a_room() {
    use phira_mp_common::{ClientCommand, RoomId};
    use phira_mp_plus_server::session::SessionCategory;
    use phira_mp_plus_server::session_permissions::is_command_permitted;

    let room_id = RoomId::try_from("1".to_string()).expect("valid room id");
    // RoomMonitor is global-list/event only; single-room spectator goes
    // through GameMonitor.
    assert!(!is_command_permitted(
        SessionCategory::RoomMonitor,
        &ClientCommand::JoinRoom {
            id: room_id.clone(),
            monitor: true,
        }
    ));
    assert!(!is_command_permitted(
        SessionCategory::RoomMonitor,
        &ClientCommand::JoinRoom {
            id: room_id.clone(),
            monitor: false,
        }
    ));
    // GameMonitor may join only as a read-only monitor.
    assert!(is_command_permitted(
        SessionCategory::GameMonitor,
        &ClientCommand::JoinRoom {
            id: room_id.clone(),
            monitor: true,
        }
    ));
    assert!(!is_command_permitted(
        SessionCategory::GameMonitor,
        &ClientCommand::JoinRoom {
            id: room_id,
            monitor: false,
        }
    ));
}
