//! UDS listener and connection management for OpenUDS.
//!
//! - Listens on a Unix Domain Socket path
//! - Accepts connections, spawns per-connection session tasks
//! - Manages connected session registry
//! - Cleans up the socket file on shutdown

use crate::openuds::auth::{build_auth_error_response, build_authenticated_response};
use crate::openuds::protocol;
use crate::openuds::session::{self as openuds_session, Session};
use crate::server::config::OpenUdsConfig;
use crate::server::PlusServerState;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::sync::RwLock;
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;

/// Build a unique temporary path in the socket's directory.  The temporary
/// socket must live on the same filesystem as the target so publishing it is
/// an atomic rename.
fn temp_socket_path(socket_path: &Path, pid: u32, nonce: &str) -> PathBuf {
    let mut name = socket_path.as_os_str().to_os_string();
    name.push(format!(".tmp.{pid}.{nonce}"));
    PathBuf::from(name)
}

/// Publish a fully prepared socket at `socket_path`.
///
/// A stale socket is removed first, but any other existing file type is left
/// untouched and reported as an error.  The caller only ever deletes the
/// temporary socket, never the destination.
async fn publish_socket(temp_path: &Path, socket_path: &Path) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(socket_path).await {
        Ok(meta) if meta.file_type().is_socket() => {
            tokio::fs::remove_file(socket_path).await?;
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to replace non-socket path {}",
                    socket_path.display()
                ),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    tokio::fs::rename(temp_path, socket_path).await
}

