//! Process-level contracts for the `pmp` client against a stub OpenUDS daemon.
//!
//! These tests run the real `pmp` binary with piped stdio, so stdout is not a
//! terminal: `attach` must fall back to line mode automatically, replay the
//! snapshot + daemon log ring, publish live log frames, and keep the default
//! read-only viewer from executing commands.

#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

struct StubServer {
    socket: PathBuf,
    dir: PathBuf,
    stop: Arc<AtomicBool>,
}

impl StubServer {
    fn start() -> Self {
        let dir =
            std::env::temp_dir().join(format!("pmp-cli-test-{}-{}", std::process::id(), unique()));
        std::fs::create_dir_all(&dir).expect("create test dir");
        let socket = dir.join("pmp.sock");
        let listener = UnixListener::bind(&socket).expect("bind stub socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).expect("blocking stream");
                        thread::spawn(move || handle_connection(stream));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { socket, dir, stop }
    }

    fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unique() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn write_frame(stream: &mut UnixStream, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).expect("encode frame");
    stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()
}

fn read_frame(stream: &mut UnixStream) -> std::io::Result<Value> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    stream.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(std::io::Error::other)
}

fn handle_connection(mut stream: UnixStream) {
    loop {
        let Ok(frame) = read_frame(&mut stream) else {
            break;
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("authenticate") => {
                let _ = write_frame(
                    &mut stream,
                    &json!({"type": "authenticated", "session_id": "test"}),
                );
            }
            Some("subscribe") => {
                let _ = write_frame(&mut stream, &json!({"type": "subscribed"}));
            }
            Some("subscribe_stream") => {
                let _ = write_frame(
                    &mut stream,
                    &json!({"type": "stream_subscribed", "stream": "logs"}),
                );
                let _ = write_frame(
                    &mut stream,
                    &json!({
                        "type": "stream",
                        "stream": "logs",
                        "user_id": 0,
                        "frames": {"seq": 99, "line": "INFO stub live line"},
                    }),
                );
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
                    other => response(
                        id,
                        Err(("UNKNOWN".to_string(), format!("unknown command: {other}"))),
                    ),
                };
                let _ = write_frame(&mut stream, &reply);
            }
            _ => {}
        }
    }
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
            None => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn run_pmp(server: &StubServer, args: &[&str], stdin_text: &str) -> std::process::Output {
    let child = Command::new(env!("CARGO_BIN_EXE_pmp"))
        .arg("--socket")
        .arg(server.socket())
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
    let output = run_pmp(&server, &["--plain", "--write"], "help\ndetach\n");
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
fn attach_defaults_to_read_only_and_rejects_commands() {
    let server = StubServer::start();
    let output = run_pmp(&server, &["--plain"], "help\ndetach\n");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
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
    let output = run_pmp(&server, &[], "detach\n");
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "pmp failed: {stdout}\n{}",
        text(&output.stderr)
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

    let status = run_pmp(&server, &["status"], "");
    let stdout = text(&status.stdout);
    assert!(status.status.success());
    assert!(
        stdout.contains("Phira-mp+ v9.9.9  running=true  rooms=1  users=1"),
        "status summary missing:\n{stdout}"
    );
    assert!(stdout.contains("room 1  state=playing  players=2  chart=Chart"));
    assert!(stdout.contains("user 1  name=a"));

    let events = run_pmp(&server, &["events", "--limit", "5"], "");
    let stdout = text(&events.stdout);
    assert!(events.status.success());
    let first = stdout.find("INFO first line").expect("first history line");
    let second = stdout
        .find("INFO second line")
        .expect("second history line");
    assert!(first < second, "events not chronological:\n{stdout}");

    let exec = run_pmp(&server, &["exec", "help"], "");
    assert!(exec.status.success());
    assert!(text(&exec.stdout).contains("ran: help"));
}

#[test]
fn capabilities_are_available_without_a_daemon_and_expose_no_ui_interface() {
    let child = Command::new(env!("CARGO_BIN_EXE_pmp"))
        .args(["capabilities", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pmp capabilities");
    let output = wait_with_timeout(child, "");
    assert!(
        output.status.success(),
        "capabilities failed: {}",
        text(&output.stderr)
    );
    let catalog: Value = serde_json::from_slice(&output.stdout).expect("capabilities JSON");
    let rendered = catalog.to_string();
    assert!(
        !rendered.contains("\"ui."),
        "plugin UI capability leaked: {rendered}"
    );
}

#[test]
fn missing_socket_reports_a_clear_connection_error() {
    let dir = std::env::temp_dir().join(format!(
        "pmp-cli-missing-{}-{}",
        std::process::id(),
        unique()
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    let socket = dir.join("absent.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_pmp"))
        .arg("--socket")
        .arg(&socket)
        .arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pmp");
    let output = wait_with_timeout(child, "");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!output.status.success(), "status unexpectedly succeeded");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("cannot connect to OpenUDS socket"),
        "connection error missing:\n{stderr}"
    );
}
