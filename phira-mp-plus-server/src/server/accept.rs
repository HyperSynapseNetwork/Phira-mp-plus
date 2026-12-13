//! PlusServer::accept() — TCP listener accept loop.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tracing::{trace, warn};
use uuid::Uuid;

use super::state::PlusServer;

impl PlusServer {
    /// Accept a TCP connection and hand authentication to a bounded task.
    ///
    /// The listener path intentionally performs no protocol reads: one slow or
    /// malicious unauthenticated client must not block subsequent accepts.
    pub async fn accept(&self) -> std::result::Result<(), anyhow::Error> {
        if self.state.shutting_down.load(Ordering::Acquire) {
            return Ok(());
        }
        let (stream, addr) = self.listener.accept().await?;
        if self.state.shutting_down.load(Ordering::Acquire) {
            return Ok(());
        }
        let ip = addr.ip();
        let ip_str = ip.to_string();
        // Use dedicated proxy rate limiter for trusted proxy peers to avoid
        // throttling HAProxy/LB traffic before the forwarded client IP is known.
        let is_trusted_proxy = self
            .state
            .config
            .proxy_allow_cidr
            .as_ref()
            .map_or(false, |cidr| {
                crate::server::proxy_protocol::ip_matches_any_cidr(&ip, cidr)
            });
        let limiter = if is_trusted_proxy {
            &self.state.proxy_connection_limiter
        } else {
            &self.state.connection_limiter
        };
        if !limiter.check(&ip_str) {
            return Ok(());
        }

        let session_permit = match Arc::clone(&self.state.session_gate).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                warn!(%ip, "connection rejected: session capacity reached");
                return Ok(());
            }
        };

        let permit = match Arc::clone(&self.state.pre_auth_gate).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                warn!(%ip, "connection rejected: pre-authentication capacity reached");
                return Ok(());
            }
        };

        let id = Uuid::new_v4();
        let auth_timeout = self.state.config.idle.auth_timeout_secs.max(5);
        let state = Arc::clone(&self.state);

        crate::supervisor_actor::spawn_named(format!("pre-auth-{id}"), async move {
            let _permit = permit;

            // ── PROXY protocol header parsing ─────────────────────
            // `maybe_read_proxy_header` handles the CIDR check internally.
            // If the peer is in `proxy_allow_cidr` it attempts PROXY header
            // parsing via a non-consuming peek; untrusted peers are returned
            // immediately with the stream untouched.
            //
            // Dual rate‑limiting: the trusted proxy peer IP was checked above
            // against the dedicated proxy_connection_limiter (higher limit);
            // the forwarded client IP is checked here against the normal
            // connection_limiter so both are independently rate‑limited.
            const PROXY_HDR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
            const PROXY_MAX_HDR: usize = 16384;

            let cidr = state.config.proxy_allow_cidr.as_deref();
            let (stream, addr) = match crate::server::proxy_protocol::maybe_read_proxy_header(
                stream,
                cidr,
                PROXY_HDR_TIMEOUT,
                PROXY_MAX_HDR,
            )
            .await
            {
                Ok((s, Some(forwarded))) => {
                    // Rate‑limit the forwarded client IP (PROXY protocol
                    // semantics).  This is the IP that subsequent rate‑limit
                    // and ban checks should use.
                    let fwd_ip = forwarded.ip();
                    if !state.connection_limiter.check(&fwd_ip.to_string()) {
                        trace!(
                            peer = %ip,
                            forwarded = %fwd_ip,
                            "connection rejected: forwarded IP rate‑limited"
                        );
                        return;
                    }

                    trace!(
                        peer = %ip,
                        forwarded = %fwd_ip,
                        "PROXY protocol forwarded connection"
                    );
                    (s, forwarded)
                }
                Ok((s, None)) => {
                    // Either the peer is not in the trusted CIDR, or the
                    // peeked data did not match v1/v2 and the stream is
                    // untouched — proceed with the original peer address.
                    (s, addr)
                }
                Err(e) => {
                    warn!(%ip, "PROXY protocol error: {e}; closing connection");
                    return;
                }
            };

            // Game-port health checks and generic HTTP clients occasionally hit
            // the binary protocol port.  Peek only a small bounded prefix in the
            // per-connection task, with a short timeout, so the accept loop can
            // continue admitting real Phira clients without waiting on a slow
            // peer.  The bytes are not consumed, preserving the binary protocol.
            const PROTOCOL_PEEK_TIMEOUT: std::time::Duration =
                std::time::Duration::from_millis(100);
            const PROTOCOL_PEEK_MAX: usize = 32;
            let mut prefix = [0u8; PROTOCOL_PEEK_MAX];
            match tokio::time::timeout(PROTOCOL_PEEK_TIMEOUT, stream.peek(&mut prefix)).await {
                Ok(Ok(n)) => {
                    let p = &prefix[..n];
                    const METHODS: [&[u8]; 8] = [
                        b"GET ",
                        b"POST ",
                        b"HEAD ",
                        b"PUT ",
                        b"DELETE ",
                        b"OPTIONS ",
                        b"PATCH ",
                        b"CONNECT ",
                    ];
                    let http1 = METHODS.iter().any(|method| p.starts_with(method));
                    let http2 = p.starts_with(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
                    if http1 || http2 {
                        warn!(%ip, "HTTP request received on the Phira game port; closing connection");
                        return;
                    }
                }
                Ok(Err(e)) => {
                    trace!(%ip, error = %e, "game-port protocol peek failed; continuing to auth path");
                }
                Err(_) => {
                    // No bytes arrived quickly enough.  Do not classify the
                    // connection as HTTP; normal authentication owns the full
                    // timeout budget from here.
                }
            }

            // ── IP ban check moved to the auth path ───────────────────────
            // The accept layer no longer silently drops IP-banned connections:
            // closing the TCP stream without a response makes the official
            // client wait until timeout with no explanation. The check now runs
            // in the session `Authenticate` path, which sends
            // `Authenticate(Err(reason))` so the client can display the ban
            // reason. The real client IP (PROXY-resolved above) is preserved on
            // `addr`, which is passed into `Session::new` for that check.

            // Canonicalize IPv4-mapped IPv6 before the address becomes the
            // session identity: ban checks and logs must see the real family.
            let addr = std::net::SocketAddr::new(
                crate::server::proxy_protocol::canonicalize_ip(addr.ip()),
                addr.port(),
            );

            let session = match tokio::time::timeout(
                std::time::Duration::from_secs(auth_timeout),
                crate::session::Session::new(id, addr, stream, Arc::clone(&state), session_permit),
            )
            .await
            {
                Ok(Ok(session)) => session,
                Ok(Err(err)) => {
                    warn!(%ip, ?err, "failed to create session");
                    return;
                }
                Err(_) => {
                    warn!(%ip, "session creation timed out");
                    return;
                }
            };

            // Authentication may complete while the main task has already begun
            // shutdown. Never publish a late session into the authoritative map.
            if state.shutting_down.load(Ordering::Acquire) {
                session.user.clear_session().await;
                session.stream.close();
                if session.user.id >= 0 {
                    let mut users = state.users.write().await;
                    if users
                        .get(&session.user.id)
                        .is_some_and(|current| Arc::ptr_eq(current, &session.user))
                    {
                        users.remove(&session.user.id);
                    }
                    drop(users);
                    state.note_user_offline().await;
                    state
                        .publish_user_disconnected(session.user.id, session.user.name.clone())
                        .await;
                    if let Err(e) = state
                        .persistence_worker
                        .enqueue(
                            crate::persistence::message::PersistenceEvent::UserDisconnect {
                                user_id: session.user.id,
                                user_name: session.user.name.clone(),
                                server_instance_id: crate::server_instance::current().to_string(),
                                session_id: session.id.to_string(),
                                occurred_at: crate::db::now_ms(),
                            },
                        )
                        .await
                    {
                        warn!(user = session.user.id, kind = %e.kind(), "UserDisconnect enqueue failed during accept cleanup");
                    }
                    if let Err(e) = state
                        .persistence_worker
                        .enqueue(crate::persistence::message::PersistenceEvent::UserOffline {
                            user_id: session.user.id,
                            server_instance_id: crate::server_instance::current().to_string(),
                            session_id: session.id.to_string(),
                            occurred_at: crate::db::now_ms(),
                        })
                        .await
                    {
                        warn!(user = session.user.id, kind = %e.kind(), "UserOffline enqueue failed during accept cleanup");
                    }
                }
                return;
            }

            // ── Active 发布屏障──────────────────────────
            // AuthenticationOutcome::Accepted 在 WAL/flush/gate 之前就已发出，
            // 所以 `Session::new` 返回时认证可能仍在推进。绝不把半认证 Session
            // 发布进全局 sessions 表：等待认证回调 `mark_active()`（Authenticate
            // (Ok) 已 flush 且 gate 已激活），超时则放弃发布并关闭传输。
            //
            // 等待上限取认证绝对预算（auth_deadline_ms）加 2s 余量：认证回调
            // 必须在 auth_deadline 内达到 Active 或失败，因此该上限既覆盖整个
            // 认证窗口，又避免以整个 auth_timeout 挂住容量 permit。
            let active_wait_timeout = std::time::Duration::from_millis(
                state.config.compatibility.auth_deadline_ms + 2000,
            );
            if session.active.get().is_none() {
                // notified() 在检查之后创建也是安全的：`mark_active` 用
                // `notify_one`（无等待者时存储一个 permit），不会丢失唤醒。
                // future 作用域被限制在本块内，使 `session` 的借用先于后续
                // `insert(id, session)` 结束。
                let active_wait = session.active_notify.notified();
                match tokio::time::timeout(active_wait_timeout, active_wait).await {
                    Ok(())
                        if session
                            .activation_state
                            .load(std::sync::atomic::Ordering::Acquire)
                            == 1 => {}
                    Ok(()) => {
                        session.stream.close();
                        return;
                    }
                    Err(_) => {
                        // 认证未能在预算内达到 Active——不发布。先看超时与
                        // Active 是否发生竞态：若认证已抢到 Active，照常发布。
                        if session
                            .activation_state
                            .load(std::sync::atomic::Ordering::Acquire)
                            != 1
                        {
                            crate::official_client_compat::protocol_trace::ProtocolTrace::get()
                                .provisional_sessions
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            warn!(%ip, %id, "session never reached Active; not publishing");
                            let generation = session.bound_generation.get().copied().unwrap_or(0);
                            // 重连失败：恢复被取代的旧绑定，旧连接继续存活。
                            let previous = session.previous_binding.get().and_then(
                                |(weak, previous_generation)| {
                                    weak.upgrade()
                                        .map(|previous| (previous, *previous_generation))
                                },
                            );
                            if let Some((previous, previous_generation)) = previous {
                                let _ = session
                                    .user
                                    .replace_binding_if_matches(
                                        session.id,
                                        generation,
                                        Arc::downgrade(&previous),
                                        previous_generation,
                                    )
                                    .await;
                                // The re-arm helper re-checks that the previous session is
                                // still current, so this is a no-op if a newer
                                // reconnect took over in the meantime.
                                if session
                                    .previous_was_dangling
                                    .get()
                                    .copied()
                                    .unwrap_or(false)
                                {
                                    Arc::clone(&session.user)
                                        .rearm_dangle_grace(previous.id)
                                        .await;
                                }
                            } else {
                                // 新用户：清除本次绑定，并移除本次新建的注册，
                                // 避免留下无 Session 的幽灵在线。
                                session
                                    .user
                                    .clear_session_if_matches(session.id, generation)
                                    .await;
                                if session.newly_created.get().copied().unwrap_or(false) {
                                    // Removal is authorized only while this auth is
                                    // still the newest accepted generation. A
                                    // concurrent reconnect C may be accepted (even
                                    // before its set_session); its registration must
                                    // survive this timeout cleanup.
                                    if let Some(captured) =
                                        session.accepted_generation.get().copied()
                                    {
                                        let registration_guard = if session.user.id >= 0 {
                                            Some(state.user_registration_gate.lock().await)
                                        } else {
                                            None
                                        };
                                        let binding_state =
                                            session.user.auth_binding_state(Some(session.id)).await;
                                        if crate::session::rollback_may_remove_registration(
                                            captured,
                                            session.user.latest_auth_admission(),
                                            binding_state,
                                        ) {
                                            let mut users = state.users.write().await;
                                            if users.get(&session.user.id).is_some_and(|current| {
                                                Arc::ptr_eq(current, &session.user)
                                            }) {
                                                users.remove(&session.user.id);
                                            }
                                            drop(users);
                                            state.note_user_offline().await;
                                        }
                                        drop(registration_guard);
                                    }
                                }
                            }
                            session.stream.close();
                            let _ = state.lost_con_tx.try_send(id);
                            return;
                        }
                        // Auth won the race; fall through to publish.
                    }
                }
            }

            // The session-capacity permit was reserved before authentication
            // and is now owned by Session, so insertion cannot overrun the limit.
            state.sessions.write().await.insert(id, session);
            trace!(%ip, %id, "connection accepted");
        });

        Ok(())
    }
}

