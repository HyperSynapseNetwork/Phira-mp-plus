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

use crate::l10n::{try_translate, try_translate_with_args, Language};
use serde_json::Value;

/// Pick the client language from the standard locale environment variables
/// (`LC_ALL` → `LC_MESSAGES` → `LANG`), falling back to `en-US`.
pub fn client_language() -> Language {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            if let Some(language) = parse_client_language(&value) {
                return language;
            }
        }
    }
    Language::default()
}

/// Parse a POSIX locale value such as `zh_CN.UTF-8` into a [`Language`].
/// `C`/`POSIX`/empty values yield `None` so the next variable or the English
/// default applies.
pub fn parse_client_language(value: &str) -> Option<Language> {
    let trimmed = value.trim();
    if trimmed.is_empty() || matches!(trimmed, "C" | "POSIX") {
        return None;
    }
    let base = trimmed.split(['.', '@']).next().unwrap_or(trimmed);
    base.replace('_', "-").parse::<Language>().ok()
}

/// Translate one client-facing locale key.
pub fn translate_client(language: &Language, key: &str) -> String {
    try_translate(&language.0, key)
}

/// Translate one client-facing locale key with string arguments.
pub fn translate_client_with_args(language: &Language, key: &str, args: &[(&str, &str)]) -> String {
    let mut fluent_args = fluent::FluentArgs::new();
    for (name, value) in args {
        fluent_args.set((*name).to_string(), (*value).to_string());
    }
    try_translate_with_args(&language.0, key, &fluent_args)
}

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
