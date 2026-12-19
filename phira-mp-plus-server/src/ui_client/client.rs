//! OpenUDS client: framing, authentication, requests and event/log streams.

use crate::openuds::protocol;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;

/// Upper bound for events queued while a request is in flight.
const EVENT_QUEUE: usize = 1024;

/// Client-side failures.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot connect to OpenUDS socket {path}: {source}")]
    Connect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("OpenUDS authentication failed: {0}")]
    Auth(String),
    #[error("OpenUDS protocol error: {0}")]
    Protocol(String),
    #[error("OpenUDS request failed ({code}): {message}")]
    Remote { code: String, message: String },
    #[error("OpenUDS connection closed")]
    Closed,
}

impl From<protocol::ProtocolError> for ClientError {
    fn from(error: protocol::ProtocolError) -> Self {
        Self::Protocol(error.to_string())
    }
}

/// Connected OpenUDS client.
///
/// A background task reads frames from the socket and forwards them to an
/// in-process queue, so cancelling an await never leaves a half-read frame on
/// the wire and event notifications are never lost while a request is in
/// flight.
pub struct OpenUdsClient {
    writer: OwnedWriteHalf,
    frames: mpsc::Receiver<Value>,
    pending: VecDeque<Value>,
    next_id: u64,
    reader_task: tokio::task::JoinHandle<()>,
}

