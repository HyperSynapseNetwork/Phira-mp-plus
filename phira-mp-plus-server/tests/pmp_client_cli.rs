//! Process-level contracts for the `pmp` client against a stub OpenUDS daemon.
//!
//! Runs the real `pmp` binary with piped stdio, so stdout is not a terminal:
//! `attach` must fall back to line mode automatically, replay the snapshot +
//! daemon log ring, publish live log frames, and keep the default read-only
//! viewer from executing commands. The stub binds the platform control
//! endpoint (Unix domain socket or Windows named pipe), so the same tests
//! exercise both transports.

#![cfg(any(unix, windows))]

use phira_mp_plus_server::openuds::protocol;
use phira_mp_plus_server::openuds::socket::{self, ServerStream};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

static UNIQUE: AtomicU64 = AtomicU64::new(0);

fn unique() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = UNIQUE.fetch_add(1, Ordering::Relaxed);
    format!("{nanos}-{counter}")
}

/// Per-platform control endpoint for a stub daemon.
fn test_endpoint(tag: &str) -> (PathBuf, Option<PathBuf>) {
    let id = unique();
    let pid = std::process::id();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pmp-cli-test-{tag}-{pid}-{id}"));
        std::fs::create_dir_all(&dir).expect("create test dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod test dir");
        (dir.join("pmp.sock"), Some(dir))
    }
    #[cfg(windows)]
    {
        (
            PathBuf::from(format!(r"\\.\pipe\pmp-cli-test-{tag}-{pid}-{id}")),
            None,
        )
    }
}

struct StubServer {
    endpoint: PathBuf,
    cleanup: Option<PathBuf>,
    /// Kept alive for the duration of the stub so its accept loop keeps running.
    _runtime: tokio::runtime::Runtime,
}