/// Initial delay after an `accept` call fails because the process or listener
/// temporarily ran out of resources.
pub const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(100);

/// Upper bound for the exponential `accept` retry delay.
pub const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Returns `true` for accept failures caused by transient resource exhaustion
/// (`EMFILE`, `ENFILE`, `ENOMEM`, `ENOBUFS`) rather than a fatal listener error.
///
/// Retrying immediately on these errors would spin at 100% CPU while the file
/// descriptor table or kernel memory is exhausted, so callers must wait before
/// calling `accept` again.
pub fn is_resource_exhaustion(err: &std::io::Error) -> bool {
    // 24 EMFILE, 23 ENFILE, 12 ENOMEM, 105 ENOBUFS (Linux).
    if let Some(code) = err.raw_os_error() {
        if matches!(code, 12 | 23 | 24 | 105) {
            return true;
        }
    }
    err.kind() == std::io::ErrorKind::OutOfMemory
}

/// One pending retry decision for an accept failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptPause {
    /// How long the caller must wait before calling `accept` again.
    pub delay: Duration,
    /// Whether this failure should be logged at `warn` level. Repeated
    /// failures are summarized instead of logged on every retry.
    pub log: bool,
}

/// Exponential backoff state for accept loops.
///
/// The delay doubles from [`ACCEPT_BACKOFF_INITIAL`] up to
/// [`ACCEPT_BACKOFF_MAX`] and resets as soon as an accept succeeds.
#[derive(Debug, Default)]
pub struct AcceptBackoff {
    next_delay: Option<Duration>,
    failures: u64,
}

