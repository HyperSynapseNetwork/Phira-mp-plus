use crate::l10n::Language;
use crate::server::PlusServerState;
use crate::session::Session;
use anyhow::{anyhow, Result};
use fluent::FluentArgs;
use phira_mp_common::{ServerCommand, UserInfo};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tokio::time;
use tracing::{debug, warn};
use uuid::Uuid;

/// The current transport binding for a [`User`]: the generation counter and the
/// weak session ref live in ONE lock so a reader can never observe a session
/// and a generation from different binds (torn read). Bumped on every bind
/// and on clear; in-flight `CommandOrigin`s captured against an older generation
/// are immediately stale.
#[derive(Default)]
pub(crate) struct SessionBinding {
    /// Monotonic generation counter. Bumped on every bind and on clear.
    pub generation: u64,
    /// Weak ref to the currently bound Session.
    pub session: Option<Weak<Session>>,
}

pub struct User {
    pub id: i32,
    pub name: String,
    pub lang: Language,

    pub server: Arc<PlusServerState>,
    pub auth_token: RwLock<Option<String>>,
    /// Atomically-bound current transport. Generation + weak ref share one lock
    /// so no reader can observe a torn (old session, new generation) pair.
    pub(crate) binding: RwLock<SessionBinding>,
    pub room: RwLock<Option<Arc<super::room::Room>>>,

    pub monitor: AtomicBool,
    pub game_time: AtomicU32,

    pub dangle_mark: Mutex<Option<Arc<()>>>,
    pub admin_cli_pending: Mutex<Option<String>>,
    /// 用户确认加入进行中游戏的房间 ID（第一次请求时设置，第二次直接加入）。
    pub join_pending_game: RwLock<Option<String>>,
    /// In-progress JoinRoom reservation token. Prevents two concurrent joins
    /// from committing while `room` is still None. Cleared by RAII on every
    /// exit path; never held across an await.
    pub joining_room: std::sync::Mutex<Option<u64>>,
    /// Per-user command rate limiter. Kept on the User (not the Session) so a
    /// reconnect cannot reset the limits.
    pub cmd_limiter: crate::rate_limiter::CommandRateLimiter,
    /// Touches/Judges frame + point budget (also survives reconnects).
    pub telemetry_limiter: crate::rate_limiter::TelemetryRateLimiter,
    /// Monotonic admission generation, bumped under `user_registration_gate`
    /// every time an authentication for this User is accepted — before the new
    /// Session necessarily reaches `set_session`. A failed auth may remove the
    /// `server.users` registration only while this still equals the generation
    /// it captured at acceptance: any newer accepted auth (even one that has
    /// not bound yet) wins, so B's rollback can never delete C's registration.
    auth_accepted_generation: AtomicU64,
}

impl User {
    pub fn new(
        id: i32,
        name: String,
        lang: Language,
        server: Arc<PlusServerState>,
        auth_token: Option<String>,
    ) -> Self {
        Self {
            id,
            name,
            lang,

            server,
            auth_token: RwLock::new(auth_token),
            binding: RwLock::default(),
            room: RwLock::default(),

            monitor: AtomicBool::default(),
            game_time: AtomicU32::default(),

            dangle_mark: Mutex::default(),
            admin_cli_pending: Mutex::default(),
            join_pending_game: RwLock::default(),
            joining_room: std::sync::Mutex::default(),
            cmd_limiter: crate::rate_limiter::CommandRateLimiter::new(),
            telemetry_limiter: crate::rate_limiter::TelemetryRateLimiter::new(),
            auth_accepted_generation: AtomicU64::new(0),
        }
    }

    /// Current connection session id, if the session reference is still alive.
    /// Returns an empty string when the session has already been dropped —
    /// callers treat that as "match any session for this instance" (fallback).
    pub async fn current_session_id(&self) -> String {
        self.binding
            .read()
            .await
            .session
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .map(|s| s.id.to_string())
            .unwrap_or_default()
    }

    pub fn to_info(&self) -> UserInfo {
        UserInfo {
            id: self.id,
            name: self.name.clone(),
            monitor: self.monitor.load(Ordering::Relaxed),
        }
    }