impl StubServer {
    fn start() -> Self {
        let (endpoint, cleanup) = test_endpoint("srv");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("stub runtime");
        let bind_endpoint = endpoint.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        runtime.spawn(async move {
            match socket::bind(&bind_endpoint) {
                Ok(listener) => {
                    let _ = ready_tx.send(Ok(()));
                    loop {
                        match listener.accept().await {
                            Ok(connection) => {
                                tokio::spawn(handle_connection(connection.stream));
                            }
                            Err(error) => {
                                eprintln!("stub accept error: {error}");
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                    }
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                }
            }
        });
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("stub bind signal")
            .expect("bind stub control endpoint");
        Self {
            endpoint,
            cleanup,
            _runtime: runtime,
        }
    }

    fn endpoint(&self) -> &Path {
        &self.endpoint
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        if let Some(dir) = self.cleanup.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn write_json(stream: &mut ServerStream, value: &Value) {
    let _ = protocol::write_frame_async(stream, value).await;
}

async fn handle_connection(mut stream: ServerStream) {
    loop {
        let frame = match protocol::read_frame_async(&mut stream).await {
            Ok(frame) => frame,
            Err(error) => {
                eprintln!("stub read error: {error}");
                break;
            }
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("authenticate") => {
                write_json(
                    &mut stream,
                    &json!({"type": "authenticated", "session_id": "test"}),
                )
                .await;
            }
            Some("subscribe") => {
                write_json(&mut stream, &json!({"type": "subscribed"})).await;
            }
            Some("subscribe_stream") => {
                write_json(
                    &mut stream,
                    &json!({"type": "stream_subscribed", "stream": "logs"}),
                )
                .await;
                write_json(
                    &mut stream,
                    &json!({
                        "type": "stream",
                        "stream": "logs",
                        "user_id": 0,
                        "frames": {"seq": 99, "line": "INFO stub live line"},
                    }),
                )
                .await;
            }
            Some("command") => {
                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                let command = frame.get("command").and_then(Value::as_str).unwrap_or("");
                let params = frame.get("params").cloned().unwrap_or(Value::Null);
                let reply = match command {
                    "server.status" => response(
                        id,
                        Ok(json!({
                            "server": "Phira-mp+",
                            "version": "9.9.9",
                            "running": true,
                        })),
                    ),
                    "room.list" => response(
                        id,
                        Ok(json!({
                            "rooms": [{
                                "room_id": "1",
                                "state": "playing",
                                "player_count": 2,
                                "chart_name": "Chart",
                            }],
                            "total": 1,
                        })),
                    ),
                    "users.list" => {
                        response(id, Ok(json!({"users": [{"user_id": 1, "name": "a"}]})))
                    }
                    "logs.history" => response(
                        id,
                        Ok(json!({
                            "entries": [
                                {"seq": 2, "line": "INFO second line"},
                                {"seq": 1, "line": "INFO first line"},
                            ],
                            "lines": ["INFO second line", "INFO first line"],
                            "count": 2,
                        })),
                    ),
                    "cli.execute" => {
                        let text = params.get("command").and_then(Value::as_str).unwrap_or("");
                        response(id, Ok(json!({"output": [format!("ran: {text}")]})))
                    }
                    "capabilities" => response(id, Ok(stub_capabilities())),
                    "commands" => response(id, Ok(stub_commands())),
                    "confirmation.list" => response(id, Ok(stub_confirmation_list())),
                    "confirmation.respond" => {
                        let wanted = params.get("id").and_then(Value::as_str).unwrap_or("");
                        let choice = params.get("choice").and_then(Value::as_str).unwrap_or("");
                        if wanted == "cfm-missing" {
                            response(
                                id,
                                Err((
                                    "CONFIRM_NOT_FOUND".to_string(),
                                    "confirmation not found".to_string(),
                                )),
                            )
                        } else if choice == "approve" {
                            response(
                                id,
                                Ok(json!({
                                    "id": wanted,
                                    "choice": choice,
                                    "resolved": true,
                                    "status": "approved",
                                    "remaining_pending": 1,
                                })),
                            )
                        } else {
                            response(
                                id,
                                Err((
                                    "CONFIRM_INVALID_CHOICE".to_string(),
                                    format!("choice '{choice}' is not allowed"),
                                )),
                            )
                        }
                    }
                    other => response(
                        id,
                        Err(("UNKNOWN".to_string(), format!("unknown command: {other}"))),
                    ),
                };
                write_json(&mut stream, &reply).await;
            }
            _ => {}
        }
    }
}

fn stub_alpha_capability() -> Value {
    json!({
        "name": "alpha.admin",
        "sensitive": true,
        "description": "Stub sensitive capability.",
        "wit_functions": [],
    })
}

fn stub_zeta_capability() -> Value {
    json!({
        "name": "zeta.read",
        "sensitive": false,
        "description": "Stub readable capability.",
        "wit_functions": ["zeta.read"],
    })
}

/// Stub capability catalog; deliberately unsorted so the client-side sort is
/// observable.
fn stub_capabilities() -> Value {
    Value::Array(vec![stub_zeta_capability(), stub_alpha_capability()])
}

fn stub_confirmation_list() -> Value {
    json!({
        "confirmations": [{
            "id": "cfm-1",
            "kind": "host_action",
            "origin": "host:action",
            "title": "Host action",
            "body_lines": ["Body line"],
            "choices": [
                {"id": "approve", "label": "Approve", "style": "primary"},
                {"id": "reject", "label": "Reject", "style": "danger"},
                {"id": "later", "label": "Later", "style": "default"},
            ],
            "created_at_ms": 1,
            "expires_at_ms": 2,
            "danger": false,
        }],
        "count": 1,
    })
}

fn stub_commands() -> Value {
    let entry = json!({
        "name": "help",
        "group": "core",
        "description": "Show command help.",
        "usage": "help [command]",
        "audience": "primary",
    });
    json!({"commands": [entry]})
}

fn response(id: Value, result: Result<Value, (String, String)>) -> Value {
    match result {
        Ok(data) => json!({"type": "response", "id": id, "ok": true, "data": data}),
        Err((code, message)) => json!({
            "type": "response",
            "id": id,
            "ok": false,
            "error": {"code": code, "message": message},
        }),
    }
}

fn wait_with_timeout(mut child: Child, stdin_text: &str) -> std::process::Output {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_text.as_bytes());
    }
    let start = Instant::now();
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => return child.wait_with_output().expect("collect output"),
            None if start.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let output = child.wait_with_output().expect("collect timed-out output");
                panic!(
                    "pmp did not exit within {TIMEOUT:?}\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn run_pmp(server: Option<&StubServer>, args: &[&str], stdin_text: &str) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pmp"));
    if let Some(server) = server {
        command.arg("--socket").arg(server.endpoint());
    }
    let child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pmp");
    wait_with_timeout(child, stdin_text)
}

fn text(output: &[u8]) -> String {
    String::from_utf8_lossy(output).into_owned()
}

#[test]
fn plain_attach_replays_snapshot_logs_and_runs_commands_with_write() {
    let server = StubServer::start();
    let output = run_pmp(Some(&server), &["--plain", "--write"], "help\ndetach\n");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("Phira-mp+ v9.9.9"),
        "snapshot missing:\n{stdout}"
    );
    assert!(stdout.contains("room 1"), "rooms missing:\n{stdout}");
    assert!(
        stdout.contains("write mode"),
        "write banner missing:\n{stdout}"
    );
    // Replay is chronological even though logs.history is newest-first.
    let first = stdout.find("INFO first line").expect("first history line");
    let second = stdout
        .find("INFO second line")
        .expect("second history line");
    assert!(first < second, "history not chronological:\n{stdout}");
    // The live log frame pushed right after subscribe_stream is shown.
    assert!(
        stdout.contains("INFO stub live line"),
        "live log frame missing:\n{stdout}"
    );
    assert!(
        stdout.contains("ran: help"),
        "command output missing:\n{stdout}"
    );
}

