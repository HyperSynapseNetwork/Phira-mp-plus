//! Unix domain socket transport for OpenUDS (control socket path, permissions,
//! peer credentials, listener and client connect).
//! The control socket is only reachable by the user that runs the server.
//! That boundary is enforced in layers:
//!
//! 1. The socket lives in a directory that must be `0700` and owned by the
//!    current effective uid.
//! 2. The socket file itself is created with mode `0600`.
//! 3. Every accepted connection is checked with `SO_PEERCRED`; a peer whose
//!    uid differs from the server process euid is rejected and logged.
//!
//! Path priority (first match wins):
//! 1. `openuds.socket_path` when configured explicitly;
//! 2. `$PMP_SOCKET` when set;
//! 3. `$XDG_RUNTIME_DIR/pmp/pmp.sock` when `XDG_RUNTIME_DIR` is absolute;
//! 4. `/run/pmp/pmp.sock`.

use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tokio::net::UnixListener;

/// Environment variable overriding the control socket path.
pub const CONTROL_SOCKET_ENV: &str = "PMP_SOCKET";

const DIRECTORY_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn permission_denied(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

/// Effective uid of this process.
#[allow(clippy::unnecessary_cast)]
pub fn current_uid() -> u32 {
    // SAFETY: `geteuid` takes no arguments and does not touch process memory.
    unsafe { libc::geteuid() as u32 }
}

/// Whether a connecting peer may use the control socket.
///
/// The socket is only available to the same uid as the server process; a
/// different uid is rejected.
pub fn authorize_peer(peer_uid: u32, server_uid: u32) -> bool {
    peer_uid == server_uid
}

/// Peer uid of an accepted Unix socket connection (`SO_PEERCRED`).
pub async fn peer_uid(stream: &tokio::net::UnixStream) -> io::Result<u32> {
    Ok(stream.peer_cred()?.uid())
}

/// Resolve the control socket path from an explicit value and the environment.
///
/// Split out from [`control_socket_path`] so the priority order is testable
/// without mutating the process environment.
pub fn resolve_socket_path(configured: &str, env: impl Fn(&str) -> Option<String>) -> PathBuf {
    if !configured.trim().is_empty() {
        return PathBuf::from(configured);
    }
    if let Some(value) = env(CONTROL_SOCKET_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(value);
    }
    if let Some(runtime_dir) = env("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(runtime_dir);
        if dir.is_absolute() {
            return dir.join("pmp").join("pmp.sock");
        }
    }
    PathBuf::from("/run/pmp/pmp.sock")
}

/// Resolve the control socket path used by `pmpd` and `pmp`.
pub fn control_socket_path(configured: &str) -> PathBuf {
    resolve_socket_path(configured, |name| {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    })
}

/// Create or validate the directory that will contain the socket.
///
/// A fresh directory is created with mode `0700`. A pre-existing directory is
/// accepted only when it is a real directory (not a symlink) owned by the
/// current euid and already private; other directories are rejected instead of
/// being chmod-ed, so a system directory passed by mistake is never altered.
pub fn prepare_parent(socket_path: &Path) -> io::Result<PathBuf> {
    let parent = socket_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| {
            invalid("control socket path must include a parent directory (use an absolute path)")
        })?
        .to_path_buf();

    let existed = parent.exists();
    std::fs::create_dir_all(&parent)?;
    if !existed {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(DIRECTORY_MODE))?;
    }

    let metadata = std::fs::symlink_metadata(&parent)?;
    if metadata.file_type().is_symlink() {
        return Err(invalid(format!(
            "control socket directory {} is a symlink; refusing to use it",
            parent.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(invalid(format!(
            "control socket path {} does not have a directory parent",
            parent.display()
        )));
    }
    let owner = metadata.uid();
    if owner != current_uid() {
        return Err(permission_denied(format!(
            "control socket directory {} is owned by uid {owner}, not the current uid {}",
            parent.display(),
            current_uid()
        )));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode != DIRECTORY_MODE {
        return Err(permission_denied(format!(
            "control socket directory {} has mode {mode:o}; expected 0700",
            parent.display()
        )));
    }
    Ok(parent)
}

/// Remove a leftover socket from a previous process.
///
/// Only a real socket file (never a symlink) owned by the current euid may be
/// removed. Any other existing path is an error, so a mistyped path can never
/// delete user data.
pub fn clean_stale(socket_path: &Path) -> io::Result<()> {
    let metadata = match std::fs::symlink_metadata(socket_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(invalid(format!(
            "refusing to replace symlink at control socket path {}",
            socket_path.display()
        )));
    }
    if !file_type.is_socket() {
        return Err(invalid(format!(
            "refusing to replace non-socket path at control socket path {}",
            socket_path.display()
        )));
    }
    let owner = metadata.uid();
    if owner != current_uid() {
        return Err(permission_denied(format!(
            "refusing to remove control socket {} owned by uid {owner}",
            socket_path.display()
        )));
    }
    std::fs::remove_file(socket_path)
}

/// Temporary socket path in the same directory as the final path.
///
/// Publishing the fully configured socket with `rename` means the final path is
/// never visible with weaker permissions, even for a moment.
pub fn temp_socket_path(socket_path: &Path) -> PathBuf {
    let mut name = socket_path.as_os_str().to_os_string();
    let nonce = uuid::Uuid::new_v4().as_u128() as u32;
    name.push(format!(".tmp.{}.{nonce:08x}", std::process::id()));
    PathBuf::from(name)
}

fn set_socket_mode(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))
}

/// Bind the control listener at `socket_path` with private permissions.
pub fn bind_private_listener(socket_path: &Path) -> io::Result<UnixListener> {
    prepare_parent(socket_path)?;
    clean_stale(socket_path)?;

    let temp_path = temp_socket_path(socket_path);
    let listener = match UnixListener::bind(&temp_path) {
        Ok(listener) => listener,
        Err(error) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    if let Err(error) = set_socket_mode(&temp_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp_path, socket_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(listener)
}

/// Bound control listener for the local OpenUDS transport.
pub struct BoundListener {
    listener: UnixListener,
}

/// Stream accepted by the local control listener (Unix domain socket).
pub type ServerStream = tokio::net::UnixStream;
/// Stream connected to the local control listener (Unix domain socket).
pub type ClientStream = tokio::net::UnixStream;

/// An accepted local connection plus a printable peer description.
pub struct AcceptedConnection {
    pub stream: ServerStream,
    pub peer: String,
}

/// Bind the local control listener at `endpoint` with private UDS permissions.
pub fn bind(endpoint: &Path) -> io::Result<BoundListener> {
    Ok(BoundListener {
        listener: bind_private_listener(endpoint)?,
    })
}

impl BoundListener {
    /// Accept one connection, enforcing the same-user local trust boundary.
    ///
    /// A connection from a different uid is rejected and its stream dropped.
    pub async fn accept(&self) -> io::Result<AcceptedConnection> {
        let (stream, _addr) = self.listener.accept().await?;
        let peer_uid = peer_uid(&stream).await?;
        let server_uid = current_uid();
        if !authorize_peer(peer_uid, server_uid) {
            return Err(permission_denied(format!(
                "rejecting control connection from uid {peer_uid} (server uid {server_uid})"
            )));
        }
        Ok(AcceptedConnection {
            stream,
            peer: format!("uid={peer_uid}"),
        })
    }
}

/// Connect to the local control endpoint (Unix domain socket).
pub async fn connect(endpoint: &Path) -> io::Result<ClientStream> {
    tokio::net::UnixStream::connect(endpoint).await
}

/// Remove the socket file if, and only if, it is still our own socket.
pub fn remove_if_ours(socket_path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(socket_path) else {
        return;
    };
    if metadata.file_type().is_socket() && metadata.uid() == current_uid() {
        let _ = std::fs::remove_file(socket_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pmp-control-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("chmod test directory");
        dir
    }

    #[test]
    fn peer_authorization_accepts_the_same_uid() {
        assert!(authorize_peer(1000, 1000));
        assert!(authorize_peer(0, 0));
        assert!(authorize_peer(current_uid(), current_uid()));
    }

    #[test]
    fn peer_authorization_rejects_a_different_uid() {
        assert!(!authorize_peer(1000, 1001));
        assert!(!authorize_peer(0, 1000));
        assert!(!authorize_peer(current_uid(), current_uid() + 1));
    }

    #[tokio::test]
    async fn socket_is_0600_and_its_directory_is_0700() {
        // The directory does not exist yet: binding must create it private.
        let dir = std::env::temp_dir().join(format!("pmp-control-perms-{}", uuid::Uuid::new_v4()));
        let socket_path = dir.join("control.sock");

        let listener = bind_private_listener(&socket_path).expect("bind socket");

        let dir_mode = std::fs::metadata(&dir)
            .expect("directory metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "control socket directory must be 0700");
        let socket_mode = std::fs::symlink_metadata(&socket_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(socket_mode, 0o600, "control socket must be 0600");

        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_socket_owned_by_us_is_replaced() {
        let dir = private_test_dir("stale");
        let socket_path = dir.join("control.sock");
        {
            let stale =
                std::os::unix::net::UnixListener::bind(&socket_path).expect("create stale socket");
            drop(stale);
        }
        assert!(std::fs::symlink_metadata(&socket_path)
            .expect("stale socket exists")
            .file_type()
            .is_socket());

        let listener = bind_private_listener(&socket_path).expect("replace stale socket");
        assert!(std::fs::symlink_metadata(&socket_path)
            .expect("socket exists")
            .file_type()
            .is_socket());
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regular_file_at_the_socket_path_is_never_deleted() {
        let dir = private_test_dir("regular-file");
        let socket_path = dir.join("control.sock");
        std::fs::write(&socket_path, b"keep me").expect("write regular file");

        let error = bind_private_listener(&socket_path).expect_err("regular file must be refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert_eq!(
            std::fs::read(&socket_path).expect("regular file still exists"),
            b"keep me"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlink_at_the_socket_path_is_never_followed_or_deleted() {
        let dir = private_test_dir("symlink");
        let socket_path = dir.join("control.sock");
        let target = dir.join("target");
        std::fs::write(&target, b"target data").expect("write target");
        std::os::unix::fs::symlink(&target, &socket_path).expect("create symlink");

        let error = bind_private_listener(&socket_path).expect_err("symlink must be refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert!(std::fs::symlink_metadata(&socket_path)
            .expect("symlink still exists")
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read(&target).expect("target still exists"),
            b"target data"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_socket_path_priority() {
        let none = |_: &str| None;
        assert_eq!(
            resolve_socket_path("/custom/pmp.sock", none),
            PathBuf::from("/custom/pmp.sock")
        );
        assert_eq!(
            resolve_socket_path("", |name| (name == "PMP_SOCKET")
                .then(|| "/env/pmp.sock".to_string())),
            PathBuf::from("/env/pmp.sock")
        );
        assert_eq!(
            resolve_socket_path("", |name| match name {
                "PMP_SOCKET" => Some(String::new()),
                "XDG_RUNTIME_DIR" => Some("/run/user/1000".to_string()),
                _ => None,
            }),
            PathBuf::from("/run/user/1000/pmp/pmp.sock")
        );
        assert_eq!(
            resolve_socket_path("", |name| (name == "XDG_RUNTIME_DIR")
                .then(|| "relative/dir".to_string())),
            PathBuf::from("/run/pmp/pmp.sock")
        );
        assert_eq!(
            resolve_socket_path("", none),
            PathBuf::from("/run/pmp/pmp.sock")
        );
    }

    #[test]
    fn world_accessible_directory_is_rejected_instead_of_chmod_ed() {
        let dir = std::env::temp_dir().join(format!("pmp-control-public-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("make directory public");
        let socket_path = dir.join("control.sock");

        let error = bind_private_listener(&socket_path).expect_err("public directory must fail");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        let mode = std::fs::metadata(&dir)
            .expect("directory metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o755,
            "existing directory permissions must not change"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::openuds::protocol;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    fn private_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pmp-socket-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("chmod test directory");
        dir
    }

    #[tokio::test]
    async fn bind_accept_connect_roundtrip_over_unix_socket() {
        let dir = private_dir("transport");
        let endpoint = dir.join("pmp.sock");
        let listener = bind(&endpoint).expect("bind");
        let server = tokio::spawn(async move {
            let connection = listener.accept().await.expect("accept");
            assert!(
                connection.peer.starts_with("uid="),
                "unexpected peer description: {}",
                connection.peer
            );
            let mut stream = connection.stream;
            let frame = protocol::read_frame_async(&mut stream)
                .await
                .expect("read request");
            protocol::write_frame_async(&mut stream, &json!({"type": "pong", "echo": frame}))
                .await
                .expect("write reply");
            let _ = stream.shutdown().await;
        });
        let mut client = connect(&endpoint).await.expect("connect");
        protocol::write_frame_async(&mut client, &json!({"hello": "world"}))
            .await
            .expect("write request");
        let reply = protocol::read_frame_async(&mut client)
            .await
            .expect("read reply");
        assert_eq!(reply["type"], json!("pong"));
        assert_eq!(reply["echo"]["hello"], json!("world"));
        server.await.expect("server task");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn binding_a_second_listener_on_the_same_path_reuses_the_private_socket() {
        let dir = private_dir("rebind");
        let endpoint = dir.join("pmp.sock");
        let first = bind(&endpoint).expect("first bind");
        drop(first);
        let second = bind(&endpoint).expect("rebind after drop");
        drop(second);
        assert!(endpoint.exists(), "socket path stays until cleanup");
        remove_if_ours(&endpoint);
        assert!(!endpoint.exists(), "remove_if_ours removes our socket");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