impl Drop for OpenUdsClient {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

impl OpenUdsClient {
    /// Connect to the OpenUDS socket at `path` and authenticate.
    ///
    /// `token` selects token mode; `None` (or an empty token) uses direct
    /// same-uid mode.
    pub async fn connect(path: &Path, token: Option<&str>) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| ClientError::Connect {
                path: path.to_path_buf(),
                source,
            })?;
        let (mut reader, writer) = stream.into_split();
        let (tx, frames) = mpsc::channel::<Value>(EVENT_QUEUE);
        let reader_task = tokio::spawn(async move {
            while let Ok(frame) = protocol::read_frame_async(&mut reader).await {
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            writer,
            frames,
            pending: VecDeque::new(),
            next_id: 1,
            reader_task,
        };
        client.authenticate(token).await?;
        Ok(client)
    }

    async fn send(&mut self, frame: &Value) -> Result<(), ClientError> {
        protocol::write_frame_async(&mut self.writer, frame)
            .await
            .map_err(ClientError::from)
    }

    fn queue_event(&mut self, frame: Value) {
        if self.pending.len() >= EVENT_QUEUE {
            self.pending.pop_front();
        }
        self.pending.push_back(frame);
    }

    async fn authenticate(&mut self, token: Option<&str>) -> Result<(), ClientError> {
        let frame = match token {
            Some(token) if !token.is_empty() => json!({"type": "authenticate", "token": token}),
            _ => json!({"type": "authenticate"}),
        };
        self.send(&frame).await?;
        loop {
            let reply = self.frames.recv().await.ok_or(ClientError::Closed)?;
            match reply.get("type").and_then(Value::as_str) {
                Some("authenticated") => return Ok(()),
                Some("auth_error") => {
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("authentication rejected")
                        .to_string();
                    return Err(ClientError::Auth(message));
                }
                Some("heartbeat") => {}
                Some("event") | Some("stream") => self.queue_event(reply),
                _ => {}
            }
        }
    }

    /// Send a command and wait for the response carrying the same request id.
    ///
    /// Event/stream frames that arrive while waiting are queued for
    /// [`Self::next_event`] so no notification is lost.
    pub async fn request(&mut self, command: &str, params: Value) -> Result<Value, ClientError> {
        let id = format!("pmp-{}", self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        self.send(&json!({
            "type": "command",
            "id": id,
            "command": command,
            "params": params,
        }))
        .await?;
        loop {
            let frame = self.frames.recv().await.ok_or(ClientError::Closed)?;
            match frame.get("type").and_then(Value::as_str) {
                Some("response") => {
                    if frame.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                        continue;
                    }
                    if frame.get("ok").and_then(Value::as_bool) == Some(true) {
                        return Ok(frame.get("data").cloned().unwrap_or(Value::Null));
                    }
                    let error = frame.get("error");
                    let code = error
                        .and_then(|value| value.get("code"))
                        .and_then(Value::as_str)
                        .unwrap_or("ERROR")
                        .to_string();
                    let message = error
                        .and_then(|value| value.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("request failed")
                        .to_string();
                    return Err(ClientError::Remote { code, message });
                }
                Some("event") | Some("stream") => self.queue_event(frame),
                _ => {}
            }
        }
    }

    /// Wait for the next event or stream frame (heartbeats are skipped).
    ///
    /// Frames queued while a request was in flight are returned first.
    pub async fn next_event(&mut self) -> Result<Value, ClientError> {
        loop {
            let frame = match self.pending.pop_front() {
                Some(frame) => frame,
                None => self.frames.recv().await.ok_or(ClientError::Closed)?,
            };
            match frame.get("type").and_then(Value::as_str) {
                Some("heartbeat") => continue,
                Some("event") | Some("stream") => return Ok(frame),
                _ => continue,
            }
        }
    }

    /// Non-blocking poll for the next event or stream frame.
    ///
    /// Returns `Ok(None)` when no frame is buffered yet, so a TUI loop can
    /// interleave socket events with terminal input. Heartbeats are skipped.
    pub fn try_next_event(&mut self) -> Result<Option<Value>, ClientError> {
        loop {
            let frame = match self.pending.pop_front() {
                Some(frame) => frame,
                None => match self.frames.try_recv() {
                    Ok(frame) => frame,
                    Err(TryRecvError::Empty) => return Ok(None),
                    Err(TryRecvError::Disconnected) => return Err(ClientError::Closed),
                },
            };
            match frame.get("type").and_then(Value::as_str) {
                Some("heartbeat") => continue,
                Some("event") | Some("stream") => return Ok(Some(frame)),
                _ => continue,
            }
        }
    }

    /// Subscribe to the `logs` stream (server log lines).
    pub async fn subscribe_logs(&mut self) -> Result<(), ClientError> {
        self.send(&json!({"type": "subscribe_stream", "stream": "logs"}))
            .await?;
        self.wait_for_type("stream_subscribed").await?;
        Ok(())
    }

    /// Subscribe to the given `MpEvent` type names.
    pub async fn subscribe_events(&mut self, event_types: &[&str]) -> Result<(), ClientError> {
        self.send(&json!({"type": "subscribe", "event_types": event_types}))
            .await?;
        self.wait_for_type("subscribed").await?;
        Ok(())
    }

    async fn wait_for_type(&mut self, wanted: &str) -> Result<Value, ClientError> {
        loop {
            let frame = self.frames.recv().await.ok_or(ClientError::Closed)?;
            match frame.get("type").and_then(Value::as_str) {
                Some(kind) if kind == wanted => return Ok(frame),
                Some("event") | Some("stream") => self.queue_event(frame),
                Some("heartbeat") => {}
                _ => {}
            }
        }
    }

    /// `server.status` query.
    pub async fn server_status(&mut self) -> Result<Value, ClientError> {
        self.request("server.status", json!({})).await
    }

    /// `room.list` query.
    pub async fn room_list(&mut self) -> Result<Value, ClientError> {
        self.request("room.list", json!({})).await
    }

    /// `users.list` query.
    pub async fn users_list(&mut self) -> Result<Value, ClientError> {
        self.request("users.list", json!({})).await
    }

    /// `logs.history` query.
    pub async fn logs_history(&mut self, limit: usize) -> Result<Value, ClientError> {
        self.request("logs.history", json!({ "limit": limit }))
            .await
    }

    /// Execute an administrative console command through `cli.execute`.
    pub async fn exec(&mut self, command: &str) -> Result<Vec<String>, ClientError> {
        let data = self
            .request("cli.execute", json!({ "command": command }))
            .await?;
        Ok(data
            .get("output")
            .and_then(Value::as_array)
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openuds::protocol;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    fn temp_socket(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pmp-client-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod test directory");
        dir.join("pmp.sock")
    }

    /// Minimal OpenUDS stand-in: accepts one connection, authenticates, and
    /// responds to `server.status` / `logs.history`.
    async fn stub_server(path: PathBuf) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&path).expect("bind stub socket");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            loop {
                let Ok(frame) = protocol::read_frame_async(&mut stream).await else {
                    break;
                };
                match frame.get("type").and_then(Value::as_str) {
                    Some("authenticate") => {
                        let reply = json!({"type": "authenticated", "session_id": "test"});
                        let _ = protocol::write_frame_async(&mut stream, &reply).await;
                    }
                    Some("command") => {
                        let id = frame.get("id").cloned().unwrap_or(Value::Null);
                        let command = frame.get("command").and_then(Value::as_str).unwrap_or("");
                        let data = match command {
                            "server.status" => json!({"running": true}),
                            "logs.history" => json!({"entries": [], "lines": []}),
                            _ => json!({}),
                        };
                        let reply = json!({"type": "response", "id": id, "ok": true, "data": data});
                        let _ = protocol::write_frame_async(&mut stream, &reply).await;
                    }
                    _ => {}
                }
            }
        })
    }