/// Start the OpenUDS server. Spawns the accept loop and returns immediately.
///
/// Called from `PlusServer::new()` when `config.openuds.enabled` is true.
pub async fn start(state: Arc<PlusServerState>, config: &OpenUdsConfig) {
    let socket_path = &config.socket_path;
    let max_connections = config.max_connections.max(1) as usize;
    let send_buffer_size = config.event_buffer_size.max(64) as usize;
    let heartbeat_interval = std::time::Duration::from_secs(
        config.heartbeat_interval_secs.max(5),
    );
    let use_token_mode = !config.auth_token.is_empty();
    let auth_token = config.auth_token.clone();
    let sock_path = socket_path.clone();

    // Bind to a private temporary path first.  Checking the destination and
    // then binding to it leaves a window where the path can be replaced; the
    // temporary socket also ensures a chmod failure can only delete our own
    // file.
    let temp_path = temp_socket_path(
        Path::new(&sock_path),
        std::process::id(),
        &Uuid::new_v4().to_string(),
    );
    let listener = match UnixListener::bind(&temp_path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(
                "OpenUDS: failed to bind temporary socket {}: {e}",
                temp_path.display()
            );
            return;
        }
    };

    // Set permissions to 660 (owner+group read/write) before the socket is
    // visible at its final path.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) =
            tokio::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o660)).await
        {
            // Never keep a world-accessible control socket; abort startup and
            // remove only the temporary entry we created.
            tracing::error!(
                "OpenUDS: failed to chmod temporary socket {} to 0660: {e}",
                temp_path.display()
            );
            let _ = tokio::fs::remove_file(&temp_path).await;
            return;
        }
    }

    if let Err(e) = publish_socket(&temp_path, Path::new(&sock_path)).await {
        tracing::error!("OpenUDS: failed to publish socket {}: {e}", sock_path);
        let _ = tokio::fs::remove_file(&temp_path).await;
        return;
    }
    tracing::info!("OpenUDS listening on {}", sock_path);

    // Shared session registry
    let sessions: Arc<RwLock<HashMap<Uuid, Arc<Session>>>> =
        Arc::new(RwLock::new(HashMap::new()));

    // Auth state
    let auth_state = Arc::new(crate::openuds::auth::AuthState::new(auth_token));

    // Start event dispatcher
    let event_dispatcher = crate::openuds::events::EventDispatcher::new(
        &state.event_bus,
        Arc::clone(&sessions),
    );
    crate::supervisor_actor::spawn_named("openuds-events", async move {
        event_dispatcher.run().await;
    });

    // Start stream manager (for touch/judge/log streams).  Held alive by the
    // log broker task below (and by any future delivery call sites).
    let stream_manager = Arc::new(crate::openuds::streams::StreamManager::new(
        Arc::clone(&sessions),
    ));
    // 注册全局引用，供生产 touches/judges 投递（session_telemetry 热路径）。
    crate::openuds::set_stream_manager(Arc::clone(&stream_manager));

    // Log-stream broker: forwards formatted server log lines from the tracing
    // layer to sessions subscribed to "logs".
    if let Some(log_rx) = crate::logging::take_openuds_log_rx() {
        let log_stream_manager = Arc::clone(&stream_manager);
        crate::supervisor_actor::spawn_named("openuds-logs", async move {
            let mut rx = log_rx;
            while let Some(entry) = rx.recv().await {
                log_stream_manager.deliver_logs(entry).await;
            }
        });
    }

    // Start heartbeat
    let heartbeat_sessions = Arc::clone(&sessions);
    let heartbeat_state = Arc::clone(&state);
    crate::supervisor_actor::spawn_named("openuds-heartbeat", async move {
        loop {
            tokio::time::sleep(heartbeat_interval).await;
            deliver_heartbeat(&heartbeat_sessions, &heartbeat_state).await;
        }
    });

    // Accept loop
    crate::supervisor_actor::spawn_named("openuds-accept", async move {
        loop {
            // Check if we've reached the max connection limit
            {
                let session_count = sessions.read().await.len();
                if session_count >= max_connections {
                    match listener.accept().await {
                        Ok((mut stream, _)) => {
                            let reject = build_auth_error_response(
                                "max connections reached",
                            );
                            let _ = protocol::write_frame_async(&mut stream, &reject).await;
                        }
                        Err(e) => {
                            tracing::warn!("OpenUDS accept error (full): {e}");
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            }

            match listener.accept().await {
                Ok((stream, _addr)) => {
                    let (reader, writer) = stream.into_split();
                    let session_state = Arc::clone(&sessions);
                    let state_clone = Arc::clone(&state);
                    let auth_state_clone = Arc::clone(&auth_state);

                    crate::supervisor_actor::spawn_named(
                        "openuds-session",
                        handle_session(
                            reader,
                            writer,
                            session_state,
                            state_clone,
                            auth_state_clone,
                            send_buffer_size,
                            use_token_mode,
                        ),
                    );
                }
                Err(e) => {
                    tracing::warn!("OpenUDS accept error: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    });
}

/// Handle a single UDS client connection.
async fn handle_session(
    mut read_half: tokio::net::unix::OwnedReadHalf,
    write_half: tokio::net::unix::OwnedWriteHalf,
    sessions: Arc<RwLock<HashMap<Uuid, Arc<Session>>>>,
    state: Arc<PlusServerState>,
    auth_state: Arc<crate::openuds::auth::AuthState>,
    send_buffer_size: usize,
    use_token_mode: bool,
) {
    // Create session with write half
    let (session, rx) = Session::new(send_buffer_size);
    let session = Arc::new(session);
    let session_id = session.id;

    // Register session
    sessions.write().await.insert(session_id, Arc::clone(&session));

    // Spawn writer task using the write half
    crate::supervisor_actor::spawn_named(
        format!("openuds-writer-{session_id}"),
        openuds_session::session_writer(write_half, rx),
    );

    let read_result: Result<(), String> = async {
        let mut first_frame = true;
        loop {
            let frame = if first_frame {
                first_frame = false;
                // An unauthenticated connection must not occupy a slot forever.
                match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    protocol::read_frame_async(&mut read_half),
                )
                .await
                {
                    Ok(result) => result.map_err(|e| format!("read error: {e}"))?,
                    Err(_) => {
                        return Err("first frame timed out".to_string());
                    }
                }
            } else {
                protocol::read_frame_async(&mut read_half)
                    .await
                    .map_err(|e| format!("read error: {e}"))?
            };

            // Check authentication
            if !session.is_authenticated() {
                handle_auth_frame(
                    &session,
                    &frame,
                    &auth_state,
                    use_token_mode,
                )
                .await?;
                continue;
            }

            // Handle authenticated commands
            handle_command_frame(
                &session,
                &frame,
                &state,
            )
            .await;
        }
    }
    .await;

    // Session ended — cleanup
    if let Err(e) = &read_result {
        tracing::debug!("OpenUDS session {session_id} ended: {e}");
    }
    sessions.write().await.remove(&session_id);
}

/// Handle an authentication frame from a pending session.
async fn handle_auth_frame(
    session: &Session,
    frame: &Value,
    auth_state: &Arc<crate::openuds::auth::AuthState>,
    use_token_mode: bool,
) -> Result<(), String> {
    let msg_type = frame
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing type field".to_string())?;

    if msg_type != "authenticate" {
        let err = build_auth_error_response("authentication required");
        let _ = session.send(err).await;
        return Err("authentication required".to_string());
    }

    if use_token_mode {
        // Token mode
        let token = frame
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing token field".to_string())?;

        if !auth_state.validate_token(token) {
            let err = build_auth_error_response("invalid token");
            let _ = session.send(err).await;
            return Err("invalid token".to_string());
        }

        // Authenticated!
        session.set_authenticated();
        let session_id = session.id.to_string();
        let resp = build_authenticated_response(&session_id, env!("CARGO_PKG_VERSION"));
        let _ = session.send(resp).await;
        Ok(())
    } else {
        // No token configured: the Unix socket's filesystem permissions
        // (mode 660) already isolate access, so authenticate directly.
        session.set_authenticated();
        let session_id = session.id.to_string();
        let resp = build_authenticated_response(&session_id, env!("CARGO_PKG_VERSION"));
        let _ = session.send(resp).await;
        Ok(())
    }
}

/// Handle an authenticated command frame.
async fn handle_command_frame(
    session: &Session,
    frame: &Value,
    state: &Arc<PlusServerState>,
) {
    let msg_type = frame
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");

    match msg_type {
        "command" | "request" | "" => {
            let command = frame
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            let params = frame.get("params").unwrap_or(&Value::Null);
            let req_id = frame.get("id").and_then(Value::as_str);

            if command.is_empty() {
                let err = Session::error_response(req_id, "MISSING_COMMAND", "command field required");
                let _ = session.send(err).await;
                return;
            }

            let response = crate::openuds::dispatch::dispatch_command(
                session,
                command,
                params,
                req_id,
                state,
            )
            .await;

            let _ = session.send(response).await;
        }
        "subscribe" => {
            let event_types: Vec<String> = frame
                .get("event_types")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            session.add_subscriptions(&event_types);

            let resp = serde_json::json!({
                "type": "subscribed",
                "active": event_types,
            });
            let _ = session.send(resp).await;
        }
        "unsubscribe" => {
            let event_types: Vec<String> = frame
                .get("event_types")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            session.remove_subscriptions(&event_types);

            let resp = serde_json::json!({
                "type": "unsubscribed",
                "removed": event_types,
            });
            let _ = session.send(resp).await;
        }
        "subscribe_stream" => {
            let stream = frame
                .get("stream")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            session.add_stream_subscriptions(std::slice::from_ref(&stream));

            let resp = serde_json::json!({
                "type": "stream_subscribed",
                "stream": stream,
            });
            let _ = session.send(resp).await;
        }
        "ping" => {
            let resp = serde_json::json!({"type": "pong"});
            let _ = session.send(resp).await;
        }
        _ => {
            let err = Session::error_response(None, "UNKNOWN_TYPE", &format!("unknown message type: {msg_type}"));
            let _ = session.send(err).await;
        }
    }
}

/// Deliver a heartbeat event to all authenticated sessions.
async fn deliver_heartbeat(
    sessions: &Arc<RwLock<HashMap<Uuid, Arc<Session>>>>,
    state: &PlusServerState,
) {
    let user_count = state.users.read().await.values().filter(|u| u.id > 0).count();
    let room_count = state.rooms.read().await.len();
    let session_count = state.sessions.read().await.len();

    let data = serde_json::json!({
        "users": user_count,
        "rooms": room_count,
        "sessions": session_count,
    });

    let event = Session::event_response("server.heartbeat", data);
    let targets: Vec<std::sync::Arc<Session>> = {
        let guard = sessions.read().await;
        guard
            .values()
            .filter(|session| session.is_authenticated())
            .cloned()
            .collect()
    };
    for session in targets {
        let _ = session.try_send(event.clone());
    }
}

/// Clean up the UDS socket file on shutdown.
pub async fn cleanup(socket_path: &str) {
    let _ = tokio::fs::remove_file(socket_path).await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixListener as StdUnixListener;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "pmp-openuds-{label}-{}",
                Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn temp_socket_path_stays_in_socket_directory_and_is_unique() {
        let target = Path::new("/run/pmp/openuds.sock");
        let first = temp_socket_path(target, 123, "aaaaaaaa");
        let second = temp_socket_path(target, 123, "bbbbbbbb");

        assert_eq!(first.parent(), target.parent());
        assert_ne!(first, second);
        assert!(first
            .to_string_lossy()
            .ends_with("openuds.sock.tmp.123.aaaaaaaa"));
    }

    #[tokio::test]
    async fn publish_refuses_regular_file_target_and_keeps_both_files() {
        let dir = TempDir::new("reject");
        let target = dir.join("openuds.sock");
        let temp = temp_socket_path(&target, 42, "test");
        std::fs::write(&target, b"keep me").unwrap();
        std::fs::write(&temp, b"staged").unwrap();

        let err = publish_socket(&temp, &target).await.unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        assert_eq!(std::fs::read(&temp).unwrap(), b"staged");
    }

    #[tokio::test]
    async fn publish_refuses_symlink_target() {
        let dir = TempDir::new("symlink");
        let target = dir.join("openuds.sock");
        let planted = dir.join("planted");
        let temp = temp_socket_path(&target, 42, "test");
        std::fs::write(&planted, b"keep me").unwrap();
        std::os::unix::fs::symlink(&planted, &target).unwrap();
        std::fs::write(&temp, b"staged").unwrap();

        let err = publish_socket(&temp, &target).await.unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&planted).unwrap(), b"keep me");
        assert!(std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[tokio::test]
    async fn publish_replaces_stale_socket() {
        let dir = TempDir::new("replace");
        let target = dir.join("openuds.sock");
        let temp = temp_socket_path(&target, 42, "test");

        // Dropping a std listener leaves the socket filesystem entry behind.
        drop(StdUnixListener::bind(&target).unwrap());
        drop(StdUnixListener::bind(&temp).unwrap());

        publish_socket(&temp, &target).await.unwrap();

        assert!(std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_socket());
        assert!(!temp.exists(), "temporary socket must be moved to target");
    }

    #[tokio::test]
    async fn publish_installs_socket_when_target_is_absent() {
        let dir = TempDir::new("install");
        let target = dir.join("openuds.sock");
        let temp = temp_socket_path(&target, 42, "test");
        drop(StdUnixListener::bind(&temp).unwrap());

        publish_socket(&temp, &target).await.unwrap();

        assert!(std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_socket());
        assert!(!temp.exists());
    }
}