#[test]
fn plain_write_mode_runs_dangerous_commands_without_prompt() {
    let server = StubServer::start();
    let output = run_pmp(
        Some(&server),
        &["--plain", "--write"],
        "room close 1\ndetach\n",
    );
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
    );
    // Line mode has no modal: explicit `--write` input is treated as
    // confirmation and must never block on a stdin prompt.
    assert!(
        stdout.contains("ran: room close 1"),
        "dangerous command did not run in line mode:\n{stdout}"
    );
    assert!(
        !stdout.contains("Confirm") && !stdout.contains("确认"),
        "line mode must not prompt for confirmation:\n{stdout}"
    );
}

#[test]
fn exec_runs_dangerous_commands_without_confirmation() {
    let server = StubServer::start();
    let output = run_pmp(Some(&server), &["exec", "exit"], "");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
    );
    // `pmp exec` is explicit: scripts keep their existing behaviour and no
    // interactive confirmation is involved.
    assert!(
        stdout.contains("ran: exit"),
        "explicit exec was blocked:\n{stdout}"
    );
    assert!(
        !stdout.contains("Confirm") && !stdout.contains("确认"),
        "pmp exec must not prompt for confirmation:\n{stdout}"
    );
}

#[test]
fn attach_defaults_to_read_only_and_rejects_commands() {
    let server = StubServer::start();
    let output = run_pmp(Some(&server), &["--plain"], "help\ndetach\n");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
    );
    // The stub now also announces a pending host confirmation in line mode.
    assert!(
        stdout.contains("1 pending confirmation"),
        "pending notice missing:\n{stdout}"
    );
    assert!(
        stdout.contains("read-only viewer"),
        "viewer banner missing:\n{stdout}"
    );
    assert!(
        stdout.contains("restart `pmp attach --write`"),
        "guidance missing:\n{stdout}"
    );
    assert!(
        !stdout.contains("ran: help"),
        "read-only attach executed a command:\n{stdout}"
    );
    assert!(
        stdout.contains("Phira-mp+ v9.9.9"),
        "snapshot missing:\n{stdout}"
    );
}

