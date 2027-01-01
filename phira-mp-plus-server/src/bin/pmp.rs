//! `pmp` — control client for the `pmpd` daemon (TUI/CLI over OpenUDS).
//!
//! The client never talks to server state in process: it connects to the
//! OpenUDS local control endpoint (Unix domain socket or Windows named pipe;
//! a second RPC channel does not exist), authenticates in direct same-user or
//! token mode, queries status/rooms/users/logs plus the daemon's capability
//! and command catalogs, and runs administrative console commands through
//! `cli.execute`.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "pmp",
    version,
    about = "Phira-mp+ control client (TUI/CLI over OpenUDS)"
)]
struct Args {
    /// OpenUDS control endpoint: Unix socket path, or Windows named pipe
    /// (`\\.\pipe\...`; a bare name is prefixed). Defaults to $PMP_SOCKET,
    /// then $XDG_RUNTIME_DIR/pmp/pmp.sock → /run/pmp/pmp.sock on Unix, or
    /// `\\.\pipe\pmp-<user-sid>-<hash>` on Windows.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// OpenUDS auth token (defaults to $PMP_OPENUDS_TOKEN; omit for direct
    /// same-user mode).
    #[arg(long, env = "PMP_OPENUDS_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Line-oriented mode instead of the interactive TUI (automatic when
    /// stdout is not a terminal).
    #[arg(long)]
    plain: bool,
    /// Read-only viewer (the default): refuse interactive command input.
    #[arg(long)]
    readonly: bool,
    /// Allow interactive console commands in attach / plain mode.
    ///
    /// `pmp exec` always runs its explicit command regardless of this flag.
    #[arg(long)]
    write: bool,
    #[command(subcommand)]
    command: Option<ClientCommand>,
}

#[derive(Subcommand, Debug, Clone)]
enum ClientCommand {
    /// Attach to the daemon (interactive TUI on a terminal; line mode with
    /// --plain or when stdout is not a terminal).
    Attach,
    /// Query the daemon for its host capability catalog.
    Capabilities {
        /// Emit the machine-readable JSON catalog instead of the text form.
        #[arg(long)]
        json: bool,
    },
    /// Print a one-shot status snapshot from the daemon.
    Status,
    /// Execute an administrative console command on the daemon.
    Exec {
        /// Command text, for example `rooms` or `room info my-room`.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Print recent daemon log lines; optionally follow the live log stream.
    Events {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Only show lines containing this level marker (case-insensitive),
        /// for example WARN or ERROR.
        #[arg(long)]
        level: Option<String>,
        /// Keep following live log lines after the initial history.
        #[arg(long)]
        follow: bool,
    },
    /// Query and answer pending host confirmations (non-interactive).
    Confirm {
        /// `list`, `approve <id>` or `reject <id>` (also accepts the
        /// confirmation-specific choice ids `confirm` / `cancel`).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        anyhow::bail!("OpenUDS control channel is only supported on Unix and Windows");
    }
    #[cfg(any(unix, windows))]
    {
        client_cli::run(args).await
    }
}

#[cfg(any(unix, windows))]
mod client_cli {
    use super::*;
    use phira_mp_plus_server::ui_client::tui::{self, TuiOptions};
    use phira_mp_plus_server::ui_client::{
        render_capability_text, resolve_socket_path, sort_capability_catalog, OpenUdsClient,
        ATTACH_EVENTS,
    };
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::sync::mpsc;

    pub async fn run(args: Args) -> anyhow::Result<()> {
        let path = resolve_socket_path(args.socket.clone());
        let command = args.command.clone().unwrap_or(ClientCommand::Attach);
        if matches!(command, ClientCommand::Attach) && tui::should_use_tui(args.plain) {
            let write = args.write && !args.readonly;
            return tui::run(&path, args.token.as_deref(), TuiOptions { write }).await;
        }
        let mut client = OpenUdsClient::connect(&path, args.token.as_deref()).await?;
        match command {
            ClientCommand::Attach => attach(&mut client, &args).await?,
            ClientCommand::Capabilities { json } => {
                print_capabilities(&mut client, json).await?;
            }
            ClientCommand::Status => print_status(&mut client).await?,
            ClientCommand::Exec { command } => {
                let text = command.join(" ");
                for line in client.exec(&text).await? {
                    println!("{line}");
                }
            }
            ClientCommand::Events {
                limit,
                level,
                follow,
            } => events(&mut client, limit, level.as_deref(), follow).await?,
            ClientCommand::Confirm { command } => confirm(&mut client, &command).await?,
        }
        Ok(())
    }

    /// Map the CLI verbs to broker choice ids. Each confirmation only accepts
    /// choices from its own allowlist; the daemon rejects the rest.
    fn confirm_choice(verb: &str) -> Option<&'static str> {
        match verb {
            "approve" => Some("approve"),
            "confirm" => Some("confirm"),
            "reject" => Some("reject"),
            "cancel" => Some("cancel"),
            _ => None,
        }
    }

    fn confirm_usage() -> ! {
        eprintln!("usage: pmp confirm list [--json] | approve <id> | reject <id> [--json]");
        std::process::exit(2)
    }