    /// Send a localized system message (Message::Chat { user: 0 }) to this user.
    /// Translates `key` with `args` into the user's language.
    pub async fn send_system_msg(&self, key: &str, args: &FluentArgs<'_>) {
        let body = crate::l10n::translate_system(&self.lang, key, args);
        let content = crate::message_display::system_message(&self.lang, &body);
        self.try_send(
            ServerCommand::Message(phira_mp_common::Message::Chat { user: 0, content }),
            // 系统消息非状态事件，cutover 不适用。
            None,
        )
        .await;
    }

    /// Send a localized system message with no args.
    pub async fn send_system_msg_simple(&self, key: &str) {
        let args = FluentArgs::new();
        self.send_system_msg(key, &args).await;
    }

    /// Send a localized admin direct message to this user.
    pub async fn send_admin_message(&self, message: &str) {
        let content = crate::message_display::admin_message_content(&self.lang, message);
        self.try_send(
            ServerCommand::Message(phira_mp_common::Message::Chat { user: 0, content }),
            // 管理员消息非状态事件，cutover 不适用。
            None,
        )
        .await;
    }

    /// Atomically bind `session` as the current transport. Bumps the generation
    /// in the same critical section and returns the generation assigned to this
    /// Session (the caller stores it on the Session as its bound generation).
    pub async fn set_session(&self, session: Weak<Session>) -> u64 {
        let mut binding = self.binding.write().await;
        binding.generation += 1;
        binding.session = Some(session);
        *self.dangle_mark.lock().await = None;
        binding.generation
    }

