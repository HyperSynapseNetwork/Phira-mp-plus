//! Per-connection session handling for OpenUDS.
//!
//! Each connected client gets a `Session` that manages:
//! - Authentication state machine (Pending -> Authenticated -> Active)
//! - Event subscription list
//! - Frame send channel with backpressure
//!
//! Fields use interior mutability so the Session can be shared via Arc<Session>
//! across the reader, writer, and event dispatch tasks.

use crate::openuds::protocol;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use uuid::Uuid;

/// A connected OpenUDS client session.
///
/// All mutable fields use interior mutability so the Session can be
/// behind an `Arc<Session>` and accessed from multiple tasks simultaneously.
pub struct Session {
    /// Unique session identifier.
    pub id: Uuid,
    /// Whether the session has completed authentication.
    authenticated: AtomicBool,
    /// Sender for outgoing frames. Used by dispatch/events/streams to push
    /// responses back to the client.
    pub tx: mpsc::Sender<Value>,
    /// Subscribed event types (e.g., "room.*", "user.online").
    subscriptions: RwLock<HashSet<String>>,
    /// Subscribed data streams (e.g., "touches", "judges").
    stream_subscriptions: RwLock<HashSet<String>>,
    /// Whether this session is for a toolbar/bot connection.
    pub is_bot: AtomicBool,
}

impl Session {
    pub fn new(send_buffer: usize) -> (Self, mpsc::Receiver<Value>) {
        let (tx, rx) = mpsc::channel(send_buffer.max(64));
        let id = Uuid::new_v4();

        (
            Self {
                id,
                authenticated: AtomicBool::new(false),
                tx,
                subscriptions: RwLock::new(HashSet::new()),
                stream_subscriptions: RwLock::new(HashSet::new()),
                is_bot: AtomicBool::new(false),
            },
            rx,
        )
    }

    /// Check if the session is authenticated.
    pub fn is_authenticated(&self) -> bool {
        self.authenticated.load(Ordering::Acquire)
    }

    /// Mark session as authenticated.
    pub fn set_authenticated(&self) {
        self.authenticated.store(true, Ordering::Release);
    }

    /// Check if this session subscribes to a given event type.
    ///
    /// Supports wildcard matching: `room.*` matches `room.created`, `room.joined`, etc.
    pub fn subscribes_to(&self, event_type: &str) -> bool {
        let Ok(subscriptions) = self.subscriptions.read() else {
            return false;
        };
        if subscriptions.contains("*") || subscriptions.contains(event_type) {
            return true;
        }
        // Check wildcard patterns: "room.*" matches "room.created"
        for pattern in subscriptions.iter() {
            if let Some(prefix) = pattern.strip_suffix(".*") {
                if event_type.starts_with(prefix)
                    && (event_type.len() == prefix.len()
                        || event_type.as_bytes().get(prefix.len()) == Some(&b'.'))
                {
                    return true;
                }
            }
        }
        false
    }

    /// Check if this session subscribes to a given stream.
    pub fn subscribes_to_stream(&self, stream: &str) -> bool {
        self.stream_subscriptions
            .read()
            .map(|s| s.contains(stream))
            .unwrap_or(false)
    }

    /// Add event type subscriptions.
    pub fn add_subscriptions(&self, types: &[String]) {
        if let Ok(mut subscriptions) = self.subscriptions.write() {
            for t in types {
                subscriptions.insert(t.clone());
            }
        }
    }

    /// Remove event type subscriptions.
    pub fn remove_subscriptions(&self, types: &[String]) {
        if let Ok(mut subscriptions) = self.subscriptions.write() {
            for t in types {
                subscriptions.remove(t);
            }
        }
    }

    /// Add stream subscriptions.
    pub fn add_stream_subscriptions(&self, streams: &[String]) {
        if let Ok(mut subs) = self.stream_subscriptions.write() {
            for s in streams {
                subs.insert(s.clone());
            }
        }
    }

    /// Remove stream subscriptions.
    pub fn remove_stream_subscriptions(&self, streams: &[String]) {
        if let Ok(mut subs) = self.stream_subscriptions.write() {
            for s in streams {
                subs.remove(s);
            }
        }
    }

    /// Send a frame to the client. Returns false if the send channel is closed.
    pub async fn send(&self, value: Value) -> bool {
        self.tx.send(value).await.is_ok()
    }

    /// Non-blocking delivery for broadcast/event subscribers. A slow consumer is
    /// dropped instead of holding the sessions lock or back-pressuring the
    /// dispatcher.
    pub fn try_send(&self, value: Value) -> bool {
        self.tx.try_send(value).is_ok()
    }

    /// Build a standardized error response.
    pub fn error_response(id: Option<&str>, code: &str, message: &str) -> Value {
        let mut resp = serde_json::json!({
            "type": "response",
            "ok": false,
            "error": {
                "code": code,
                "message": message,
            }
        });
        if let Some(req_id) = id {
            resp["id"] = serde_json::json!(req_id);
        }
        resp
    }

    /// Build a standardized success response.
    pub fn success_response(id: Option<&str>, data: Value) -> Value {
        let mut resp = serde_json::json!({
            "type": "response",
            "ok": true,
            "data": data,
        });
        if let Some(req_id) = id {
            resp["id"] = serde_json::json!(req_id);
        }
        resp
    }

