//! Control channel listener and per-connection request handling.
//!
//! The listener accepts Unix socket connections, verifies the peer uid with
//! `SO_PEERCRED`, and answers frames serially. Only read-only methods are
//! invoked: [`serve_control`] dispatches through [`CoreService::query`], so a
//! command method registered elsewhere can never be executed through this
//! channel.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::io::AsyncWrite;
use tokio::net::UnixStream;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::protocol::{self, ProtocolError, Request, Response};
use super::socket;
use crate::core_service::{CoreError, CoreService};

/// A bound local control socket.
pub struct ControlListener {
    listener: tokio::net::UnixListener,
    socket_path: PathBuf,
    server_uid: u32,
}

impl ControlListener {
    /// Bind `socket_path` with private permissions (`0600` socket in a `0700`
    /// directory) and remove a stale socket from a previous process.
    pub fn bind(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let listener = socket::bind_private_listener(&socket_path)?;
        Ok(Self {
            listener,
            socket_path,
            server_uid: socket::current_uid(),
        })
    }

    /// Path of the bound socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accept one connection from a peer with a matching uid.
    ///
    /// Connections from other uids (or without usable peer credentials) are
    /// logged and closed; they are never handed to a service.
    async fn accept_authorized(&self) -> io::Result<UnixStream> {
        loop {
            let (stream, _address) = self.listener.accept().await?;
            match socket::peer_uid(&stream).await {
                Ok(peer_uid) if socket::authorize_peer(peer_uid, self.server_uid) => {
                    return Ok(stream);
                }
                Ok(peer_uid) => {
                    warn!(
                        peer_uid,
                        server_uid = self.server_uid,
                        "rejected local control connection from a different uid"
                    );
                }
                Err(error) => {
                    warn!(
                        %error,
                        "rejected local control connection without usable peer credentials"
                    );
                }
            }
        }
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

/// Serve the control channel until `shutdown` becomes `true` (or is dropped).
///
/// The socket file is removed on the way out, but only when it is still our own
/// socket (see [`socket::remove_if_ours`]).
pub async fn serve_control(
    listener: ControlListener,
    service: Arc<dyn CoreService>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    loop {
        tokio::select! {
            _ = wait_for_shutdown(&mut shutdown) => break,
            accepted = listener.accept_authorized() => {
                match accepted {
                    Ok(stream) => {
                        let service = Arc::clone(&service);
                        tokio::spawn(async move {
                            if let Err(error) = handle_connection(stream, service).await {
                                debug!(%error, "local control connection ended with a protocol error");
                            }
                        });
                    }
                    Err(error) => {
                        warn!(%error, "local control accept failed; backing off");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
    socket::remove_if_ours(listener.socket_path());
    info!(socket = %listener.socket_path().display(), "local control channel stopped");
    Ok(())
}

async fn write_response<W>(writer: &mut W, response: &Response) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
{
    let value = serde_json::to_value(response).map_err(ProtocolError::Json)?;
    protocol::write_frame(writer, &value).await
}

fn core_error_code(error: &CoreError) -> &'static str {
    match error {
        CoreError::UnknownMethod { .. } => "unknown_method",
        CoreError::DuplicateMethod { .. } => "duplicate_method",
        CoreError::MethodKindMismatch { .. } => "method_kind_mismatch",
        CoreError::Handler { .. } => "handler_error",
    }
}

async fn handle_connection(
    stream: UnixStream,
    service: Arc<dyn CoreService>,
) -> Result<(), ProtocolError> {
    let (mut reader, mut writer) = stream.into_split();
    loop {
        let value = match protocol::read_frame(&mut reader).await {
            Ok(value) => value,
            // The peer closed its side; there is nothing to answer and no
            // request id to correlate a failure with.
            Err(ProtocolError::Truncated) => return Ok(()),
            Err(error) => {
                let response = Response::failure(Value::Null, "bad_request", error.to_string());
                write_response(&mut writer, &response).await?;
                return Ok(());
            }
        };
        let request: Request = match serde_json::from_value(value) {
            Ok(request) => request,
            Err(error) => {
                let response = Response::failure(
                    Value::Null,
                    "bad_request",
                    format!("invalid request frame: {error}"),
                );
                write_response(&mut writer, &response).await?;
                continue;
            }
        };
        let response = match service.query(&request.method, &request.args).await {
            Ok(result) => Response::success(request.id, result),
            Err(error) => Response::failure(request.id, core_error_code(&error), error.to_string()),
        };
        write_response(&mut writer, &response).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_service::{CoreHandler, CoreRegistry, MethodKind};
    use crate::local_transport::client::{ClientError, ControlClient};
    use async_trait::async_trait;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    struct EchoHandler;

    #[async_trait]
    impl CoreHandler for EchoHandler {
        async fn call(&self, args: &[Value]) -> Result<Value, String> {
            Ok(json!(args))
        }
    }

    fn private_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pmp-control-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod test directory");
        dir
    }

    async fn spawn_channel(
        dir: &Path,
    ) -> (
        PathBuf,
        watch::Sender<bool>,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let socket_path = dir.join("control.sock");
        let listener = ControlListener::bind(&socket_path).expect("bind control socket");
        let mut registry = CoreRegistry::new();
        registry
            .register("test.echo", MethodKind::Query, Arc::new(EchoHandler))
            .expect("register query handler");
        registry
            .register("test.write", MethodKind::Command, Arc::new(EchoHandler))
            .expect("register command handler");
        let service: Arc<dyn CoreService> = Arc::new(registry);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(serve_control(listener, service, shutdown_rx));
        (socket_path, shutdown_tx, task)
    }

    #[tokio::test]
    async fn control_channel_answers_queries_and_refuses_unknown_or_command_methods() {
        let dir = private_test_dir("e2e");
        let (socket_path, shutdown_tx, task) = spawn_channel(&dir).await;

        let mut client = ControlClient::connect(&socket_path)
            .await
            .expect("connect to control channel");
        let result = client
            .request("test.echo", &[json!("hello")])
            .await
            .expect("query round trip");
        assert_eq!(result, json!(["hello"]));

        let error = client
            .request("test.missing", &[])
            .await
            .expect_err("unknown method must fail");
        match error {
            ClientError::Remote { code, .. } => assert_eq!(code, "unknown_method"),
            other => panic!("expected a remote unknown_method error, got {other:?}"),
        }

        let error = client
            .request("test.write", &[])
            .await
            .expect_err("command methods must stay unreachable");
        match error {
            ClientError::Remote { code, .. } => assert_eq!(code, "method_kind_mismatch"),
            other => panic!("expected a remote method_kind_mismatch error, got {other:?}"),
        }

        shutdown_tx.send(true).expect("signal shutdown");
        task.await
            .expect("join serve task")
            .expect("serve exits cleanly");
        assert!(
            !socket_path.exists(),
            "shutdown must remove the socket file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_malformed_frame_is_answered_with_bad_request_and_closed() {
        use tokio::io::AsyncWriteExt;

        let dir = private_test_dir("bad-frame");
        let (socket_path, shutdown_tx, task) = spawn_channel(&dir).await;

        let mut stream = UnixStream::connect(&socket_path)
            .await
            .expect("connect to control channel");
        let payload = b"not json";
        stream
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .expect("write length prefix");
        stream.write_all(payload).await.expect("write payload");
        let decoded = protocol::read_frame(&mut stream)
            .await
            .expect("server answers malformed frames");
        let response: Response = serde_json::from_value(decoded).expect("response parses");
        assert!(!response.ok);
        assert_eq!(response.id, Value::Null);
        assert_eq!(
            response.error.expect("error body present").code,
            "bad_request"
        );

        shutdown_tx.send(true).expect("signal shutdown");
        task.await
            .expect("join serve task")
            .expect("serve exits cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn same_uid_peer_credentials_are_visible_to_the_server() {
        // Different-uid enforcement is covered by the `authorize_peer` unit
        // test; a cross-uid peer cannot be created inside this process. This
        // test pins the credential source that enforcement uses.
        let dir = private_test_dir("peer-cred");
        let socket_path = dir.join("control.sock");
        let _listener = ControlListener::bind(&socket_path).expect("bind control socket");
        let stream = UnixStream::connect(&socket_path)
            .await
            .expect("connect to control channel");
        let peer = socket::peer_uid(&stream).await.expect("peer credentials");
        assert_eq!(peer, socket::current_uid());
        assert!(socket::authorize_peer(peer, socket::current_uid()));
        drop(stream);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