#[test]
fn non_tty_attach_falls_back_to_line_mode() {
    let server = StubServer::start();
    // No --plain: piped stdout is not a terminal, so attach must degrade to
    // line mode instead of trying to drive the TUI.
    let output = run_pmp(Some(&server), &[], "detach\n");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("1 pending confirmation"),
        "pending notice missing:\n{stdout}"
    );
    assert!(
        stdout.contains("attached (read-only viewer"),
        "line fallback missing:\n{stdout}"
    );
    assert!(
        stdout.contains("Phira-mp+ v9.9.9"),
        "snapshot missing:\n{stdout}"
    );
}

#[test]
fn status_events_and_exec_work_over_openuds() {
    let server = StubServer::start();

    let status = run_pmp(Some(&server), &["status"], "");
    let stdout = text(&status.stdout);
    assert!(status.status.success());
    assert!(
        stdout.contains("Phira-mp+ v9.9.9  running=true  rooms=1  users=1"),
        "status summary missing:\n{stdout}"
    );
    assert!(stdout.contains("room 1  state=playing  players=2  chart=Chart"));
    assert!(stdout.contains("user 1  name=a"));

    let events = run_pmp(Some(&server), &["events", "--limit", "5"], "");
    let stdout = text(&events.stdout);
    assert!(events.status.success());
    let first = stdout.find("INFO first line").expect("first history line");
    let second = stdout
        .find("INFO second line")
        .expect("second history line");
    assert!(first < second, "events not chronological:\n{stdout}");

    let exec = run_pmp(Some(&server), &["exec", "help"], "");
    assert!(exec.status.success());
    assert!(text(&exec.stdout).contains("ran: help"));
}

#[test]
fn capabilities_json_comes_from_the_daemon_catalog() {
    let server = StubServer::start();
    let output = run_pmp(Some(&server), &["capabilities", "--json"], "");
    assert!(
        output.status.success(),
        "capabilities failed: {}",
        text(&output.stderr)
    );
    let catalog: Value = serde_json::from_slice(&output.stdout).expect("capabilities JSON");
    let expected = Value::Array(vec![stub_alpha_capability(), stub_zeta_capability()]);
    assert_eq!(catalog, expected, "catalog must come from the daemon stub");
    let pretty = serde_json::to_string_pretty(&expected).expect("render expected JSON");
    assert_eq!(text(&output.stdout), format!("{pretty}\n"));
    assert!(
        !text(&output.stdout).contains("state.read"),
        "the client must not merge its local catalog:\n{}",
        text(&output.stdout)
    );
}

#[test]
fn capabilities_text_mode_renders_the_daemon_catalog() {
    let server = StubServer::start();
    let output = run_pmp(Some(&server), &["capabilities"], "");
    assert!(
        output.status.success(),
        "capabilities failed: {}",
        text(&output.stderr)
    );
    let expected = concat!(
        "alpha.admin [sensitive]\n",
        "  Stub sensitive capability.\n",
        "  wit: (none; reachable through api-call methods)\n",
        "\n",
        "zeta.read\n",
        "  Stub readable capability.\n",
        "  wit: zeta.read\n",
    );
    assert_eq!(text(&output.stdout), expected);
}

