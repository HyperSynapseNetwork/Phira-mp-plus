//! User disconnection and kick methods.

use phira_mp_common::ServerCommand;
use serde_json::Value;
use std::sync::Arc;
use tracing::{info, warn};

use super::state::PlusServerState;

impl PlusServerState {
    /// If the banned user is currently online, deliver the localized reason before
    /// closing the session. Returning `true` means an active session was found.
    ///
    /// A ban must be immediate and must also cover dangling users and monitor
    /// aliases (game monitors register under `-user_id`). The registry is
    /// mutated under the registration gate so a concurrent reconnect cannot
    /// resurrect the user; the slow room/stream teardown happens after the gate
    /// is released.
    pub async fn disconnect_banned_user(&self, user_id: i32, reason: &str) -> bool {
        let registration_guard = self.user_registration_gate.lock().await;
        // Enumerate under the gate so a concurrent reconnect cannot slip a new
        // session into the snapshot between enumeration and registry removal.
        let sessions: Vec<_> = {
            let guard = self.sessions.read().await;
            guard
                .iter()
                .filter(|(_, session)| {
                    session.user.id == user_id
                        || (user_id > 0
                            && session.user.id == -user_id
                            && !matches!(
                                session.category,
                                crate::session::SessionCategory::RoomMonitor
                            ))
                })
                .map(|(session_id, session)| (*session_id, Arc::clone(session)))
                .collect()
        };
        let had_sessions = !sessions.is_empty();

        let user = {
            let mut users = self.users.write().await;
            let user = users.remove(&user_id);
            // Only positive ids own the negated game-monitor alias.
            if user_id > 0 {
                users.remove(&-user_id);
            }
            user
        };
        let monitor_key = if user_id > 0 { -user_id } else { user_id };
        self.game_monitors.write().await.remove(&monitor_key);
        if let Some(user) = user.as_ref() {
            // Cancel any pending dangle grace: the ban supersedes it.
            *user.dangle_mark.lock().await = None;
            user.clear_session().await;
        }
        drop(registration_guard);

        // The user is already out of the registry, so a reconnect is rejected by
        // the ban list; kick the room membership outside the gate.
        if let Some(user) = user.as_ref() {
            let room = {
                let guard = user.room.read().await;
                guard.as_ref().map(Arc::clone)
            };
            if let Some(room) = room {
                let _ = self
                    .room_commands
                    .remove_user(self, &room.id.to_string(), user.id, None, None)
                    .await;
            }
        }

        // Notify the player session before closing; monitors/console just close.
        if let Some((_, session)) = sessions.iter().find(|(_, session)| session.user.id == user_id) {
            let language = session.user.lang.0.to_string();
            let message = crate::session_auth::ban_rejection_message(&language, reason);
            let _ = session
                .stream
                .send_and_flush(ServerCommand::Message(phira_mp_common::Message::Chat {
                    user: 0,
                    content: message,
                }))
                .await;
        }
        for (session_id, session) in sessions {
            session.stream.close();
            let _ = self.lost_con_tx.try_send(session_id);
        }
        if user_id > 0 {
            self.note_user_offline().await;
        }
        user.is_some() || had_sessions
    }

    /// Disconnect every live session whose peer IP canonicalizes to `ip`.
    /// Used by IP bans so an already-connected client is kicked immediately.
    /// The user entry is left intact: an IP ban only blocks that address, and
    /// the normal lost-connection/dangle path handles the offline transition.
    pub async fn disconnect_ip_banned(&self, ip: std::net::IpAddr, reason: &str) -> usize {
        let canonical = crate::server::proxy_protocol::canonicalize_ip(ip);
        let targets: Vec<_> = {
            let guard = self.sessions.read().await;
            guard
                .iter()
                .filter(|(_, session)| {
                    session
                        .ip
                        .parse::<std::net::IpAddr>()
                        .map(crate::server::proxy_protocol::canonicalize_ip)
                        .ok()
                        == Some(canonical)
                })
                .map(|(session_id, session)| (*session_id, Arc::clone(session)))
                .collect()
        };
        for (_, session) in &targets {
            let language = session.user.lang.0.to_string();
            let message = crate::session_auth::ban_rejection_message(&language, reason);
            let _ = session
                .stream
                .send_and_flush(ServerCommand::Message(phira_mp_common::Message::Chat {
                    user: 0,
                    content: message,
                }))
                .await;
        }
        for (session_id, session) in &targets {
            session.stream.close();
            let _ = self.lost_con_tx.try_send(*session_id);
        }
        targets.len()
    }
}