    /// Bind `session` only while this `User` is still the entry registered in
    /// `server.users`.
    ///
    /// Authentication acceptance (`AuthAcceptedState`) and registration
    /// teardown (admin kick / ban) are serialized by
    /// `user_registration_gate`, but `set_session` historically ran outside
    /// it. A kick/ban that removed the registration could therefore be
    /// followed by an already-accepted reconnect binding itself to the
    /// now-unregistered `User` — a ghost that never appears in `server.users`.
    /// Taking the gate here closes that window: once a kick/ban removes the
    /// entry, the in-flight auth fails to bind and rolls back cleanly.
    ///
    /// Returns `None` without touching the binding when the registration is
    /// gone or now belongs to a different `User` object (a post-kick login).
    pub async fn set_session_if_registered(&self, session: Weak<Session>) -> Option<u64> {
        let _registration_guard = self.server.user_registration_gate.lock().await;
        let registered = {
            let users = self.server.users.read().await;
            users
                .get(&self.id)
                .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), self as *const User))
        };
        if !registered {
            return None;
        }
        Some(self.set_session(session).await)
    }

    /// Atomically clear the current transport (shutdown/kick). Bumps generation
    /// so any in-flight origin captured against the previous binding dies.
    pub async fn clear_session(&self) {
        let mut binding = self.binding.write().await;
        binding.generation += 1;
        binding.session = None;
        *self.dangle_mark.lock().await = None;
    }

    /// 只清除与给定 `session_id` + `generation` 完全匹配的
    /// 当前绑定。认证回滚、断连与清理必须只作用于精确代际，绝不清除更新的
    /// Session。返回是否实际清除了绑定。
    pub async fn clear_session_if_matches(&self, session_id: Uuid, generation: u64) -> bool {
        let mut binding = self.binding.write().await;
        if binding.generation != generation {
            return false;
        }
        let bound_id = binding
            .session
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map(|s| s.id);
        if bound_id != Some(session_id) {
            return false;
        }
        binding.generation += 1;
        binding.session = None;
        *self.dangle_mark.lock().await = None;
        true
    }

    /// 只清除与给定 generation 完全匹配的当前绑定。管理踢人用它在一个
    /// 原子写锁内完成「复检代际 + 清除」：若期间已有更新会话 `set_session`，
    /// generation 已变化则不动作。
    pub async fn clear_session_if_generation_matches(&self, generation: u64) -> bool {
        let mut binding = self.binding.write().await;
        if binding.generation != generation {
            return false;
        }
        binding.generation += 1;
        binding.session = None;
        *self.dangle_mark.lock().await = None;
        true
    }

    /// Record that an authentication for this User was accepted. Called under
    /// `user_registration_gate`; the returned generation identifies this
    /// acceptance for rollback/teardown decisions.
    pub(crate) fn begin_auth_admission(&self) -> u64 {
        self.auth_accepted_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Latest accepted authentication generation for this User. A newer value
    /// means a newer auth was admitted, even if it has not called
    /// `set_session` yet.
    pub(crate) fn latest_auth_admission(&self) -> u64 {
        self.auth_accepted_generation.load(Ordering::Acquire)
    }

    /// Classify the current binding relative to `session_id` for rollback
    /// decisions. A dead/absent weak ref is `Unbound`; a live different
    /// session is `NewerSession`.
    pub(crate) async fn auth_binding_state(
        &self,
        session_id: Option<Uuid>,
    ) -> crate::session::AuthBindingState {
        let binding = self.binding.read().await;
        match binding.session.as_ref().and_then(Weak::upgrade) {
            Some(session) if Some(session.id) == session_id => {
                crate::session::AuthBindingState::OwnSession
            }
            Some(_) => crate::session::AuthBindingState::NewerSession,
            None => crate::session::AuthBindingState::Unbound,
        }
    }

    /// 恢复旧绑定到精确 (session, generation) 代际。仅用于
    /// 失败重连回滚：B 认证失败后把 User 绑定恢复为 A + previous_generation，
    /// 使 A 的命令 origin 判定（A.bound_generation == binding.generation）
    /// 重新成立，避免 A 变成"物理存活但逻辑 stale"的僵尸连接。
    ///
    /// 与 `set_session` 不同，这里不 bump generation——必须把代际精确恢复到
    /// A 认证时的 `prev_gen`，否则 A 的 origin 快照（A.bound_generation）会
    /// 与新的 binding.generation 失配而被误判为 stale（方案 A）。
    pub async fn restore_binding(&self, session: Weak<Session>, generation: u64) {
        let mut binding = self.binding.write().await;
        binding.session = Some(session);
        binding.generation = generation;
        *self.dangle_mark.lock().await = None;
    }

    /// 在**单一写锁内**完成「检查并替换」绑定。
    ///
    /// 仅当当前绑定仍精确等于 `old_session_id + old_generation`（即失败的 B
    /// 仍是当前绑定，没有被更新的 C 接管）时，原子替换为
    /// `new_session + new_generation`（恢复旧 A），返回 `true`；否则不修改任何
    /// 状态，返回 `false`（更新的 C 胜出，绝不覆盖更年轻的绑定）。
    ///
    /// 消除了 `clear_session_if_matches`（清除 B）与 `restore_binding`
    /// （恢复 A）两个独立写锁之间的竞态窗口：两锁之间若有新认证 C 接管，旧
    /// 实现会在第二个锁里盲目覆盖 C。
    ///
    /// 与 `restore_binding` 一样不 bump generation——必须把代际精确恢复到 A 的
    /// `prev_generation`，A 的命令 origin 判定（A.bound_generation ==
    /// binding.generation）才重新成立。
    pub async fn replace_binding_if_matches(
        &self,
        old_session_id: Uuid,
        old_generation: u64,
        new_session: Weak<Session>,
        new_generation: u64,
    ) -> bool {
        let mut binding = self.binding.write().await;
        if binding.generation != old_generation {
            return false;
        }
        let bound_id = binding
            .session
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map(|s| s.id);
        if bound_id != Some(old_session_id) {
            return false;
        }
        binding.session = Some(new_session);
        binding.generation = new_generation;
        *self.dangle_mark.lock().await = None;
        true
    }

    /// Capture the current session as a [`CommandOrigin`]: a snapshot of the
    /// session identity plus its generation counter. Commands routed through the
    /// mailbox are bound to this origin, so after a reconnect their responses,
    /// error closes and post-response compensations can never be delivered to —
    /// or close — the *new* session.
    pub async fn current_origin(&self) -> Option<crate::session::CommandOrigin> {
        let binding = self.binding.read().await;
        let session = binding.session.as_ref()?.upgrade()?;
        Some(crate::session::CommandOrigin {
            session: Arc::downgrade(&session),
            generation: binding.generation,
        })
    }

    pub async fn set_auth_token(&self, token: Option<String>) {
        *self.auth_token.write().await = token;
    }

    pub async fn auth_token(&self) -> Option<String> {
        self.auth_token.read().await.clone()
    }

    pub fn auth_token_sync(&self) -> Option<String> {
        self.auth_token
            .try_read()
            .ok()
            .and_then(|token| token.clone())
    }

    /// `room_seq` 是产生该事件时 Room Actor 的权威状态事件序号（事件
    /// 产生时绑定，随出站条目携带，而非出站消费时读共享镜像）。非房间来源或
    /// 非状态事件（命令响应/Chat/遥测）传 `None`。
    pub async fn try_send(&self, cmd: ServerCommand, room_seq: Option<u64>) {
        if let Some(session) = self
            .binding
            .read()
            .await
            .session
            .as_ref()
            .and_then(Weak::upgrade)
        {
            session.try_send(cmd, room_seq).await;
        } else {
            warn!("sending {:?} to dangling user {}", cmd, self.id);
        }
    }

    /// Send a command to this user's session, waiting for capacity (async).
    /// Returns an error if there is no session or the send queue is closed.
    pub async fn send(&self, cmd: ServerCommand, room_seq: Option<u64>) -> Result<()> {
        match self
            .binding
            .read()
            .await
            .session
            .as_ref()
            .and_then(Weak::upgrade)
        {
            Some(session) => session.send(cmd, room_seq).await,
            None => Err(anyhow!("no session for user {}", self.id)),
        }
    }

    /// Send a command and block until it has been flushed to the socket.
    /// Used by critical responses such as JoinRoom(Ok) where the
    /// server must prove the packet reached the wire before committing the
    /// caller's room state, or roll the state back.
    ///
    /// Origin-free variant: the client-initiated join path sends through
    /// `CommandOrigin::send_and_flush` (bound to the originating session); the
    /// admin force-move path (`force_move_user_to_room`) uses this method to
    /// flush `JoinRoom(Ok)` to the transferred user's current session so the
    /// join notification is guaranteed on the wire, never dropped by a
    /// best-effort `try_send`.
    pub async fn send_and_flush(&self, cmd: ServerCommand) -> Result<()> {
        match self
            .binding
            .read()
            .await
            .session
            .as_ref()
            .and_then(Weak::upgrade)
        {
            Some(session) => session.send_and_flush(cmd).await,
            None => Err(anyhow!("no session for user {}", self.id)),
        }
    }

    pub async fn dangle(self: Arc<Self>, disconnected_session_id: Uuid) {
        warn!(user = self.id, session = %disconnected_session_id, "user dangling");

        // 断开连接：若在房间则累计在房游玩时长（幂等，RemoveUser 也会调用）。
        // Monitors never accrue playtime (DEC-04).
        if !self.monitor.load(Ordering::SeqCst) {
            crate::internal_hooks::playtime_disconnect(self.id, &self.server);
        }

        // Normal-user registration and disconnect finalization share one gate.
        // This prevents a reconnect from racing an offline transition.
        let registration_guard = if self.id >= 0 {
            Some(self.server.user_registration_gate.lock().await)
        } else {
            None
        };
        let is_current_session = self
            .binding
            .read()
            .await
            .session
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|session| session.id == disconnected_session_id);
        if !is_current_session {
            debug!(
                user = self.id,
                session = %disconnected_session_id,
                "ignoring stale disconnect after transport replacement"
            );
            return;
        }

        let room = self.room.read().await.as_ref().map(Arc::clone);

        // Monitor sessions are transient and never enter the player lifecycle.
        if self.id < 0 {
            if let Some(room) = room {
                let _ = self
                    .server
                    .room_commands
                    .remove_user(&self.server, &room.id.to_string(), self.id, None, None)
                    .await;
            }
            let mut users = self.server.users.write().await;
            if users
                .get(&self.id)
                .is_some_and(|current| Arc::ptr_eq(current, &self))
            {
                users.remove(&self.id);
            }
            drop(users);
            let mut monitors = self.server.game_monitors.write().await;
            if monitors
                .get(&self.id)
                .and_then(Weak::upgrade)
                .is_some_and(|session| Arc::ptr_eq(&session.user, &self))
            {
                monitors.remove(&self.id);
            }
            return;
        }

        if let Some(room) = room.as_ref() {
            // Capture the round incarnation that was open when the disconnect
            // started. The grace expiry must never abort a later round that
            // started while the player was still inside the grace window.
            let playing_snapshot = room
                .server
                .upgrade()
                .and_then(|s| s.room_snapshot(&room.id.to_string()))
                .filter(|snap| {
                    matches!(snap.stripped, phira_mp_common::StrippedRoomState::Playing)
                });
            if let Some(playing_snapshot) = playing_snapshot {
                let grace_round_id = playing_snapshot.round_id;
                let grace_secs = self.server.config.idle.playing_reconnect_grace_secs;
                if grace_secs > 0 {
                    warn!(
                        user = self.id,
                        grace_secs, "lost connection while playing; reconnect grace started"
                    );
                    // Playing reconnect grace: keep room membership, use playing-specific timer.
                    let dangle_mark = Arc::new(());
                    *self.dangle_mark.lock().await = Some(Arc::clone(&dangle_mark));
                    drop(registration_guard);

                    self.server
                        .publish_user_disconnected(self.id, self.name.clone())
                        .await;

                    let weak_self = Arc::downgrade(&self);
                    crate::supervisor_actor::spawn_named(
                        format!("playing-grace-{}", self.id),
                        async move {
                            time::sleep(Duration::from_secs(grace_secs)).await;
                            let Some(self_) = weak_self.upgrade() else {
                                return;
                            };
                            let registration_guard =
                                self_.server.user_registration_gate.lock().await;
                            let expired = {
                                let mut current = self_.dangle_mark.lock().await;
                                if current
                                    .as_ref()
                                    .is_some_and(|mark| Arc::ptr_eq(mark, &dangle_mark))
                                {
                                    current.take();
                                    true
                                } else {
                                    false
                                }
                            };
                            if !expired {
                                return;
                            }

                            // Grace expired. Release the global gate before the
                            // room-actor awaits; re-check the binding when we take
                            // it again for the registry removal.
                            drop(registration_guard);

                            let room = {
                                let guard = self_.room.read().await;
                                guard.as_ref().map(Arc::clone)
                            };
                            if let Some(room) = room {
                                let room_id = room.id.clone();
                                if let Some(server) = room.server.upgrade() {
                                    // Abort only the round that was open when
                                    // the grace began. If A ended and B started
                                    // meanwhile, B must be left untouched; a
                                    // missing/ended round needs no abort either.
                                    let current_round_id = server
                                        .room_commands
                                        .room_snapshot(&room_id.to_string())
                                        .and_then(|snapshot| snapshot.round_id);
                                    if let Some(round_id) =
                                        playing_grace_abort_round(grace_round_id, current_round_id)
                                    {
                                        let _ = server
                                            .room_commands
                                            .abort_round(
                                                &server,
                                                &room_id.to_string(),
                                                self_.id,
                                                Some(round_id),
                                                None,
                                                None,
                                            )
                                            .await;
                                    }
                                }
                                let _ = self_
                                    .server
                                    .room_commands
                                    .remove_user(
                                        &self_.server,
                                        &room_id.to_string(),
                                        self_.id,
                                        None,
                                        None,
                                    )
                                    .await;
                            }

                            let registration_guard =
                                self_.server.user_registration_gate.lock().await;
                            let still_current = self_
                                .binding
                                .read()
                                .await
                                .session
                                .as_ref()
                                .and_then(Weak::upgrade)
                                .is_some_and(|session| session.id == disconnected_session_id);
                            if !still_current {
                                return;
                            }
                            let mut users = self_.server.users.write().await;
                            if users
                                .get(&self_.id)
                                .is_some_and(|current| Arc::ptr_eq(current, &self_))
                            {
                                users.remove(&self_.id);
                            }
                            drop(users);
                            self_.server.note_user_offline().await;
                            drop(registration_guard);
                            // Use the fixed session id captured at disconnect
                            // entry — re-reading the weak ref could return a NEW
                            // session's id after a reconnect.
                            let sid = disconnected_session_id.to_string();
                            let _ = self_
                                .server
                                .persistence_worker
                                .enqueue(
                                    crate::persistence::message::PersistenceEvent::UserDisconnect {
                                        user_id: self_.id,
                                        user_name: self_.name.clone(),
                                        server_instance_id: crate::server_instance::current()
                                            .to_string(),
                                        session_id: sid.clone(),
                                        occurred_at: crate::db::now_ms(),
                                    },
                                )
                                .await;
                            let _ = self_
                                .server
                                .persistence_worker
                                .enqueue(
                                    crate::persistence::message::PersistenceEvent::UserOffline {
                                        user_id: self_.id,
                                        server_instance_id: crate::server_instance::current()
                                            .to_string(),
                                        session_id: sid,
                                        occurred_at: crate::db::now_ms(),
                                    },
                                )
                                .await;
                        },
                    );
                    return;
                } else {
                    warn!(
                        user = self.id,
                        "lost connection while playing; removing immediately (grace disabled)"
                    );
                    let room_id = room.id.clone();
                    drop(registration_guard);
                    let _ = self
                        .server
                        .room_commands
                        .remove_user(&self.server, &room_id.to_string(), self.id, None, None)
                        .await;
                    let registration_guard = if self.id >= 0 {
                        Some(self.server.user_registration_gate.lock().await)
                    } else {
                        None
                    };
                    let still_current = self
                        .binding
                        .read()
                        .await
                        .session
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some_and(|session| session.id == disconnected_session_id);
                    if still_current {
                        let mut users = self.server.users.write().await;
                        if users
                            .get(&self.id)
                            .is_some_and(|current| Arc::ptr_eq(current, &self))
                        {
                            users.remove(&self.id);
                        }
                        drop(users);
                        self.server.note_user_offline().await;
                    }
                    drop(registration_guard);

                    self.server
                        .publish_user_disconnected(self.id, self.name.clone())
                        .await;
                    let sid = disconnected_session_id.to_string();
                    if let Err(e) = self
                        .server
                        .persistence_worker
                        .enqueue(
                            crate::persistence::message::PersistenceEvent::UserDisconnect {
                                user_id: self.id,
                                user_name: self.name.clone(),
                                server_instance_id: crate::server_instance::current().to_string(),
                                session_id: sid.clone(),
                                occurred_at: crate::db::now_ms(),
                            },
                        )
                        .await
                    {
                        warn!(user = self.id, kind = %e.kind(), "UserDisconnect enqueue failed");
                    }
                    if let Err(e) = self
                        .server
                        .persistence_worker
                        .enqueue(crate::persistence::message::PersistenceEvent::UserOffline {
                            user_id: self.id,
                            server_instance_id: crate::server_instance::current().to_string(),
                            session_id: sid,
                            occurred_at: crate::db::now_ms(),
                        })
                        .await
                    {
                        warn!(user = self.id, kind = %e.kind(), "UserOffline enqueue failed");
                    }
                    return;
                }
            }
        }

        let dangle_mark = Arc::new(());
        *self.dangle_mark.lock().await = Some(Arc::clone(&dangle_mark));
        drop(registration_guard);

        self.server
            .publish_user_disconnected(self.id, self.name.clone())
            .await;
        if let Err(e) = self
            .server
            .persistence_worker
            .enqueue(
                crate::persistence::message::PersistenceEvent::UserDisconnect {
                    user_id: self.id,
                    user_name: self.name.clone(),
                    server_instance_id: crate::server_instance::current().to_string(),
                    session_id: disconnected_session_id.to_string(),
                    occurred_at: crate::db::now_ms(),
                },
            )
            .await
        {
            warn!(user = self.id, kind = %e.kind(), "UserDisconnect enqueue failed after dangle");
        }

        // The grace closure uses the fixed `disconnected_session_id` param
        // captured at disconnect entry, so a stale offline event can never
        // match a NEWER session after a reconnect.
        let weak_self = Arc::downgrade(&self);
        let grace_secs = self.server.config.idle.dangle_grace_secs.max(5);
        crate::supervisor_actor::spawn_named(format!("dangle-grace-{}", self.id), async move {
            time::sleep(Duration::from_secs(grace_secs)).await;
            if let Some(user) = weak_self.upgrade() {
                expire_dangle_grace(user, disconnected_session_id, dangle_mark).await;
            }
        });
    }

    /// Re-arm the dangle grace after a failed reconnect. Unlike [`User::dangle`]
    /// this does not repeat the disconnect publish/persistence entry work; it
    /// only restarts the bounded removal timer for the old session.
    pub async fn rearm_dangle_grace(self: &Arc<Self>, disconnected_session_id: Uuid) {
        // Serialize with reconnect finalization and only re-arm when the old
        // session is still the bound one. If a newer reconnect took over, the
        // user is online again and must not be scheduled for removal.
        let registration_guard = self.server.user_registration_gate.lock().await;
        let is_current_session = self
            .binding
            .read()
            .await
            .session
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|session| session.id == disconnected_session_id);
        if !is_current_session {
            return;
        }
        let dangle_mark = Arc::new(());
        *self.dangle_mark.lock().await = Some(Arc::clone(&dangle_mark));
        drop(registration_guard);
        let weak_self = Arc::downgrade(self);
        let grace_secs = self.server.config.idle.dangle_grace_secs.max(5);
        crate::supervisor_actor::spawn_named(format!("dangle-grace-{}", self.id), async move {
            time::sleep(Duration::from_secs(grace_secs)).await;
            if let Some(user) = weak_self.upgrade() {
                expire_dangle_grace(user, disconnected_session_id, dangle_mark).await;
            }
        });
    }
}

