//! Frame encoding and decoding for the local control channel.
//!
//! Frame format:
//!
//! ```text
//! ┌───────────────┬──────────────────────────────┐
//! │  payload_len  │        payload (JSON)        │
//! │  (4 bytes BE) │     (payload_len bytes)      │
//! └───────────────┴──────────────────────────────┘
//! ```
//!
//! - `payload_len`: `u32` in big-endian byte order.
//! - `payload`: UTF-8 JSON object.
//! - Maximum payload: 256 KiB; a larger prefix is rejected before the payload
//!   is read.
//!
//! Requests look like `{"id": 1, "method": "server.status", "args": []}` and
//! responses like `{"id": 1, "ok": true, "result": {...}}` or
//! `{"id": 1, "ok": false, "error": {"code": "...", "message": "..."}}`. The
//! `id` is echoed unchanged so a client can match a response to its request.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum accepted frame payload: 256 KiB.
pub const MAX_FRAME_SIZE: usize = 256 * 1024;

const LENGTH_PREFIX_SIZE: usize = 4;

/// Errors produced while encoding or decoding a control channel frame.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    /// A frame is larger than [`MAX_FRAME_SIZE`].
    #[error("frame of {size} bytes exceeds the {max} byte limit")]
    FrameTooLarge { size: usize, max: usize },
    /// The peer closed the connection in the middle of a frame.
    #[error("frame ended before its declared length")]
    Truncated,
    /// The payload (or a value being encoded) is not valid JSON.
    #[error("invalid JSON frame: {0}")]
    Json(#[from] serde_json::Error),
    /// Any other I/O failure.
    #[error("control channel I/O error: {0}")]
    Io(#[from] io::Error),
    /// A response envelope is structurally inconsistent.
    #[error("invalid control channel response: {0}")]
    InvalidResponse(String),
}

/// A request sent to the local control channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Client-chosen request identifier, echoed in the response.
    #[serde(default)]
    pub id: Value,
    /// Read-only method name, for example `server.status`.
    pub method: String,
    /// Positional JSON arguments.
    #[serde(default)]
    pub args: Vec<Value>,
}

impl Request {
    /// Build a request with the given identifier, method and arguments.
    pub fn new(id: Value, method: impl Into<String>, args: Vec<Value>) -> Self {
        Self {
            id,
            method: method.into(),
            args,
        }
    }
}

/// A response returned by the local control channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Identifier copied from the request.
    pub id: Value,
    /// Whether the request produced a result.
    pub ok: bool,
    /// Method result on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Failure envelope on error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ResponseError>,
}

impl Response {
    /// Build a success response.
    pub fn success(id: Value, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Build an error response.
    pub fn failure(id: Value, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(ResponseError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

/// Machine-readable error payload carried by a failed [`Response`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseError {
    /// Stable error code such as `unknown_method` or `bad_request`.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
}

fn map_read_error(error: io::Error) -> ProtocolError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        ProtocolError::Truncated
    } else {
        ProtocolError::Io(error)
    }
}

/// Encode a JSON value as a length-prefixed frame.
pub fn encode_frame(value: &Value) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge {
            size: payload.len(),
            max: MAX_FRAME_SIZE,
        });
    }
    let mut frame = Vec::with_capacity(LENGTH_PREFIX_SIZE + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Read one length-prefixed JSON frame from `reader`.
pub async fn read_frame<R>(reader: &mut R) -> Result<Value, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; LENGTH_PREFIX_SIZE];
    reader
        .read_exact(&mut header)
        .await
        .map_err(map_read_error)?;
    let size = u32::from_be_bytes(header) as usize;
    if size > MAX_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge {
            size,
            max: MAX_FRAME_SIZE,
        });
    }
    let mut payload = vec![0u8; size];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(map_read_error)?;
    serde_json::from_slice(&payload).map_err(ProtocolError::Json)
}

