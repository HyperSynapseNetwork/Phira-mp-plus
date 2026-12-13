//! Read-only dashboard client for a running `pmp serve` instance.
//!
//! `pmp ui` connects to the local control channel, queries `server.status` and
//! `rooms.list`, and prints a text dashboard. It never mutates server state and
//! does not depend on the interactive console or TUI.

use std::path::PathBuf;

/// Run the read-only dashboard.
///
/// On non-Unix platforms the local control channel does not exist, so the
/// command fails with an explicit error instead of pretending to work.
pub async fn run(socket: Option<PathBuf>) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        run_unix(socket).await
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        Err(anyhow::anyhow!(
            "local control channel is only supported on Unix"
        ))
    }
}

#[cfg(unix)]
async fn run_unix(socket: Option<PathBuf>) -> anyhow::Result<()> {
    use crate::local_transport::{self, ControlClient};

    let socket_path = socket.unwrap_or_else(local_transport::socket::control_socket_path);
    let mut client = ControlClient::connect(&socket_path)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let status = client
        .request("server.status", &[])
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let rooms = client
        .request("rooms.list", &[])
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    use std::io::Write;
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(render_dashboard(&socket_path, &status, &rooms).as_bytes());
    let _ = stdout.flush();
    Ok(())
}

#[cfg(unix)]
fn text(value: Option<&serde_json::Value>) -> String {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| "-".to_string())
}

#[cfg(unix)]
fn count(value: Option<&serde_json::Value>) -> u64 {
    value.and_then(serde_json::Value::as_u64).unwrap_or(0)
}

#[cfg(unix)]
fn room_field(room: &serde_json::Value, key: &str) -> Option<&serde_json::Value> {
    room.get("data").and_then(|data| data.get(key))
}

#[cfg(unix)]
fn format_uptime(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    if days > 0 {
        format!("{days}d {hours:02}h {minutes:02}m")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(unix)]
fn render_dashboard(
    socket_path: &std::path::Path,
    status: &serde_json::Value,
    rooms: &serde_json::Value,
) -> String {
    let running = status
        .get("running")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let ready = status
        .get("ready")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let state = match (running, ready) {
        (true, true) => "running",
        (true, false) => "running (not accepting new connections)",
        (false, _) => "shutting down",
    };
    let uptime = format_uptime(count(status.get("uptime_secs")));

    let mut output = String::new();
    output.push_str("Phira-mp+ local dashboard\n");
    output.push_str(&format!("  socket   : {}\n", socket_path.display()));
    output.push_str(&format!(
        "  server   : {}\n",
        text(status.get("server"))
    ));
    output.push_str(&format!(
        "  version  : {}\n",
        text(status.get("version"))
    ));
    output.push_str(&format!("  uptime   : {uptime}\n"));
    output.push_str(&format!("  state    : {state}\n"));
    output.push_str(&format!(
        "  sessions : {}\n",
        count(status.get("sessions"))
    ));
    output.push_str(&format!("  rooms    : {}\n", count(status.get("rooms"))));

    output.push_str("\nRooms\n");
    let empty = rooms
        .as_array()
        .map(Vec::is_empty)
        .unwrap_or(true);
    if empty {
        output.push_str("  (no rooms)\n");
        return output;
    }
    output.push_str(&format!(
        "  {:<8} {:<20} {:>8} {:>9}  {}\n",
        "ID", "STATE", "PLAYERS", "MONITORS", "CHART"
    ));
    for room in rooms.as_array().into_iter().flatten() {
        let id = room_field(room, "id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                room.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "?".to_string());
        let chart = room_field(room, "chart_name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-");
        output.push_str(&format!(
            "  {:<8} {:<20} {:>8} {:>9}  {}\n",
            id,
            text(room_field(room, "state")),
            count(room_field(room, "player_count")),
            count(room_field(room, "monitor_count")),
            chart
        ));
    }
    output
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn dashboard_renders_status_and_room_rows() {
        let status = json!({
            "server": "Phira-mp+",
            "version": "9.9.9",
            "uptime_secs": 3661,
            "rooms": 1,
            "sessions": 2,
            "running": true,
            "ready": true,
        });
        let rooms = json!([{
            "name": "42",
            "data": {
                "id": "42",
                "state": "WAITING_FOR_READY",
                "player_count": 2,
                "monitor_count": 0,
                "chart_name": null,
            }
        }]);

        let rendered = render_dashboard(Path::new("/tmp/control.sock"), &status, &rooms);
        assert!(rendered.contains("/tmp/control.sock"), "{rendered}");
        assert!(rendered.contains("9.9.9"), "{rendered}");
        assert!(rendered.contains("1h 01m 01s"), "{rendered}");
        assert!(rendered.contains("running"), "{rendered}");
        assert!(rendered.contains("WAITING_FOR_READY"), "{rendered}");
        assert!(rendered.contains("42"), "{rendered}");
        assert!(rendered.contains("PLAYERS"), "{rendered}");
    }

    #[test]
    fn dashboard_reports_an_empty_room_list() {
        let status = json!({
            "server": "Phira-mp+",
            "version": "1.0.0",
            "uptime_secs": 5,
            "rooms": 0,
            "sessions": 0,
            "running": true,
            "ready": false,
        });
        let rendered = render_dashboard(Path::new("/tmp/control.sock"), &status, &json!([]));
        assert!(rendered.contains("(no rooms)"), "{rendered}");
        assert!(
            rendered.contains("running (not accepting new connections)"),
            "{rendered}"
        );
        assert!(rendered.contains("5s"), "{rendered}");
    }

    #[test]
    fn dashboard_reports_a_shutting_down_server() {
        let status = json!({
            "server": "Phira-mp+",
            "version": "1.0.0",
            "uptime_secs": 60,
            "rooms": 0,
            "sessions": 0,
            "running": false,
            "ready": false,
        });
        let rendered = render_dashboard(Path::new("/tmp/control.sock"), &status, &json!([]));
        assert!(rendered.contains("shutting down"), "{rendered}");
        assert!(rendered.contains("1m 00s"), "{rendered}");
    }
}