    /// Build a standardized event frame.
    pub fn event_response(event_type: &str, data: Value) -> Value {
        let event_id = Uuid::new_v4().to_string();
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        serde_json::json!({
            "type": "event",
            "event_type": event_type,
            "data": data,
            "event_id": event_id,
            "timestamp": timestamp,
        })
    }

    /// Build a stream frame.
    pub fn stream_response(stream: &str, user_id: i32, frames: Value) -> Value {
        serde_json::json!({
            "type": "stream",
            "stream": stream,
            "user_id": user_id,
            "frames": frames,
        })
    }
}

/// Writer task: reads from the mpsc receiver and writes frames to the UDS stream.
///
/// A frame that exceeds the protocol limit is reported back to the requesting
/// client as a `RESPONSE_TOO_LARGE` error carrying the original request id.
/// Dropping it silently would leave the client waiting for a response that can
/// never arrive.
pub async fn session_writer<W>(mut write_half: W, mut rx: mpsc::Receiver<Value>)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while let Some(value) = rx.recv().await {
        let Some(buf) = encode_outbound_frame(&value) else {
            continue;
        };
        if let Err(e) = write_half.write_all(&buf).await {
            tracing::debug!("session_writer: write error: {e}");
            break;
        }
        if let Err(e) = write_half.flush().await {
            tracing::debug!("session_writer: flush error: {e}");
            break;
        }
    }
}

/// Encode an outbound frame, replacing an oversized payload with a correlated
/// error response.
///
/// Returns `None` when the frame cannot be encoded and no fallback frame can be
/// produced either; the writer then skips this frame and keeps the session
/// alive.
fn encode_outbound_frame(value: &Value) -> Option<Vec<u8>> {
    match protocol::encode(value) {
        Ok(buf) => Some(buf),
        Err(error) => {
            tracing::warn!("session_writer: encode error: {error}");
            let protocol::ProtocolError::PayloadTooLarge(_) = error else {
                return None;
            };
            let response = Session::error_response(
                value.get("id").and_then(Value::as_str),
                "RESPONSE_TOO_LARGE",
                "response exceeds the maximum frame size",
            );
            match protocol::encode(&response) {
                Ok(buf) => Some(buf),
                Err(fallback_error) => {
                    tracing::warn!(
                        "session_writer: oversized-response fallback failed: {fallback_error}"
                    );
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{encode_outbound_frame, Session};
    #[cfg(unix)]
    use super::session_writer;
    #[cfg(unix)]
    use crate::openuds::protocol;
    #[cfg(unix)]
    use serde_json::Value;
    #[cfg(unix)]
    use tokio::sync::mpsc;

    #[test]
    fn try_send_drops_when_channel_is_full() {
        let (session, _rx) = Session::new(1); // capacity is clamped to 64
        for _ in 0..64 {
            assert!(session.try_send(serde_json::json!(null)));
        }
        assert!(
            !session.try_send(serde_json::json!(null)),
            "a full channel must drop the event instead of blocking"
        );
    }

    #[test]
    fn oversized_frame_without_id_still_reports_error() {
        let oversized = "x".repeat(protocol::MAX_PAYLOAD_SIZE as usize + 1);
        let frame = serde_json::json!({"type": "event", "data": oversized});
        let buf = encode_outbound_frame(&frame).expect("fallback frame must be encodable");
        let payload: Value =
            serde_json::from_slice(&buf[4..]).expect("fallback frame payload is JSON");
        assert_eq!(payload["type"], "response");
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], "RESPONSE_TOO_LARGE");
        assert!(
            payload.get("id").is_none(),
            "a frame without a request id cannot echo one"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_response_reports_error_with_original_id() {
        use tokio::io::AsyncReadExt;

        async fn read_frame(stream: &mut tokio::net::UnixStream) -> Value {
            let mut length = [0u8; 4];
            stream
                .read_exact(&mut length)
                .await
                .expect("read frame length");
            let payload_len = u32::from_le_bytes(length) as usize;
            let mut payload = vec![0u8; payload_len];
            stream
                .read_exact(&mut payload)
                .await
                .expect("read frame payload");
            serde_json::from_slice(&payload).expect("frame payload is JSON")
        }

        let (mut client, server) = tokio::net::UnixStream::pair().expect("socket pair");
        let (_read_half, write_half) = server.into_split();
        let (tx, rx) = mpsc::channel(4);
        let writer = tokio::spawn(session_writer(write_half, rx));

        let oversized = "x".repeat(protocol::MAX_PAYLOAD_SIZE as usize + 1);
        tx.send(serde_json::json!({
            "type": "response",
            "id": "req-large",
            "ok": true,
            "data": oversized,
        }))
        .await
        .expect("queue oversized frame");

        let response = read_frame(&mut client).await;
        assert_eq!(response["type"], "response");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["code"], "RESPONSE_TOO_LARGE");
        assert_eq!(response["id"], "req-large");

        // The writer must stay usable after reporting the oversized frame.
        tx.send(
            serde_json::json!({"type": "response", "id": "req-small", "ok": true, "data": null}),
        )
        .await
        .expect("queue small frame");
        let response = read_frame(&mut client).await;
        assert_eq!(response["id"], "req-small");
        assert_eq!(response["ok"], true);

        drop(tx);
        writer.await.expect("writer task must not panic");
    }
}
