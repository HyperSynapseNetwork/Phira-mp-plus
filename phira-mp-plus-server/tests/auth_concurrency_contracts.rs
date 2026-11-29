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
