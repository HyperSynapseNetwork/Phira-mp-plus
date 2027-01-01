//! OpenUDS control client used by the `pmp` CLI/TUI.
//!
//! `pmp` never talks to the server in process: it connects to the OpenUDS
//! Unix socket, authenticates (token or direct same-user mode), sends
//! `command` requests and listens to event/log streams. The daemon side is
//! `pmpd`; the socket path follows the same priority as the server:
//! `--socket` → `$PMP_SOCKET` → `$XDG_RUNTIME_DIR/pmp/pmp.sock` →
//! `/run/pmp/pmp.sock`.

#[cfg(any(unix, windows))]
mod client;

#[cfg(any(unix, windows))]
pub mod modal;

#[cfg(any(unix, windows))]
pub mod tui;

#[cfg(any(unix, windows))]
pub use client::{ClientError, OpenUdsClient};

use serde_json::Value;

/// OpenUDS event types a viewer subscribes to when attaching.
///
/// Only events that can change the status/room snapshot are listed; high-rate
/// touches and judges stay on the dedicated streams so the viewer never
/// back-pressures gameplay.
pub const ATTACH_EVENTS: &[&str] = &[
    "user.online",
    "user.offline",
    "room.created",
    "room.joined",
    "room.left",
    "room.updated",
    "round.started",
    "round.completed",
];

/// Resolve the control endpoint for a client invocation.
#[cfg(any(unix, windows))]
pub fn resolve_socket_path(explicit: Option<std::path::PathBuf>) -> std::path::PathBuf {
    match explicit {
        Some(path) => path,
        None => crate::openuds::socket::control_socket_path(""),
    }
}

/// Sort a capability catalog (a JSON array) by capability name for stable
/// output.
pub fn sort_capability_catalog(catalog: &mut Value) {
    let Some(entries) = catalog.as_array_mut() else {
        return;
    };
    entries.sort_by(|left, right| {
        let left = left.get("name").and_then(Value::as_str).unwrap_or("");
        let right = right.get("name").and_then(Value::as_str).unwrap_or("");
        left.cmp(right)
    });
}

/// Render the daemon capability catalog (`capabilities` RPC) in the text form
/// used by `pmp capabilities`.
///
/// The output matches [`crate::capabilities::catalog_text`]: one block per
/// capability sorted by name with `name [sensitive]`, the indented description
/// and the indented `wit:` function list.
pub fn render_capability_text(catalog: &Value) -> String {
    let mut entries: Vec<&Value> = Vec::new();
    if let Some(items) = catalog.as_array() {
        for entry in items {
            if entry.get("name").and_then(Value::as_str).is_some() {
                entries.push(entry);
            }
        }
    }
    entries.sort_by(|left, right| {
        let left = left.get("name").and_then(Value::as_str).unwrap_or("");
        let right = right.get("name").and_then(Value::as_str).unwrap_or("");
        left.cmp(right)
    });
    let mut out = String::new();
    for entry in entries {
        if !out.is_empty() {
            out.push('\n');
        }
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        out.push_str(name);
        if entry
            .get("sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            out.push_str(" [sensitive]");
        }
        out.push('\n');
        out.push_str("  ");
        let description = entry
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        out.push_str(description);
        out.push('\n');
        out.push_str("  wit: ");
        let mut functions: Vec<&str> = Vec::new();
        if let Some(items) = entry.get("wit_functions").and_then(Value::as_array) {
            for item in items {
                if let Some(function) = item.as_str() {
                    functions.push(function);
                }
            }
        }
        if functions.is_empty() {
            out.push_str("(none; reachable through api-call methods)");
        } else {
            out.push_str(&functions.join(", "));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capability_text_rendering_matches_the_canonical_catalog() {
        let catalog = crate::capabilities::catalog_json();
        assert_eq!(
            render_capability_text(&catalog),
            crate::capabilities::catalog_text()
        );
    }

    #[test]
    fn capability_rendering_sorts_by_name_and_marks_sensitive_entries() {
        let alpha = json!({
            "name": "alpha.exec",
            "sensitive": true,
            "description": "Alpha.",
            "wit_functions": [],
        });
        let zeta = json!({
            "name": "zeta.read",
            "sensitive": false,
            "description": "Zeta.",
            "wit_functions": ["z.read"],
        });
        let mut catalog = Value::Array(vec![zeta, alpha]);
        let rendered = render_capability_text(&catalog);
        let expected = concat!(
            "alpha.exec [sensitive]\n",
            "  Alpha.\n",
            "  wit: (none; reachable through api-call methods)\n",
            "\n",
            "zeta.read\n",
            "  Zeta.\n",
            "  wit: z.read\n",
        );
        assert_eq!(rendered, expected);
        sort_capability_catalog(&mut catalog);
        let mut names = Vec::new();
        if let Some(entries) = catalog.as_array() {
            for entry in entries {
                names.push(entry["name"].as_str().unwrap_or(""));
            }
        }
        assert_eq!(names, vec!["alpha.exec", "zeta.read"]);
    }
}