/// 从房间踢出用户。
pub(crate) async fn run_admin_kick_user(
    state: &PlusServerState,
    target_id: i32,
    reason: &str,
) -> Result<Value, String> {
    // Serialize against authentication/reconnect finalization so the old
    // transport cannot race with a replacement and reinsert stale presence.
    let registration_guard = state.user_registration_gate.lock().await;
    let user = state
        .users
        .read()
        .await
        .get(&target_id)
        .map(Arc::clone)
        .ok_or("user not found")?;

    // Clone the room handle and drop the read guard before any await: holding
    // `user.room` read across `remove_user().await` can deadlock against the
    // room actor's write-lock paths.
    let room = {
        let guard = user.room.read().await;
        guard.as_ref().map(Arc::clone)
    };
    if let Some(room) = room {
        // All membership changes, including administrative kicks, go through
        // the room actor. This keeps actor membership and connection
        // references from diverging and lets the actor own LeaveRoom events.
        state
            .room_commands
            .remove_user(state, &room.id.to_string(), target_id, None, None)
            .await
            .map_err(|error| format!("kick room removal failed: {error}"))?;
        if !user.monitor.load(std::sync::atomic::Ordering::Relaxed) {
            state
                .dispatch_plugin_event(crate::plugin::PluginEvent::RoomLeave {
                    user_id: target_id,
                    room_id: room.id.to_string(),
                })
                .await;
        }
    }

    let target_session = {
        let mut sessions = state.sessions.write().await;
        let session_id = sessions
            .iter()
            .find(|(_, session)| session.user.id == target_id)
            .map(|(id, _)| *id);
        session_id.and_then(|id| sessions.remove(&id))
    };
    // Capture the session id BEFORE clearing the user's session ref below, so
    // the kick's offline/disconnect events can strictly target this session
    // (P0-E: strict session generation).
    let disconnected_session_id = target_session
        .as_ref()
        .map(|s| s.id.to_string())
        .unwrap_or_default();

    // Make the eventual transport-lost notification stale before closing.
    user.clear_session().await;
    let mut users = state.users.write().await;
    if users
        .get(&target_id)
        .is_some_and(|current| Arc::ptr_eq(current, &user))
    {
        users.remove(&target_id);
    }
    drop(users);
    drop(registration_guard);

    if target_id >= 0 {
        state.note_user_offline().await;
    }

    if let Some(session) = target_session {
        let mut args = fluent::FluentArgs::new();
        args.set("reason", reason);
        let content = crate::l10n::translate_system(&session.user.lang, "kicked-by-admin", &args);
        let message = ServerCommand::Message(phira_mp_common::Message::Chat { user: 0, content });
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            session.stream.send_and_flush(message),
        )
        .await;
        session.stream.close();
    }

    info!(user = target_id, reason = %reason, "kicked from server by admin");
    state
        .publish_user_disconnected(target_id, user.name.clone())
        .await;
    if let Err(e) = state
        .persistence_worker
        .enqueue(
            crate::persistence::message::PersistenceEvent::UserDisconnect {
                user_id: target_id,
                user_name: user.name.clone(),
                server_instance_id: crate::server_instance::current().to_string(),
                session_id: disconnected_session_id.clone(),
                occurred_at: crate::db::now_ms(),
            },
        )
        .await
    {
        warn!(user = target_id, kind = %e.kind(), "UserDisconnect enqueue failed during kick");
    }
    if let Err(e) = state
        .persistence_worker
        .enqueue(crate::persistence::message::PersistenceEvent::UserOffline {
            user_id: target_id,
            server_instance_id: crate::server_instance::current().to_string(),
            session_id: disconnected_session_id.clone(),
            occurred_at: crate::db::now_ms(),
        })
        .await
    {
        warn!(user = target_id, kind = %e.kind(), "UserOffline enqueue failed during kick");
    }

    Ok(serde_json::json!({"ok": true, "reason": reason}))
}

impl PlusServerState {
    /// 每次玩家从 `users` 表移除后调用：若已无真实玩家（id>0），
    /// 刷新 `last_all_offline_at`。自动更新据此判定空闲时长（min_idle_minutes）。
    pub async fn note_user_offline(&self) {
        let has_players = self.users.read().await.values().any(|u| u.id > 0);
        if !has_players {
            *self.last_all_offline_at.lock().await = std::time::Instant::now();
        }
    }
}
