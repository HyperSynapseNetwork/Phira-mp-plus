//! Server instance identity — a unique identifier generated at each startup.
//!
//! Used to distinguish sessions from the current server instance vs stale
//! sessions from previous (crashed) instances.  Set once during `PlusServer::new()`
//! before any connections are accepted.

use std::sync::OnceLock;

static SERVER_INSTANCE_ID: OnceLock<String> = OnceLock::new();

/// Generate and store the server instance ID on startup.
/// Idempotent: repeated initialization keeps the first generated ID.
pub fn init() -> &'static str {
    SERVER_INSTANCE_ID
        .get_or_init(|| uuid::Uuid::new_v4().to_string())
        .as_str()
}

/// Return the current server instance ID.
/// Returns "unknown" if `init()` has not been called yet (should not happen
/// in normal operation, but provides a safe fallback).
pub fn current() -> &'static str {
    SERVER_INSTANCE_ID.get().map(|s| s.as_str()).unwrap_or("unknown")
}

#[cfg(test)]
mod tests {
    #[test]
    fn init_is_idempotent() {
        let first = super::init();
        let second = super::init();
        assert_eq!(first, second, "repeated init must not panic or change the id");
    }
}
