//! Windows named-pipe transport for OpenUDS.
//!
//! `pmpd` and `pmp` speak the same OpenUDS frames (u32 LE length + JSON) over
//! a byte-mode named pipe:
//!
//! ```text
//! \\.\pipe\pmp-<user-sid>-<hash>
//! ```
//!
//! `<hash>` is the first 12 lowercase hex characters of SHA-256 over the UTF-8
//! SID string. The pipe is created with the Windows default named-pipe security
//! descriptor (creator/current user, SYSTEM and Administrators) and
//! `PIPE_REJECT_REMOTE_CLIENTS`. Every accepted connection is additionally
//! checked against the client process token: the peer must belong to the same
//! user as `pmpd` or be a member of Administrators.
//!
//! A Windows Service runs as `LocalSystem` by default; the installer sets the
//! machine-wide `PMP_SOCKET` environment variable to the service pipe so an
//! elevated administrator's `pmp` client connects to the same endpoint.

use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
};
use tokio::sync::Mutex;

/// Environment variable overriding the control endpoint.
pub const CONTROL_SOCKET_ENV: &str = "PMP_SOCKET";

const PIPE_PREFIX: &str = r"\\.\pipe\";
const PIPE_STEM: &str = "pmp";
const CONNECT_RETRY_BUDGET: Duration = Duration::from_millis(1500);
const CONNECT_RETRY_SLEEP: Duration = Duration::from_millis(25);