    #[tokio::test]
    async fn client_request_round_trip_and_missing_socket_error() {
        let path = temp_socket("roundtrip");
        let server = stub_server(path.clone()).await;
        let mut client = OpenUdsClient::connect(&path, None).await.expect("connect");
        let status = client.server_status().await.expect("status");
        assert_eq!(status["running"], json!(true));
        let history = client.logs_history(5).await.expect("history");
        assert!(history["entries"].is_array());
        drop(client);
        server.abort();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        let missing = temp_socket("missing");
        let error = match OpenUdsClient::connect(&missing, None).await {
            Ok(_) => panic!("missing socket must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, ClientError::Connect { .. }),
            "unexpected error: {error}"
        );
        let _ = std::fs::remove_dir_all(missing.parent().unwrap());
    }

    #[tokio::test]
    async fn multiple_clients_share_broadcasts_and_one_detach_does_not_affect_others() {
        let path = temp_socket("multiclient");
        let listener = UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            // Handshake one client at a time (auth + logs subscription).
            async fn handshake(stream: &mut tokio::net::UnixStream) {
                loop {
                    let frame = protocol::read_frame_async(stream).await.expect("frame");
                    match frame.get("type").and_then(Value::as_str) {
                        Some("authenticate") => {
                            let reply = json!({"type": "authenticated", "session_id": "test"});
                            protocol::write_frame_async(stream, &reply).await.unwrap();
                        }
                        Some("subscribe_stream") => {
                            let reply = json!({"type": "stream_subscribed", "stream": "logs"});
                            protocol::write_frame_async(stream, &reply).await.unwrap();
                            break;
                        }
                        _ => {}
                    }
                }
            }

            let (mut first, _) = listener.accept().await.expect("accept first");
            handshake(&mut first).await;
            let (mut second, _) = listener.accept().await.expect("accept second");
            handshake(&mut second).await;

            let broadcast = |line: &str| {
                json!({
                    "type": "stream",
                    "stream": "logs",
                    "user_id": 0,
                    "frames": {"seq": 1, "line": line},
                })
            };
            protocol::write_frame_async(&mut first, &broadcast("shared line"))
                .await
                .unwrap();
            protocol::write_frame_async(&mut second, &broadcast("shared line"))
                .await
                .unwrap();
            // Give the first client time to detach, then keep broadcasting to
            // the second: one viewer leaving must not disturb the other.
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let _ = protocol::write_frame_async(&mut second, &broadcast("second line")).await;
        });

        let mut first = OpenUdsClient::connect(&path, None)
            .await
            .expect("first connect");
        first.subscribe_logs().await.expect("first subscribe");
        let mut second = OpenUdsClient::connect(&path, None)
            .await
            .expect("second connect");
        second.subscribe_logs().await.expect("second subscribe");

        let first_frame = first.next_event().await.expect("first event");
        assert_eq!(log_line(&first_frame), Some("shared line"));
        drop(first);
        let second_frame = second.next_event().await.expect("second event");
        assert_eq!(log_line(&second_frame), Some("shared line"));
        let next_frame = second.next_event().await.expect("second broadcast");
        assert_eq!(log_line(&next_frame), Some("second line"));

        server.abort();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn log_line(frame: &Value) -> Option<&str> {
        frame
            .get("frames")
            .and_then(|frames| frames.get("line"))
            .and_then(Value::as_str)
    }

    #[tokio::test]
    async fn auth_error_is_reported() {
        let path = temp_socket("auth");
        let listener = UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let _ = protocol::read_frame_async(&mut stream).await;
            let reply = json!({"type": "auth_error", "message": "invalid token"});
            let _ = protocol::write_frame_async(&mut stream, &reply).await;
        });
        let error = match OpenUdsClient::connect(&path, Some("wrong")).await {
            Ok(_) => panic!("bad token must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, ClientError::Auth(_)),
            "unexpected error: {error}"
        );
        server.abort();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
