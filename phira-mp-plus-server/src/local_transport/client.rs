//! Client for the local control channel.
//!
//! `pmp ui` uses this client to send a read-only query and read the matching
//! response. Connections are request/response over the frame format documented
//! in [`super::protocol`]: the client writes one frame, then reads one frame and
//! verifies the echoed request id before using the result.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

use super::protocol::{self, ProtocolError, Request, Response};

/// Errors returned when talking to a local control channel.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// No socket file exists at the configured path.
    #[error(
        "control socket {path} does not exist; start the server with `pmp serve` \
         (or point PMP_CONTROL_SOCKET at the right socket)"
    )]
    NotFound { path: PathBuf },
    /// The socket exists but the filesystem denies access.
    #[error(
        "permission denied for control socket {path}; run `pmp ui` as the same user \
         that runs `pmp serve`"
    )]
    PermissionDenied { path: PathBuf },
    /// The socket file is stale: nothing is listening on it.
    #[error(
        "no server is listening on control socket {path}; the socket is stale, \
         restart `pmp serve`"
    )]
    NotListening { path: PathBuf },
    /// Any other connect failure.
    #[error("cannot connect to control socket {path}: {source}")]
    Connect { path: PathBuf, source: io::Error },
    /// A frame was invalid or a response envelope was malformed.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    /// The server answered with an error envelope.
    #[error("local control channel returned {code}: {message}")]
    Remote { code: String, message: String },
    /// The response id did not match the request id.
    #[error("local control channel response id mismatch (sent {sent}, received {received})")]
    IdMismatch { sent: Value, received: Value },
}

/// A connected read-only client for `pmp serve`.
pub struct ControlClient {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl ControlClient {
    /// Connect to the control socket at `path`.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let path = path.as_ref().to_path_buf();
        let stream = UnixStream::connect(&path)
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => ClientError::NotFound { path },
                io::ErrorKind::PermissionDenied => ClientError::PermissionDenied { path },
                io::ErrorKind::ConnectionRefused => ClientError::NotListening { path },
                _ => ClientError::Connect {
                    path,
                    source: error,
                },
            })?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader,
            writer,
            next_id: 1,
        })
    }

    /// Send one query and return its result.
    pub async fn request(&mut self, method: &str, args: &[Value]) -> Result<Value, ClientError> {
        let id = Value::from(self.next_id);
        self.next_id += 1;
        let request = Request::new(id.clone(), method, args.to_vec());
        let value = serde_json::to_value(&request).map_err(ProtocolError::Json)?;
        protocol::write_frame(&mut self.writer, &value).await?;

        let decoded = protocol::read_frame(&mut self.reader).await?;
        let response: Response = serde_json::from_value(decoded).map_err(ProtocolError::Json)?;
        if response.id != id {
            return Err(ClientError::IdMismatch {
                sent: id,
                received: response.id,
            });
        }
        if response.ok {
            return Ok(response.result.unwrap_or(Value::Null));
        }
        match response.error {
            Some(error) => Err(ClientError::Remote {
                code: error.code,
                message: error.message,
            }),
            None => Err(ClientError::Protocol(ProtocolError::InvalidResponse(
                "ok=false without an error object".to_string(),
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pmp-client-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        dir
    }

    #[tokio::test]
    async fn missing_socket_reports_an_actionable_error() {
        let dir = test_dir("missing");
        let path = dir.join("control.sock");
        let error = match ControlClient::connect(&path).await {
            Ok(_) => panic!("missing socket must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, ClientError::NotFound { .. }),
            "got {error:?}"
        );
        assert!(error.to_string().contains("pmp serve"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_socket_reports_that_no_server_is_listening() {
        let dir = test_dir("stale");
        let path = dir.join("control.sock");
        {
            let stale = tokio::net::UnixListener::bind(&path).expect("bind stale socket");
            drop(stale);
        }
        let error = match ControlClient::connect(&path).await {
            Ok(_) => panic!("stale socket must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, ClientError::NotListening { .. }),
            "got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_response_with_a_foreign_id_is_rejected() {
        let dir = test_dir("id-mismatch");
        let path = dir.join("control.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test server");
        let server = tokio::spawn(async move {
            let (mut stream, _address) = listener.accept().await.expect("accept client");
            let _request = protocol::read_frame(&mut stream)
                .await
                .expect("read request");
            let response = json!({"id": 999, "ok": true, "result": {"forged": true}});
            protocol::write_frame(&mut stream, &response)
                .await
                .expect("write response");
        });

        let mut client = ControlClient::connect(&path)
            .await
            .expect("connect to test server");
        let error = client
            .request("test.echo", &[])
            .await
            .expect_err("foreign response id must be rejected");
        assert!(
            matches!(error, ClientError::IdMismatch { .. }),
            "got {error:?}"
        );
        server.await.expect("join test server");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