/// Write one length-prefixed JSON frame to `writer`.
pub async fn write_frame<W>(writer: &mut W, value: &Value) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode_frame(value)?;
    writer.write_all(&frame).await.map_err(ProtocolError::Io)?;
    writer.flush().await.map_err(ProtocolError::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn frame_round_trip_preserves_the_json_value() {
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
        let value = json!({"id": 7, "ok": true, "result": {"rooms": []}, "note": "round trip"});
        write_frame(&mut writer, &value)
            .await
            .expect("write succeeds");
        let decoded = read_frame(&mut reader).await.expect("read succeeds");
        assert_eq!(decoded, value);
    }

    #[test]
    fn oversize_frame_is_rejected_before_encoding() {
        let value = json!({"blob": "x".repeat(MAX_FRAME_SIZE)});
        let error = encode_frame(&value).expect_err("oversize payload must be rejected");
        match error {
            ProtocolError::FrameTooLarge { size, max } => {
                assert!(size > MAX_FRAME_SIZE);
                assert_eq!(max, MAX_FRAME_SIZE);
            }
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn oversize_length_prefix_is_rejected_before_reading_the_payload() {
        // Only the prefix is sent: the reader must refuse the declared size
        // instead of allocating or waiting for the payload.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let declared = (MAX_FRAME_SIZE as u32) + 1;
        writer
            .write_all(&declared.to_be_bytes())
            .await
            .expect("write prefix");
        let error = read_frame(&mut reader)
            .await
            .expect_err("oversize prefix must be rejected");
        match error {
            ProtocolError::FrameTooLarge { size, max } => {
                assert_eq!(size, MAX_FRAME_SIZE + 1);
                assert_eq!(max, MAX_FRAME_SIZE);
            }
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn truncated_frame_is_reported() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer
            .write_all(&10u32.to_be_bytes())
            .await
            .expect("write prefix");
        writer
            .write_all(b"abc")
            .await
            .expect("write partial payload");
        drop(writer);
        let error = read_frame(&mut reader)
            .await
            .expect_err("truncated payload must be rejected");
        assert!(matches!(error, ProtocolError::Truncated), "got {error:?}");
    }

    #[tokio::test]
    async fn truncated_length_prefix_is_reported() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer
            .write_all(&[0u8, 0])
            .await
            .expect("write partial prefix");
        drop(writer);
        let error = read_frame(&mut reader)
            .await
            .expect_err("truncated prefix must be rejected");
        assert!(matches!(error, ProtocolError::Truncated), "got {error:?}");
    }

    #[tokio::test]
    async fn invalid_json_payload_is_reported() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let payload = b"not json";
        writer
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .expect("write prefix");
        writer.write_all(payload).await.expect("write payload");
        drop(writer);
        let error = read_frame(&mut reader)
            .await
            .expect_err("invalid JSON must be rejected");
        assert!(matches!(error, ProtocolError::Json(_)), "got {error:?}");
    }

    #[test]
    fn request_and_response_serialize_to_the_documented_shape() {
        let request = Request::new(json!(3), "server.status", Vec::new());
        let encoded = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(
            encoded,
            json!({"id": 3, "method": "server.status", "args": []})
        );

        let success = Response::success(json!(3), json!({"running": true}));
        assert_eq!(
            serde_json::to_value(&success).expect("response serializes"),
            json!({"id": 3, "ok": true, "result": {"running": true}})
        );

        let failure = Response::failure(json!(3), "unknown_method", "no such method");
        assert_eq!(
            serde_json::to_value(&failure).expect("response serializes"),
            json!({
                "id": 3,
                "ok": false,
                "error": {"code": "unknown_method", "message": "no such method"}
            })
        );

        let bare: Request =
            serde_json::from_value(json!({"method": "server.status"})).expect("args default");
        assert_eq!(bare.id, Value::Null);
        assert!(bare.args.is_empty());
    }
}
