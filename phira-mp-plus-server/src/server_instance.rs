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
    SERVER_INSTANCE_ID
        .get()
        .map(|s| s.as_str())
        .unwrap_or("unknown")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    /// Contract: the instance ID is a process-wide identity. Repeated or
    /// concurrent initialization (e.g. a second `PlusServer` construction in
    /// tests) shares the first ID instead of panicking.
    #[test]
    fn init_is_idempotent_and_concurrency_safe() {
        let ids: Vec<&'static str> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8).map(|_| scope.spawn(super::init)).collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("init must not panic"))
                .collect()
        });
        let unique: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 1, "all threads must observe one instance id");
        let id = ids[0];
        assert!(!id.is_empty() && id != "unknown");
        assert!(
            uuid::Uuid::parse_str(id).is_ok(),
            "instance id must be a UUID, got {id}"
        );
        assert_eq!(super::current(), id, "current() must match init()");
    }
}