#[test]
fn capabilities_fail_when_the_daemon_is_unreachable() {
    let (endpoint, cleanup) = test_endpoint("missing-capabilities");
    for args in [vec!["capabilities"], vec!["capabilities", "--json"]] {
        let child = Command::new(env!("CARGO_BIN_EXE_pmp"))
            .arg("--socket")
            .arg(&endpoint)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pmp capabilities");
        let output = wait_with_timeout(child, "");
        assert!(
            !output.status.success(),
            "pmp {args:?} unexpectedly succeeded without a daemon"
        );
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("cannot connect to OpenUDS control endpoint"),
            "connection error missing for {args:?}:\n{stderr}"
        );
        assert!(
            text(&output.stdout).is_empty(),
            "capabilities must not print a local catalog without a daemon:\n{}",
            text(&output.stdout)
        );
    }
    if let Some(dir) = cleanup {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn missing_endpoint_reports_a_clear_connection_error() {
    let (endpoint, cleanup) = test_endpoint("missing");
    let child = Command::new(env!("CARGO_BIN_EXE_pmp"))
        .arg("--socket")
        .arg(&endpoint)
        .arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pmp");
    let output = wait_with_timeout(child, "");
    if let Some(dir) = cleanup {
        let _ = std::fs::remove_dir_all(dir);
    }
    assert!(!output.status.success(), "status unexpectedly succeeded");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("cannot connect to OpenUDS control endpoint"),
        "connection error missing:\n{stderr}"
    );
}

#[test]
fn confirm_list_and_respond_are_non_interactive() {
    let server = StubServer::start();
    let list = run_pmp(Some(&server), &["confirm", "list"], "");
    let stdout = text(&list.stdout);
    assert!(
        list.status.success(),
        "pmp confirm list failed: {stdout}\n{}",
        text(&list.stderr)
    );
    assert!(
        stdout.contains("cfm-1"),
        "confirmation id missing:\n{stdout}"
    );
    assert!(stdout.contains("host_action"), "kind missing:\n{stdout}");
    assert!(stdout.contains("Host action"), "title missing:\n{stdout}");
    assert!(stdout.contains("  Body line"), "body missing:\n{stdout}");

    let json_output = run_pmp(Some(&server), &["confirm", "list", "--json"], "");
    assert!(json_output.status.success());
    let parsed: Value = serde_json::from_slice(&json_output.stdout).expect("valid json");
    assert_eq!(parsed["count"], json!(1));
    assert_eq!(parsed["confirmations"][0]["id"], json!("cfm-1"));

    let approved = run_pmp(Some(&server), &["confirm", "approve", "cfm-1"], "");
    let stdout = text(&approved.stdout);
    assert!(
        approved.status.success(),
        "approve failed: {stdout}\n{}",
        text(&approved.stderr)
    );
    assert!(stdout.contains("approved"), "status missing:\n{stdout}");
    assert!(
        stdout.contains("remaining_pending=1"),
        "remaining missing:\n{stdout}"
    );

    // Daemon-side failures exit non-zero with the daemon's message.
    let missing = run_pmp(Some(&server), &["confirm", "reject", "cfm-missing"], "");
    assert!(!missing.status.success());
    assert!(
        text(&missing.stderr).contains("confirmation cfm-missing failed"),
        "{}",
        text(&missing.stderr)
    );

    // Usage errors exit non-zero and never prompt.
    let usage = run_pmp(Some(&server), &["confirm", "approve"], "");
    assert_eq!(usage.status.code(), Some(2));
    assert!(text(&usage.stderr).contains("usage: pmp confirm"));
    let unknown = run_pmp(Some(&server), &["confirm", "bogus"], "");
    assert_eq!(unknown.status.code(), Some(2));
}

#[test]
fn plain_attach_prints_pending_confirmations_without_prompting() {
    let server = StubServer::start();
    let output = run_pmp(Some(&server), &["--plain"], "detach\n");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
    );
    assert!(stdout.contains("cfm-1"), "pending id missing:\n{stdout}");
    assert!(
        stdout.contains("pmp confirm list"),
        "pending hint missing:\n{stdout}"
    );
    // Read-only line mode still only announces; it never answers.
    assert!(!stdout.contains("approved"), "{stdout}");
}
