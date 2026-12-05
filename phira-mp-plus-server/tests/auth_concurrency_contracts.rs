//! Structural regression contracts for the authentication critical path.
//!
//! These guards protect concurrency invariants that are hard to reproduce
//! deterministically without a live client/TCP harness:
//!
//! 1. `rollback_failed_auth` must finish restoring the previous binding and
//!    flushing `Authenticate(Err)` **before** it marks the session failed and
//!    wakes `accept`. Waking early lets `accept` close the stream in the middle
//!    of the rollback.
//! 2. The auth snapshot path must clone the room handle and drop the
//!    `user.room` read guard before awaiting `bind_and_snapshot`, otherwise it
//!    can deadlock against `CloseRoom` / `KickUser` write-lock paths.
//! 3. Registration removal (auth rollback / admin kick) is authorized by the
//!    acceptance generation captured under `user_registration_gate`, never by
//!    an unlocked `users` snapshot. A newer accepted session — even before it
//!    reaches `set_session` — must survive the older attempt's rollback.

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

/// Minimal two-phase model of the registration map used by the auth path:
/// acceptance bumps a monotonic admission generation under
/// `user_registration_gate`, while the winning session is published later by
/// `set_session`. This mirrors the B/C interleaving without constructing a full
/// `PlusServerState` (which needs PostgreSQL and a live transport).
#[derive(Default)]
struct AdmissionModel {
    latest_admission: u64,
    bound_session: Option<u32>,
}

impl AdmissionModel {
    fn accept(&mut self) -> u64 {
        self.latest_admission += 1;
        self.latest_admission
    }

    fn bind(&mut self, session: u32) {
        self.bound_session = Some(session);
    }

    fn clear_if_own(&mut self, session: u32) {
        if self.bound_session == Some(session) {
            self.bound_session = None;
        }
    }

    fn rollback_may_remove_registration(&self, captured: u64, session: u32) -> bool {
        use phira_mp_plus_server::session::{rollback_may_remove_registration, AuthBindingState};
        let binding = match self.bound_session {
            Some(bound) if bound == session => AuthBindingState::OwnSession,
            Some(_) => AuthBindingState::NewerSession,
            None => AuthBindingState::Unbound,
        };
        rollback_may_remove_registration(captured, self.latest_admission, binding)
    }
}

#[test]
fn failed_rollback_keeps_newer_accepted_but_unbound_session() {
    let mut model = AdmissionModel::default();
    // B is admitted and inserted into `server.users`.
    let b_generation = model.accept();
    // C is accepted (and gets the same User entry) before B reaches
    // `set_session`; no binding exists yet.
    let c_generation = model.accept();
    assert!(c_generation > b_generation);

    assert!(
        !model.rollback_may_remove_registration(b_generation, 1),
        "B's rollback must not delete the registration C was accepted against"
    );

    // C publishes its binding afterwards; the registration is still C's.
    model.bind(2);
    assert!(!model.rollback_may_remove_registration(b_generation, 1));
    assert!(model.rollback_may_remove_registration(c_generation, 2));
}

#[test]
fn failed_rollback_without_contention_removes_own_registration() {
    let mut model = AdmissionModel::default();
    let b_generation = model.accept();

    // B fails before set_session: it is the newest admission and no session is
    // bound, so its own registration must be removed.
    assert!(model.rollback_may_remove_registration(b_generation, 1));

    // B fails after set_session: rollback clears its own binding first, then
    // the same predicate still authorizes cleanup.
    model.bind(1);
    model.clear_if_own(1);
    assert!(model.rollback_may_remove_registration(b_generation, 1));
}

#[test]
fn rollback_registration_predicate_distinguishes_binding_states() {
    use phira_mp_plus_server::session::{rollback_may_remove_registration, AuthBindingState};

    // Same newest admission: a failed own binding or no binding may be removed.
    assert!(rollback_may_remove_registration(
        7,
        7,
        AuthBindingState::OwnSession
    ));
    assert!(rollback_may_remove_registration(
        7,
        7,
        AuthBindingState::Unbound
    ));
    // A different live binding is never removed, even at the same generation.
    assert!(!rollback_may_remove_registration(
        7,
        7,
        AuthBindingState::NewerSession
    ));
    // Any newer accepted auth (even unbound) owns the registration.
    assert!(!rollback_may_remove_registration(
        7,
        8,
        AuthBindingState::Unbound
    ));
    assert!(!rollback_may_remove_registration(
        7,
        8,
        AuthBindingState::OwnSession
    ));
}

#[test]
fn admin_kick_rechecks_binding_generation_after_room_removal() {
    use phira_mp_plus_server::server::disconnect::admin_kick_may_remove_registration;

    // Phase 1 captured generation 3; no reconnect bound during phase 2.
    assert!(admin_kick_may_remove_registration(true, 3, 3));
    // A reconnect bound during the room-actor await (generation 4): its
    // registration must survive, only the captured old session is kicked.
    assert!(!admin_kick_may_remove_registration(true, 3, 4));
    // The registry entry itself was replaced by a post-kick login.
    assert!(!admin_kick_may_remove_registration(false, 3, 3));
}