fn permission_denied(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

/// Stream accepted by the local control listener (Windows named pipe).
pub type ServerStream = NamedPipeServer;
/// Stream connected to the local control listener (Windows named pipe).
pub type ClientStream = NamedPipeClient;

/// An accepted local connection plus a printable peer description.
pub struct AcceptedConnection {
    pub stream: ServerStream,
    pub peer: String,
}

/// First 12 lowercase hex chars of SHA-256 over the UTF-8 SID string.
pub fn sid_hash(sid: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sid.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Deterministic pipe name for a user SID.
pub fn pipe_name_for_sid(sid: &str) -> String {
    format!("{PIPE_PREFIX}{PIPE_STEM}-{sid}-{}", sid_hash(sid))
}

fn normalize_pipe_name(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.starts_with(PIPE_PREFIX) {
        trimmed.to_string()
    } else {
        format!("{PIPE_PREFIX}{trimmed}")
    }
}

fn default_pipe_name() -> String {
    match ffi::current_user_sid() {
        Ok(sid) => pipe_name_for_sid(&sid),
        Err(error) => {
            // Deterministic fallback so a server and a client running as the
            // same user still agree even if token queries are unavailable.
            let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
            tracing::warn!(
                "OpenUDS: cannot read the current user SID ({error}); using a username-derived pipe name"
            );
            pipe_name_for_sid(&user)
        }
    }
}

/// Resolve the pipe endpoint from an explicit value and the environment.
///
/// Split out from [`control_socket_path`] so the priority order is testable
/// without mutating the process environment.
pub fn resolve_endpoint(configured: &str, env: impl Fn(&str) -> Option<String>) -> PathBuf {
    if !configured.trim().is_empty() {
        return PathBuf::from(normalize_pipe_name(configured));
    }
    if let Some(value) = env(CONTROL_SOCKET_ENV).filter(|value| !value.trim().is_empty()) {
        return PathBuf::from(normalize_pipe_name(&value));
    }
    PathBuf::from(default_pipe_name())
}

/// Resolve the control endpoint used by `pmpd` and `pmp`.
pub fn control_socket_path(configured: &str) -> PathBuf {
    resolve_endpoint(configured, |name| {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    })
}

/// Remove the control endpoint on shutdown.
///
/// Named pipes disappear once every server handle is closed, so there is no
/// filesystem object to remove.
pub fn remove_if_ours(_endpoint: &Path) {}

/// Peer identity of a Windows named-pipe client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub sid: String,
    pub is_admin: bool,
}

/// Whether a connecting peer may use the control pipe.
///
/// The pipe ACL already limits access to the creating user, SYSTEM and
/// Administrators; the peer token check repeats that boundary explicitly:
/// same user or a member of Administrators.
pub fn authorize_peer(peer: &PeerIdentity, server_sid: &str) -> bool {
    peer.sid == server_sid || peer.is_admin
}

/// Bound named-pipe listener for the local OpenUDS transport.
pub struct BoundListener {
    name: String,
    pending: Mutex<Option<NamedPipeServer>>,
}

fn create_instance(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let mut options = ServerOptions::new();
    options
        .pipe_mode(PipeMode::Byte)
        .reject_remote_clients(true);
    if first {
        options.first_pipe_instance(true);
    }
    options.create(name)
}

/// Bind the local control named pipe at `endpoint`.
///
/// `first_pipe_instance` rejects a second `pmpd` binding the same endpoint, so
/// two servers can never race on one pipe.
pub fn bind(endpoint: &Path) -> io::Result<BoundListener> {
    let name = normalize_pipe_name(&endpoint.to_string_lossy());
    let server = create_instance(&name, true)?;
    Ok(BoundListener {
        name,
        pending: Mutex::new(Some(server)),
    })
}

impl BoundListener {
    /// Accept one connection and enforce the local trust boundary.
    ///
    /// A client from a different user (and not an administrator) is rejected
    /// and its pipe instance is disconnected.
    pub async fn accept(&self) -> io::Result<AcceptedConnection> {
        let pending = { self.pending.lock().await.take() }
            .ok_or_else(|| io::Error::other("control pipe listener is not ready"))?;
        pending.connect().await?;
        // Publish the next waiting instance immediately after this connection
        // is established; clients retry briefly while the pipe is busy.
        let next = create_instance(&self.name, false)?;
        *self.pending.lock().await = Some(next);
        let identity = ffi::peer_identity(&pending)?;
        let current_sid = ffi::current_user_sid()?;
        if !authorize_peer(&identity, &current_sid) {
            let _ = pending.disconnect();
            return Err(permission_denied(format!(
                "rejecting control connection from SID {} (server SID {current_sid})",
                identity.sid
            )));
        }
        Ok(AcceptedConnection {
            stream: pending,
            peer: format!("sid={}", identity.sid),
        })
    }
}

/// Connect to the local control pipe at `endpoint`.
///
/// Retries briefly on `ERROR_FILE_NOT_FOUND` (server still starting) and
/// `ERROR_PIPE_BUSY` (between accept cycles), then returns the last error.
pub async fn connect(endpoint: &Path) -> io::Result<ClientStream> {
    let name = normalize_pipe_name(&endpoint.to_string_lossy());
    let deadline = Instant::now() + CONNECT_RETRY_BUDGET;
    loop {
        match ClientOptions::new().read(true).write(true).open(&name) {
            Ok(client) => return Ok(client),
            Err(error) => {
                let retryable = matches!(error.raw_os_error(), Some(2) | Some(231));
                if retryable && Instant::now() < deadline {
                    tokio::time::sleep(CONNECT_RETRY_SLEEP).await;
                    continue;
                }
                return Err(error);
            }
        }
    }
}

/// Raw Win32 bindings for token/SID inspection on named-pipe clients.
///
/// Only a handful of stable, documented Win32 calls are needed; declaring them
/// directly keeps the dependency graph (and `Cargo.lock`) unchanged.
mod ffi {
    use super::PeerIdentity;
    use core::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const TOKEN_QUERY: Dword = 0x0008;
    const TOKEN_DUPLICATE: Dword = 0x0002;
    const TOKEN_IMPERSONATE: Dword = 0x0004;
    const TOKEN_QUERY_DUPLICATE: Dword = TOKEN_QUERY | TOKEN_DUPLICATE;
    const SECURITY_IMPERSONATION: u32 = 2;
    const TOKEN_TYPE_IMPERSONATION: u32 = 2;
    const TOKEN_USER_CLASS: Dword = 1;
    const PROCESS_QUERY_LIMITED_INFORMATION: Dword = 0x1000;
    const ERROR_INSUFFICIENT_BUFFER: Dword = 122;
    const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: Dword, token: *mut Handle) -> Bool;
        fn GetTokenInformation(
            token: Handle,
            class: Dword,
            info: *mut c_void,
            len: Dword,
            ret_len: *mut Dword,
        ) -> Bool;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> Bool;
        fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> Bool;
        fn DuplicateTokenEx(
            existing_token: Handle,
            desired_access: Dword,
            token_attributes: *mut c_void,
            impersonation_level: u32,
            token_type: u32,
            duplicate_token: *mut Handle,
        ) -> Bool;
        fn CheckTokenMembership(
            token: Handle,
            sid_to_check: *mut c_void,
            is_member: *mut Bool,
        ) -> Bool;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn GetCurrentProcessId() -> Dword;
        fn CloseHandle(handle: Handle) -> Bool;
        fn OpenProcess(access: Dword, inherit: Bool, pid: Dword) -> Handle;
        fn GetNamedPipeClientProcessId(pipe: Handle, pid: *mut Dword) -> Bool;
        fn GetLastError() -> Dword;
    }

    fn last_error() -> io::Error {
        // SAFETY: GetLastError reads the calling thread's last-error value and
        // has no preconditions.
        let code = unsafe { GetLastError() };
        io::Error::from_raw_os_error(code as i32)
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_ptr_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        // SAFETY: callers only pass NUL-terminated UTF-16 strings returned by
        // Win32 APIs (e.g. ConvertSidToStringSidW).
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            String::from_utf16_lossy(slice)
        }
    }

    fn token_user_sid(token: Handle) -> io::Result<String> {
        let mut needed: Dword = 0;
        // SAFETY: probe call with a null buffer and zero length is the
        // documented way to size the TOKEN_USER buffer.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if ok == 0 {
            let error = last_error();
            if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(error);
            }
        }
        if needed == 0 {
            return Err(io::Error::other(
                "GetTokenInformation returned an empty TOKEN_USER",
            ));
        }
        // `Vec<usize>` keeps the buffer aligned for the PSID in TOKEN_USER.
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer: Vec<usize> = vec![0; words];
        let mut returned: Dword = 0;
        // SAFETY: `buffer` is at least `needed` bytes and suitably aligned.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut returned,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        // SAFETY: TOKEN_USER starts with SID_AND_ATTRIBUTES whose first field
        // is the SID pointer.
        let sid = unsafe { *(buffer.as_ptr() as *const *mut c_void) };
        if sid.is_null() {
            return Err(io::Error::other("TOKEN_USER has a null SID"));
        }
        let mut string_sid: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` came from a successful GetTokenInformation call and is
        // valid for the duration of this function.
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut string_sid) };
        if ok == 0 {
            return Err(last_error());
        }
        if string_sid.is_null() {
            return Err(io::Error::other("ConvertSidToStringSidW returned null"));
        }
        // The API returns a NUL-terminated UTF-16 string owned by LocalAlloc;
        // it is copied and then freed immediately.
        let result = wide_ptr_to_string(string_sid);
        // SAFETY: `string_sid` was allocated by ConvertSidToStringSidW.
        unsafe {
            LocalFree(string_sid.cast());
        }
        Ok(result)
    }

    fn token_is_admin(token: Handle) -> io::Result<bool> {
        let admin = wide(ADMINISTRATORS_SID);
        let mut sid: *mut c_void = std::ptr::null_mut();
        // SAFETY: `admin` is a NUL-terminated UTF-16 string.
        let ok = unsafe { ConvertStringSidToSidW(admin.as_ptr(), &mut sid) };
        if ok == 0 {
            return Err(last_error());
        }
        if sid.is_null() {
            return Err(io::Error::other("ConvertStringSidToSidW returned null"));
        }
        // `CheckTokenMembership` requires an impersonation token (or NULL for
        // the calling thread). A process token opened with OpenProcessToken is
        // a primary token, so duplicate it into an impersonation token first;
        // passing the primary token directly fails with
        // ERROR_NO_IMPERSONATION_TOKEN (1309).
        let mut impersonation: Handle = std::ptr::null_mut();
        // SAFETY: `token` is an open primary token handle with TOKEN_DUPLICATE
        // access; `impersonation` receives the duplicated token handle.
        let ok = unsafe {
            DuplicateTokenEx(
                token,
                TOKEN_QUERY | TOKEN_IMPERSONATE,
                std::ptr::null_mut(),
                SECURITY_IMPERSONATION,
                TOKEN_TYPE_IMPERSONATION,
                &mut impersonation,
            )
        };
        if ok == 0 {
            let error = last_error();
            // SAFETY: `sid` was allocated by ConvertStringSidToSidW.
            unsafe {
                LocalFree(sid);
            }
            return Err(error);
        }
        let mut member: Bool = 0;
        // SAFETY: `impersonation` is a valid impersonation token handle and
        // `sid` is a valid SID; the calling thread does not need to be
        // impersonating because an impersonation token is supplied.
        let ok = unsafe { CheckTokenMembership(impersonation, sid, &mut member) };
        let error = if ok == 0 { Some(last_error()) } else { None };
        // SAFETY: `impersonation` was created by DuplicateTokenEx and `sid` by
        // ConvertStringSidToSidW.
        unsafe {
            CloseHandle(impersonation);
            LocalFree(sid);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(member != 0),
        }
    }

    fn token_sid_and_admin(token: Handle) -> io::Result<(String, bool)> {
        let sid = token_user_sid(token)?;
        let is_admin = token_is_admin(token)?;
        Ok((sid, is_admin))
    }

    /// SID string of the current process user.
    pub fn current_user_sid() -> io::Result<String> {
        let mut token: Handle = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle valid for token
        // queries; the token handle is closed below.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(last_error());
        }
        let result = token_user_sid(token);
        // SAFETY: `token` was opened by OpenProcessToken above.
        unsafe {
            CloseHandle(token);
        }
        result
    }

    fn process_sid_and_admin(pid: Dword) -> io::Result<(String, bool)> {
        // SAFETY: OpenProcess only opens the target process; the handle is
        // closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(last_error());
        }
        let mut token: Handle = std::ptr::null_mut();
        // SAFETY: `process` is a valid process handle for token queries; the
        // duplicated token later needs TOKEN_DUPLICATE.
        let ok = unsafe { OpenProcessToken(process, TOKEN_QUERY_DUPLICATE, &mut token) };
        let result = if ok == 0 {
            Err(last_error())
        } else {
            let sid_result = token_sid_and_admin(token);
            // SAFETY: `token` was opened by OpenProcessToken above.
            unsafe {
                CloseHandle(token);
            }
            sid_result
        };
        // SAFETY: `process` was opened by OpenProcess above.
        unsafe {
            CloseHandle(process);
        }
        result
    }

    /// Resolve the client process identity of an accepted pipe instance.
    pub fn peer_identity(
        server: &tokio::net::windows::named_pipe::NamedPipeServer,
    ) -> io::Result<PeerIdentity> {
        let mut pid: Dword = 0;
        let handle = server.as_raw_handle() as Handle;
        // SAFETY: `server` owns a valid pipe handle for the duration of the call.
        let ok = unsafe { GetNamedPipeClientProcessId(handle, &mut pid) };
        if ok == 0 {
            return Err(last_error());
        }
        if pid == 0 {
            return Err(io::Error::other(
                "GetNamedPipeClientProcessId returned a zero pid",
            ));
        }
        match process_sid_and_admin(pid) {
            Ok((sid, is_admin)) => Ok(PeerIdentity { sid, is_admin }),
            // A same-process client (used by tests, and by `pmp` when the
            // daemon runs in the same process) is identified as the current
            // user without needing to open its token.
            Err(_) if pid == unsafe { GetCurrentProcessId() } => {
                let sid = current_user_sid()?;
                Ok(PeerIdentity {
                    sid,
                    is_admin: false,
                })
            }
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("cannot inspect client process {pid}: {error}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openuds::protocol;
    use serde_json::{json, Value};
    use tokio::io::AsyncWriteExt;

    fn unique_endpoint(tag: &str) -> PathBuf {
        PathBuf::from(format!(
            r"\\.\pipe\pmp-test-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn pipe_names_are_deterministic_per_sid() {
        assert_eq!(sid_hash("S-1-5-18"), "593347bdfcc9");
        assert_eq!(sid_hash("S-1-5-32-544"), "3c31830c08af");
        assert_eq!(
            pipe_name_for_sid("S-1-5-18"),
            r"\\.\pipe\pmp-S-1-5-18-593347bdfcc9"
        );
        assert_eq!(pipe_name_for_sid("S-1-5-18"), pipe_name_for_sid("S-1-5-18"));
        assert_ne!(
            pipe_name_for_sid("S-1-5-18"),
            pipe_name_for_sid("S-1-5-21-1-2-3-1001")
        );
    }

    #[test]
    fn endpoint_priority_prefers_configured_then_env_then_user_sid() {
        assert_eq!(
            resolve_endpoint(r"\\.\pipe\explicit", |_| Some("env-pipe".to_string())),
            PathBuf::from(r"\\.\pipe\explicit")
        );
        assert_eq!(
            resolve_endpoint("bare-name", |_| Some("env-pipe".to_string())),
            PathBuf::from(r"\\.\pipe\bare-name")
        );
        assert_eq!(
            resolve_endpoint("", |name| (name == CONTROL_SOCKET_ENV)
                .then(|| "from-env".to_string())),
            PathBuf::from(r"\\.\pipe\from-env")
        );
        let default = resolve_endpoint("", |_| None);
        let default_text = default.to_string_lossy().into_owned();
        assert!(default_text.starts_with(r"\\.\pipe\pmp-"));
        let sid = ffi::current_user_sid().expect("read current user SID");
        assert_eq!(default_text, pipe_name_for_sid(&sid));
    }

    #[test]
    fn authorize_peer_allows_same_user_or_admin_only() {
        let same = PeerIdentity {
            sid: "S-1-5-21-1-2-3-1001".to_string(),
            is_admin: false,
        };
        assert!(authorize_peer(&same, "S-1-5-21-1-2-3-1001"));
        assert!(!authorize_peer(&same, "S-1-5-21-1-2-3-2002"));
        let admin = PeerIdentity {
            sid: "S-1-5-21-1-2-3-500".to_string(),
            is_admin: true,
        };
        assert!(authorize_peer(&admin, "S-1-5-18"));
    }

    #[tokio::test]
    async fn named_pipe_roundtrip_handles_two_clients() {
        let endpoint = unique_endpoint("roundtrip");
        let listener = bind(&endpoint).expect("bind named pipe");
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let connection = listener.accept().await.expect("accept");
                assert!(
                    connection.peer.starts_with("sid="),
                    "unexpected peer description: {}",
                    connection.peer
                );
                tokio::spawn(async move {
                    let mut stream = connection.stream;
                    let frame = protocol::read_frame_async(&mut stream)
                        .await
                        .expect("read request");
                    let reply = json!({"type": "pong", "echo": frame, "sid": connection.peer});
                    protocol::write_frame_async(&mut stream, &reply)
                        .await
                        .expect("write reply");
                    let _ = stream.shutdown().await;
                });
            }
        });

        let mut first = connect(&endpoint).await.expect("connect first client");
        protocol::write_frame_async(&mut first, &json!({"who": "first"}))
            .await
            .expect("write first");
        let reply = protocol::read_frame_async(&mut first)
            .await
            .expect("read first reply");
        assert_eq!(reply["type"], json!("pong"));
        assert_eq!(reply["echo"]["who"], json!("first"));
        assert!(reply["sid"].as_str().unwrap_or("").starts_with("sid="));

        let mut second = connect(&endpoint).await.expect("connect second client");
        protocol::write_frame_async(&mut second, &json!({"who": "second"}))
            .await
            .expect("write second");
        let reply = protocol::read_frame_async(&mut second)
            .await
            .expect("read second reply");
        assert_eq!(reply["echo"]["who"], json!("second"));
        assert_eq!(reply["type"], json!("pong"));
        server.await.expect("stub server task");
    }

    #[tokio::test]
    async fn binding_the_same_pipe_twice_is_rejected_and_released_on_drop() {
        let endpoint = unique_endpoint("exclusive");
        let first = bind(&endpoint).expect("first bind");
        assert!(
            bind(&endpoint).is_err(),
            "a second server must not bind the same pipe"
        );
        drop(first);
        let second = bind(&endpoint).expect("rebind after drop");
        drop(second);
    }

    #[tokio::test]
    async fn connect_reports_a_missing_pipe() {
        let endpoint = unique_endpoint("missing");
        let error = connect(&endpoint)
            .await
            .expect_err("missing pipe must fail");
        assert!(
            matches!(error.raw_os_error(), Some(2) | Some(3) | Some(231)),
            "unexpected connect error: {error:?}"
        );
    }

    #[test]
    fn log_ring_frame_shape_is_unchanged_by_transport() {
        // Transport is byte-stream only: framing stays in protocol.rs.
        let frame: Value = json!({"type": "stream", "frames": {"seq": 1, "line": "x"}});
        let encoded = protocol::encode(&frame).expect("encode");
        let decoded = protocol::read_frame(&mut std::io::Cursor::new(encoded)).expect("decode");
        assert_eq!(decoded, frame);
    }
}
