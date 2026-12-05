//! Resource quota limits for plugin TCP operations.
//!
//! These constants enforce per-plugin resource limits.

/// Maximum concurrent outbound connections per plugin.
pub(crate) const MAX_CONNECTIONS_PER_PLUGIN: u32 = 32;

/// Maximum concurrent listeners per plugin.
pub(crate) const MAX_LISTENERS_PER_PLUGIN: u32 = 8;

/// Maximum buffered read bytes per connection.
pub(crate) const MAX_READ_BUF_PER_CONNECTION: usize = 1_048_576; // 1 MB

/// Maximum total buffered read bytes per plugin (across all connections).
pub(crate) const MAX_READ_BUF_PER_PLUGIN: usize = 4_194_304; // 4 MB

/// Maximum pending events per plugin before rate limiting drops new events.
pub(crate) const MAX_PENDING_EVENTS_PER_PLUGIN: usize = 64;

/// Maximum total payload bytes buffered in a plugin's event channel (across
/// both queues).  Receive payloads are charged by their hex-encoded length
/// (2x decoded bytes). Bounds memory even when event count is within limits
/// but individual receive payloads are large.
pub(crate) const MAX_PENDING_EVENT_BYTES_PER_PLUGIN: usize = 4 * 1024 * 1024; // 4 MiB

/// Maximum decoded bytes for a SINGLE receive event.  A larger chunk is
/// dropped immediately (hex length must stay within `2 * MAX_EVENT_RAW_BYTES`).
/// Receive events that are merged into an existing queued receive must also
/// stay within this bound.
pub(crate) const MAX_EVENT_RAW_BYTES: usize = 1024 * 1024; // 1 MiB

/// Maximum total payload bytes buffered for a SINGLE connection's pending
/// events.  Receive payloads are charged by their hex-encoded length (2x
/// decoded bytes). Bounds per-connection memory even when the plugin-wide
/// budget is not exhausted.
pub(crate) const MAX_PENDING_EVENT_BYTES_PER_CONNECTION: usize = 2 * 1024 * 1024; // 2 MiB

/// Reserved slice of the plugin event budget exclusively for lifecycle events
/// (accept/connect/error/disconnect).  A receive flood cannot consume this
/// reserve, so lifecycle events always have room.
pub(crate) const MAX_LIFECYCLE_RESERVED_BYTES: usize = 256 * 1024; // 256 KiB

/// Per-connection sustained read rate (bytes/sec) for plugin TCP receive.
/// A token bucket of this size allows full-burst reads; sustained throughput
/// is throttled to this rate (per-connection rate).
pub(crate) const MAX_RATE_BYTES_PER_SEC: usize = 5 * 1024 * 1024; // 5 MiB/s

/// Maximum payload a plugin may hand to `phira_tcp::send` in one call.
pub(crate) const MAX_SEND_BYTES: usize = 1024 * 1024; // 1 MiB

/// Maximum accepted-but-not-yet-accepted connections queued per listener.
/// Without a cap a plugin that never calls `accept()` grows the queue (with a
/// registered socket per entry) for as long as peers keep connecting.
pub(crate) const MAX_PENDING_ACCEPTS_PER_LISTENER: usize = 256;