    /// `pmp confirm list [--json] | approve <id> | reject <id> [--json]`.
    ///
    /// Never prompts: missing or extra arguments are usage errors (exit 2);
    /// a daemon-side failure (unknown id, expired, choice not allowed) exits 1.
    async fn confirm(client: &mut OpenUdsClient, args: &[String]) -> anyhow::Result<()> {
        let json = args.iter().any(|arg| arg == "--json");
        let words: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .filter(|arg| *arg != "--json")
            .collect();
        let Some((verb, rest)) = words.split_first() else {
            confirm_usage();
        };
        match *verb {
            "list" => {
                if !rest.is_empty() {
                    confirm_usage();
                }
                let data = client.confirmation_list().await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&data)?);
                } else {
                    print_confirmations_text(&data);
                }
                Ok(())
            }
            "approve" | "confirm" | "reject" | "cancel" => {
                let id = rest.first().copied().filter(|id| !id.is_empty());
                let Some(id) = id else {
                    confirm_usage();
                };
                if rest.len() != 1 {
                    confirm_usage();
                }
                let choice = confirm_choice(verb).expect("handled verbs have a choice");
                match client.confirmation_respond(id, choice).await {
                    Ok(data) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&data)?);
                        } else {
                            let status = data
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("handled");
                            let remaining = data
                                .get("remaining_pending")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            println!(
                                "confirmation {id}: {status} \
                                 (choice={choice}, remaining_pending={remaining})"
                            );
                        }
                        Ok(())
                    }
                    Err(error) => {
                        if json {
                            let error_json = serde_json::json!({
                                "ok": false,
                                "id": id,
                                "error": error.to_string(),
                            });
                            eprintln!("{error_json}");
                            std::process::exit(1);
                        }
                        anyhow::bail!("confirmation {id} failed: {error}");
                    }
                }
            }
            _ => confirm_usage(),
        }
    }

    /// Text rendering of `confirmation.list` (no secrets beyond the daemon's
    /// sanitized title/body text).
    fn print_confirmations_text(data: &Value) {
        let Some(items) = data.get("confirmations").and_then(Value::as_array) else {
            println!("no pending confirmations");
            return;
        };
        if items.is_empty() {
            println!("no pending confirmations");
            return;
        }
        for item in items {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("?");
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("?");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let expires = item
                .get("expires_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let choices = item
                .get("choices")
                .and_then(Value::as_array)
                .map(|choices| {
                    choices
                        .iter()
                        .filter_map(|choice| choice.get("id").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .unwrap_or_default();
            println!("{id}  {kind}  {title}  choices={choices}  expires_at_ms={expires}");
            if let Some(lines) = item.get("body_lines").and_then(Value::as_array) {
                for line in lines.iter().filter_map(Value::as_str) {
                    println!("  {line}");
                }
            }
        }
    }

    /// Line-mode/plain attach: show pending confirmations once without
    /// prompting; older daemons without `confirmation.list` are ignored.
    async fn print_pending_confirmations(client: &mut OpenUdsClient) {
        let language = phira_mp_plus_server::ui_client::client_language();
        let Ok(data) = client.confirmation_list().await else {
            return;
        };
        let items = data
            .get("confirmations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            return;
        }
        let count = items.len().to_string();
        println!(
            "{}",
            phira_mp_plus_server::ui_client::translate_client_with_args(
                &language,
                "pmp-confirm-pending-notice",
                &[("count", count.as_str())],
            )
        );
        for item in &items {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("?");
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("?");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            println!(
                "{}",
                phira_mp_plus_server::ui_client::translate_client_with_args(
                    &language,
                    "pmp-confirm-pending-item",
                    &[("id", id), ("kind", kind), ("title", title)],
                )
            );
        }
        println!(
            "{}",
            phira_mp_plus_server::ui_client::translate_client(
                &language,
                "pmp-confirm-pending-hint"
            )
        );
    }

    async fn print_capabilities(client: &mut OpenUdsClient, json: bool) -> anyhow::Result<()> {
        let mut catalog = client.capabilities().await?;
        sort_capability_catalog(&mut catalog);
        if json {
            match serde_json::to_string_pretty(&catalog) {
                Ok(text) => println!("{text}"),
                Err(error) => eprintln!("capabilities: cannot render JSON: {error}"),
            }
        } else {
            print!("{}", render_capability_text(&catalog));
        }
        Ok(())
    }

    async fn print_status(client: &mut OpenUdsClient) -> anyhow::Result<()> {
        let status = client.server_status().await?;
        let rooms = client.room_list().await?;
        let users = client.users_list().await?;
        let server = status
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("Phira-mp+");
        let version = status.get("version").and_then(Value::as_str).unwrap_or("?");
        let running = status
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let room_count = rooms
            .get("rooms")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let user_count = users
            .get("users")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        println!("{server} v{version}  running={running}  rooms={room_count}  users={user_count}");
        if let Some(room_list) = rooms.get("rooms").and_then(Value::as_array) {
            for room in room_list {
                let room_id = room.get("room_id").and_then(Value::as_str).unwrap_or("?");
                let state = room
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let players = room
                    .get("player_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let chart = room
                    .get("chart_name")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                println!("  room {room_id}  state={state}  players={players}  chart={chart}");
            }
        }
        if let Some(user_list) = users.get("users").and_then(Value::as_array) {
            for user in user_list {
                let user_id = user.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let name = user.get("name").and_then(Value::as_str).unwrap_or("?");
                println!("  user {user_id}  name={name}");
            }
        }
        Ok(())
    }

    fn level_matches(line: &str, level: Option<&str>) -> bool {
        match level {
            None => true,
            Some(wanted) => line
                .to_ascii_uppercase()
                .contains(&wanted.to_ascii_uppercase()),
        }
    }

    fn print_history(history: &Value, level: Option<&str>) {
        let Some(entries) = history.get("entries").and_then(Value::as_array) else {
            return;
        };
        // `logs.history` returns newest-first; print chronological order.
        for entry in entries.iter().rev() {
            if let Some(line) = entry.get("line").and_then(Value::as_str) {
                if level_matches(line, level) {
                    println!("{line}");
                }
            }
        }
    }

    /// Extract the printable log line from a `logs` stream frame, if any.
    fn log_line(frame: &Value) -> Option<&str> {
        if frame.get("type").and_then(Value::as_str) != Some("stream") {
            return None;
        }
        if frame.get("stream").and_then(Value::as_str) != Some("logs") {
            return None;
        }
        let frames = frame.get("frames")?;
        if let Some(line) = frames.get("line").and_then(Value::as_str) {
            return Some(line);
        }
        frames
            .as_array()
            .and_then(|items| items.last())
            .and_then(|item| item.get("line"))
            .and_then(Value::as_str)
    }

    fn print_frame(frame: &Value) {
        if let Some(line) = log_line(frame) {
            println!("{line}");
            return;
        }
        match frame.get("type").and_then(Value::as_str) {
            Some("event") => {
                let event_type = frame
                    .get("event_type")
                    .and_then(Value::as_str)
                    .unwrap_or("event");
                let data = frame.get("data").cloned().unwrap_or(Value::Null);
                println!("[event] {event_type} {data}");
            }
            Some("stream") => {
                let stream = frame
                    .get("stream")
                    .and_then(Value::as_str)
                    .unwrap_or("stream");
                println!("[stream] {stream}");
            }
            _ => {}
        }
    }

    async fn events(
        client: &mut OpenUdsClient,
        limit: usize,
        level: Option<&str>,
        follow: bool,
    ) -> anyhow::Result<()> {
        let history = client.logs_history(limit.clamp(1, 2000)).await?;
        print_history(&history, level);
        if !follow {
            return Ok(());
        }
        client.subscribe_logs().await?;
        loop {
            let frame = client.next_event().await?;
            if let Some(line) = log_line(&frame) {
                if level_matches(line, level) {
                    println!("{line}");
                }
            }
        }
    }

    fn spawn_stdin_lines() -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel::<String>(64);
        tokio::spawn(async move {
            let stdin = tokio::io::stdin();
            let mut lines = BufReader::new(stdin).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        });
        rx
    }

    enum Step {
        Line(Option<String>),
        Event(Result<Value, phira_mp_plus_server::ui_client::ClientError>),
    }

    async fn attach(client: &mut OpenUdsClient, args: &Args) -> anyhow::Result<()> {
        let write = args.write && !args.readonly;
        print_status(client).await?;
        println!("--- recent log lines ---");
        let history = client.logs_history(20).await?;
        print_history(&history, None);
        if write {
            println!(
                "--- attached (write mode: type a console command; `detach` or Ctrl-D to leave) ---"
            );
        } else {
            println!(
                "--- attached (read-only viewer; restart with --write to run commands; `detach` or Ctrl-D to leave) ---"
            );
        }
        print_pending_confirmations(client).await;
        client.subscribe_logs().await?;
        client.subscribe_events(ATTACH_EVENTS).await?;

        let mut line_rx = spawn_stdin_lines();
        loop {
            // Each branch only builds a `Step`; the client is borrowed again
            // after the select, so events and stdin commands never overlap.
            let step = tokio::select! {
                line = line_rx.recv() => Step::Line(line),
                event = client.next_event() => Step::Event(event),
            };
            match step {
                Step::Line(None) => break,
                Step::Line(Some(line)) => {
                    let text = line.trim();
                    if text.is_empty() {
                        continue;
                    }
                    if matches!(text, "detach" | ":detach" | "exit" | "quit") {
                        break;
                    }
                    if !write {
                        println!("read-only view: restart `pmp attach --write` to run commands");
                        continue;
                    }
                    match client.exec(text).await {
                        Ok(lines) => {
                            for output in lines {
                                println!("{output}");
                            }
                        }
                        Err(error) => println!("error: {error}"),
                    }
                }
                Step::Event(Ok(frame)) => print_frame(&frame),
                Step::Event(Err(error)) => {
                    eprintln!("connection closed: {error}");
                    break;
                }
            }
        }
        Ok(())
    }
}