/// Decide whether a playing-reconnect grace expiry may abort the current
/// round.
///
/// The round incarnation is captured when the grace starts. Only that same
/// incarnation may be aborted: if round A ended and round B started while the
/// player was dangling, aborting B would mutate a round the disconnected
/// player never joined. A missing/ended round is also a no-op.
fn playing_grace_abort_round(captured: Option<Uuid>, current: Option<Uuid>) -> Option<Uuid> {
    match (captured, current) {
        (Some(captured), Some(current)) if captured == current => Some(captured),
        _ => None,
    }
}

/// Expire a dangle grace marker: remove the user from the room and the
/// registration map, then persist the final offline event. Shared by the
/// initial disconnect grace and the failed-reconnect re-arm.
async fn expire_dangle_grace(user: Arc<User>, disconnected_session_id: Uuid, dangle_mark: Arc<()>) {
    let registration_guard = user.server.user_registration_gate.lock().await;
    let expired = {
        let mut current = user.dangle_mark.lock().await;
        if current
            .as_ref()
            .is_some_and(|mark| Arc::ptr_eq(mark, &dangle_mark))
        {
            current.take();
            true
        } else {
            false
        }
    };
    if !expired {
        return;
    }
    drop(registration_guard);

    let room = {
        let guard = user.room.read().await;
        guard.as_ref().map(Arc::clone)
    };
    if let Some(room) = room {
        let room_id = room.id.clone();
        let _ = user
            .server
            .room_commands
            .remove_user(&user.server, &room_id.to_string(), user.id, None, None)
            .await;
    }

    let registration_guard = user.server.user_registration_gate.lock().await;
    let still_current = user
        .binding
        .read()
        .await
        .session
        .as_ref()
        .and_then(Weak::upgrade)
        .is_some_and(|session| session.id == disconnected_session_id);
    if !still_current {
        return;
    }
    let mut users = user.server.users.write().await;
    if users
        .get(&user.id)
        .is_some_and(|current| Arc::ptr_eq(current, &user))
    {
        users.remove(&user.id);
    }
    drop(users);
    user.server.note_user_offline().await;
    drop(registration_guard);

    // Use the session id captured at disconnect entry (fixed), not a re-read
    // of the (possibly-dead) weak ref.
    if let Err(e) = user
        .server
        .persistence_worker
        .enqueue(crate::persistence::message::PersistenceEvent::UserOffline {
            user_id: user.id,
            server_instance_id: crate::server_instance::current().to_string(),
            session_id: disconnected_session_id.to_string(),
            occurred_at: crate::db::now_ms(),
        })
        .await
    {
        warn!(user = user.id, kind = %e.kind(), "UserOffline enqueue failed in dangle grace");
    }
}

#[cfg(test)]
mod tests {
    use super::playing_grace_abort_round;
    use uuid::Uuid;

    /// P2-0 negative control: the playing-reconnect grace captures the round
    /// that was open at disconnect. If round A ends and round B starts before
    /// the grace expires, the stale cleanup must not abort B.
    #[test]
    fn playing_grace_aborts_only_the_round_captured_at_disconnect() {
        let round_a = Uuid::new_v4();
        let round_b = Uuid::new_v4();

        assert_eq!(
            playing_grace_abort_round(Some(round_a), Some(round_a)),
            Some(round_a),
            "the same round must still be abortable when the grace expires"
        );
        assert_eq!(
            playing_grace_abort_round(Some(round_a), Some(round_b)),
            None,
            "a later round B must never be aborted by round A's grace expiry"
        );
        assert_eq!(
            playing_grace_abort_round(Some(round_a), None),
            None,
            "an already-ended round needs no abort"
        );
        assert_eq!(
            playing_grace_abort_round(None, Some(round_b)),
            None,
            "without a captured incarnation the current round is left alone"
        );
    }
}