impl AcceptBackoff {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a failed `accept` call.
    ///
    /// Returns `None` when the error does not indicate resource exhaustion;
    /// callers keep their previous error handling in that case.
    pub fn record_failure(&mut self, err: &std::io::Error) -> Option<AcceptPause> {
        if !is_resource_exhaustion(err) {
            return None;
        }
        self.failures = self.failures.saturating_add(1);
        let delay = match self.next_delay {
            Some(current) => current.saturating_mul(2).min(ACCEPT_BACKOFF_MAX),
            None => ACCEPT_BACKOFF_INITIAL,
        };
        self.next_delay = Some(delay);
        Some(AcceptPause {
            delay,
            log: self.failures == 1 || self.failures % 8 == 0,
        })
    }

    /// Record a failed `accept` call whose error type is `anyhow::Error`.
    ///
    /// The listener API wraps the underlying I/O error, so classify the
    /// downcast error and report `None` for non-I/O failures.
    pub fn record_failure_anyhow(&mut self, err: &anyhow::Error) -> Option<AcceptPause> {
        err.downcast_ref::<std::io::Error>()
            .and_then(|io_error| self.record_failure(io_error))
    }

    /// Reset the backoff after a successful accept.
    pub fn record_success(&mut self) {
        self.next_delay = None;
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource_error(code: i32) -> std::io::Error {
        std::io::Error::from_raw_os_error(code)
    }

    #[test]
    fn resource_exhaustion_codes_are_classified() {
        for code in [23, 24, 12, 105] {
            assert!(
                is_resource_exhaustion(&resource_error(code)),
                "error code {code} must be treated as resource exhaustion"
            );
        }
        assert!(!is_resource_exhaustion(&resource_error(11))); // EAGAIN
        assert!(!is_resource_exhaustion(&std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "peer went away",
        )));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut backoff = AcceptBackoff::new();
        let err = resource_error(24);
        let mut delays = Vec::new();
        for _ in 0..8 {
            delays.push(backoff.record_failure(&err).expect("pause").delay);
        }
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(800),
                Duration::from_millis(1600),
                Duration::from_millis(2000),
                Duration::from_millis(2000),
                Duration::from_millis(2000),
            ]
        );
    }

    #[test]
    fn success_resets_backoff() {
        let mut backoff = AcceptBackoff::new();
        let err = resource_error(23);
        assert_eq!(
            backoff.record_failure(&err).expect("pause").delay,
            ACCEPT_BACKOFF_INITIAL
        );
        assert_eq!(
            backoff.record_failure(&err).expect("pause").delay,
            Duration::from_millis(200)
        );
        backoff.record_success();
        assert_eq!(
            backoff.record_failure(&err).expect("pause").delay,
            ACCEPT_BACKOFF_INITIAL
        );
    }

    #[test]
    fn non_resource_errors_do_not_back_off() {
        let mut backoff = AcceptBackoff::new();
        assert!(backoff.record_failure(&resource_error(11)).is_none());
        // An unrelated failure must not advance the exponential sequence.
        assert_eq!(
            backoff
                .record_failure(&resource_error(24))
                .expect("pause")
                .delay,
            ACCEPT_BACKOFF_INITIAL
        );
    }

    #[test]
    fn repeated_failures_are_rate_limited_in_logs() {
        let mut backoff = AcceptBackoff::new();
        let err = resource_error(12);
        let logged: Vec<bool> = (0..9)
            .map(|_| backoff.record_failure(&err).expect("pause").log)
            .collect();
        assert_eq!(
            logged,
            vec![true, false, false, false, false, false, false, true, false]
        );
    }

    #[test]
    fn anyhow_wrapped_io_errors_are_classified() {
        let mut backoff = AcceptBackoff::new();
        let wrapped = anyhow::Error::from(resource_error(24));
        assert_eq!(
            backoff
                .record_failure_anyhow(&wrapped)
                .expect("pause")
                .delay,
            ACCEPT_BACKOFF_INITIAL
        );
        let unrelated = anyhow::anyhow!("accept failed for another reason");
        assert!(backoff.record_failure_anyhow(&unrelated).is_none());
    }
}
