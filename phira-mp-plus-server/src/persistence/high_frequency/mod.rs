//! High-frequency (HF) telemetry writer for Touch/Judge user data.
//!
//! Touch/Judge batches are important gameplay data written in high volume to
//! PostgreSQL (`mp_round_player_data` and `mp_runtime_telemetry_*`). This
//! writer:
//!
//! 1. Receives HF items via a bounded channel (backpressure on overflow)
//! 2. Batches by configurable size and flush interval
//! 3. Writes batches directly to PostgreSQL (COPY/transaction)
//! 4. Retries on failure up to max_retries, then drops batch
//! 5. Tracks atomic counters for observability
//!
//! # Shutdown lifecycle
//!
//! When [`HighFrequencyWriter::shutdown`] is called, a control message is sent
//! to flush all pending items and stop the background task. The same occurs
//! when the last sender is dropped (channel closed).
//!
//! # Submodules
//!
//! - `writer`   — [`HighFrequencyWriter`] struct, background loop, flush/overflow logic
//! - `postgres` — PostgreSQL COPY helpers and data preparation

use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod postgres;
pub mod writer;

// ── Re-exports ──────────────────────────────────────────────────────────────

pub use writer::HighFrequencyWriter;

// ── Defaults ─────────────────────────────────────────────────────────────────

const DEFAULT_CHANNEL_CAPACITY: usize = 4096;
const DEFAULT_MAX_BATCH_SIZE: usize = 256;
const DEFAULT_FLUSH_INTERVAL_MS: u64 = 500;
const DEFAULT_MAX_RETRIES: u32 = 3;
pub(crate) const HF_SCHEMA_VERSION: i32 = 3;

// ── HighFrequencyKind ────────────────────────────────────────────────────────

/// Classification of a high-frequency telemetry item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighFrequencyKind {
    Touch,
    Judge,
}

impl HighFrequencyKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Touch => "touch",
            Self::Judge => "judge",
        }
    }
}

// ── HighFrequencyConfig ──────────────────────────────────────────────────────

/// Configuration for the [`HighFrequencyWriter`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HighFrequencyConfig {
    pub channel_capacity: usize,
    pub max_batch_size: usize,
    pub flush_interval_ms: u64,
    pub max_retries: u32,
    // ── Overflow queue ──────────────────────────────────
    /// Capacity of the overflow queue (0 = disabled).
    pub overflow_capacity: usize,
    /// Max age of an overflow item in milliseconds before it is dropped.
    pub overflow_max_age_ms: u64,
    // ── Retry ──────────────────────────────────────────
    /// Maximum total time in milliseconds to spend retrying a failed batch
    /// before giving up (in addition to the first attempt). 0 = no limit.
    pub retry_max_age_ms: u64,
}

impl Default for HighFrequencyConfig {
    fn default() -> Self {
        Self {
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            max_batch_size: DEFAULT_MAX_BATCH_SIZE,
            flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
            max_retries: DEFAULT_MAX_RETRIES,
            overflow_capacity: 1024,
            overflow_max_age_ms: 5000,
            retry_max_age_ms: 30_000,
        }
    }
}

// ── HighFrequencyItem ────────────────────────────────────────────────────────

/// A single high-frequency telemetry item.
///
/// The `payload` must contain `event_id` (for idempotent INSERT), `room_id`,
/// `count` and `data` (the actual touch/judge points).
#[derive(Debug, Clone)]
pub struct HighFrequencyItem {
    pub kind: HighFrequencyKind,
    pub round_id: String,
    pub user_id: i32,
    pub payload: Value,
    pub created_at_ms: i64,
    /// Monotonic admission sequence assigned by [`enqueue`](HighFrequencyWriter::enqueue).
    pub admission_seq: u64,
}

impl HighFrequencyItem {
    /// Extract the idempotency key from the payload.
    pub fn event_id(&self) -> String {
        self.payload
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    /// Extract the optional room_id from the payload.
    pub fn room_id(&self) -> Option<String> {
        self.payload
            .get("room_id")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
    }

    /// Number of telemetry points inside this item.
    pub fn item_count(&self) -> usize {
        self.payload
            .get("count")
            .and_then(Value::as_u64)
            .map(|c| c as usize)
            .unwrap_or_else(|| {
                self.payload
                    .get("data")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(1)
            })
    }
}

// ── SequenceTracker ──────────────────────────────────────────────────────────

/// Tracks committed and dropped admission sequence intervals.
///
/// Used by the Flush handler to determine the continuous committed watermark
/// and to detect when a Flush target falls in a permanently dropped range
/// (DataLoss).  Locked behind `Mutex<SequenceTracker>` in `HighFrequencyStats`.
#[derive(Debug)]
pub(crate) struct SequenceTracker {
    /// Non-overlapping committed intervals [lo, hi], sorted by lo.
    committed: Vec<(u64, u64)>,
    /// Non-overlapping dropped intervals [lo, hi], sorted by lo.
    dropped: Vec<(u64, u64)>,
    /// Continuous watermark: highest N where [1, N] is fully committed.
    watermark: u64,
}

impl SequenceTracker {
    pub fn new() -> Self {
        Self {
            committed: Vec::new(),
            dropped: Vec::new(),
            watermark: 0,
        }
    }

    /// Current continuous committed watermark.
    pub fn watermark(&self) -> u64 {
        self.watermark
    }

    /// Record that the sequence range [min, max] has been durably committed.
    pub fn mark_committed(&mut self, min: u64, max: u64) {
        if min == 0 || max == 0 || min > max {
            return;
        }
        Self::insert_interval(&mut self.committed, min, max);
        self.advance_watermark();
    }

    /// Record that `seq` was permanently dropped (never accepted into a queue).
    pub fn mark_dropped(&mut self, seq: u64) {
        if seq == 0 {
            return;
        }
        Self::insert_interval(&mut self.dropped, seq, seq);
    }

    /// Returns `true` if `seq` falls within a dropped interval.
    pub fn is_dropped(&self, seq: u64) -> bool {
        self.dropped.iter().any(|&(lo, hi)| lo <= seq && seq <= hi)
    }

    /// Returns the first dropped sequence in the range `(watermark, target]`,
    /// or `None` if no dropped sequence blocks the path to `target`.
    ///
    /// If a dropped sequence exists between the current watermark and the
    /// Flush target, the watermark can never reach the target and the caller
    /// must return DataLoss.
    pub fn find_dropped_up_to(&self, target: u64) -> Option<u64> {
        for &(lo, _hi) in &self.dropped {
            if lo > self.watermark && lo <= target {
                return Some(lo);
            }
        }
        None
    }

    /// Count the number of permanently dropped sequences in the range
    /// `(watermark, target]`.
    ///
    /// This is the sequence-level counterpart of the `dropped` item counter,
    /// restricted to sequences that were actually accepted (`<= target`).
    /// Sequences dropped at enqueue with a sequence past `target` (never
    /// accepted into a queue) do not inflate the count, so the caller can
    /// reconcile `accepted == watermark + dropped + pending` exactly.
    pub fn count_dropped_up_to(&self, target: u64) -> u64 {
        let mut total = 0u64;
        for &(lo, hi) in &self.dropped {
            if lo > self.watermark && lo <= target {
                let end = hi.min(target);
                total += end - lo + 1;
            }
        }
        total
    }

    /// Insert [min, max] into a sorted, non-overlapping interval list,
    /// merging overlapping or adjacent entries.
    fn insert_interval(intervals: &mut Vec<(u64, u64)>, mut min: u64, mut max: u64) {
        let mut i = 0;
        loop {
            if i >= intervals.len() {
                intervals.push((min, max));
                return;
            }
            let (lo, hi) = intervals[i];
            if hi + 1 >= min && lo <= max + 1 {
                // Overlap or adjacent — merge
                min = min.min(lo);
                max = max.max(hi);
                intervals.remove(i);
                continue; // re-check from same index after removal
            }
            if lo > max + 1 {
                // Entirely past our interval — insert before this one
                intervals.insert(i, (min, max));
                return;
            }
            // lo..hi is entirely before our range — skip
            i += 1;
        }
    }

    /// Recompute `watermark` from the committed and dropped intervals.
    ///
    /// Walks consecutive seqs from `watermark + 1` forward through the
    /// committed intervals.  Stops at the first gap (uncommitted seq) or
    /// at a dropped seq (permanent gap).
    fn advance_watermark(&mut self) {
        let mut seq = self.watermark.wrapping_add(1);
        loop {
            if self.is_dropped(seq) {
                break; // permanent gap — watermark cannot pass this
            }
            let committed = self
                .committed
                .iter()
                .any(|&(lo, hi)| lo <= seq && seq <= hi);
            if !committed {
                break; // gap (pending items)
            }
            seq = seq.wrapping_add(1);
        }
        self.watermark = seq.wrapping_sub(1);
    }
}

// ── HighFrequencyStats ───────────────────────────────────────────────────────

/// Atomic counters for the [`HighFrequencyWriter`].
///
/// All counters use relaxed ordering — they are diagnostic hints, not
/// synchronisation primitives.
#[derive(Debug)]
pub struct HighFrequencyStats {
    /// Total items received via [`enqueue`](HighFrequencyWriter::enqueue).
    pub received: AtomicU64,
    /// Total items committed to the database.
    pub committed: AtomicU64,
    /// Total items dropped after exhausting retries.
    pub dropped: AtomicU64,
    /// Total retry attempts made across all batches.
    pub retrying: AtomicU64,
    /// Timestamp (unix millis) of the oldest unflushed batch item, or 0 if none pending.
    pub oldest_batch_at: AtomicU64,
    // ── Point-level metrics ──────────────────────────────
    /// Total touch/point count received across all items.
    pub received_points: AtomicU64,
    /// Total touch/point count committed to the database.
    pub committed_points: AtomicU64,
    /// Total touch/point count dropped.
    pub dropped_points: AtomicU64,
    /// Number of times the main channel was full (overflow triggered).
    pub queue_full_count: AtomicU64,
    /// Millisecond timestamp when the database last returned an error, or 0.
    pub last_database_error_at: AtomicU64,
    // ── Sequence counters ────────────────────────────────
    /// Monotonic admission sequence number (incremented per accepted item).
    pub admission_sequence: AtomicU64,
    /// Highest admission sequence assigned so far (0 = none assigned yet).
    /// Updated right after `admission_sequence` is fetched-and-added so that
    /// it always reflects the *last* assigned sequence (as opposed to
    /// `admission_sequence` which is the *next* sequence to assign).
    /// Used by the Flush handler to determine the target watermark.
    pub last_accepted_sequence: AtomicU64,
    /// Highest admission_sequence whose batch has been durably committed.
    pub committed_sequence: AtomicU64,
    /// Highest admission_sequence where ALL sequences <= this value have been
    /// durably committed.  Stays behind `committed_sequence` when gaps exist
    /// (e.g. a batch was dropped, creating a missing sequence).
    pub continuous_committed_watermark: AtomicU64,
    /// Sequence interval tracker — committed/dropped ranges + watermark.
    pub(crate) sequence_tracker: Mutex<SequenceTracker>,
}

impl HighFrequencyStats {
    /// Take a consistent point-in-time snapshot of the counters.
    pub fn snapshot(&self) -> HighFrequencyStatsSnapshot {
        HighFrequencyStatsSnapshot {
            received: self.received.load(Ordering::Relaxed),
            committed: self.committed.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            retrying: self.retrying.load(Ordering::Relaxed),
            oldest_batch_at: self.oldest_batch_at.load(Ordering::Relaxed),
            received_points: self.received_points.load(Ordering::Relaxed),
            committed_points: self.committed_points.load(Ordering::Relaxed),
            dropped_points: self.dropped_points.load(Ordering::Relaxed),
            queue_full_count: self.queue_full_count.load(Ordering::Relaxed),
            last_database_error_at: self.last_database_error_at.load(Ordering::Relaxed),
            admission_sequence: self.admission_sequence.load(Ordering::Relaxed),
            last_accepted_sequence: self.last_accepted_sequence.load(Ordering::Relaxed),
            committed_sequence: self.committed_sequence.load(Ordering::Relaxed),
            continuous_committed_watermark: self
                .continuous_committed_watermark
                .load(Ordering::Relaxed),
        }
    }

    /// Compute the shutdown reconciliation counters.
    ///
    /// After the writer has stopped, the sequence tracker is stable, so this
    /// produces an exact split of accepted sequences into committed
    /// (`watermark`), permanently dropped, and still-pending.  The item-level
    /// counters (`accepted`/`committed`/`dropped`) are included alongside for
    /// operators comparing against the runtime metrics.
    pub fn reconciliation(&self) -> HighFrequencyReconciliation {
        let snap = self.snapshot();
        let (watermark, dropped_in_gap) = {
            let tracker = self.sequence_tracker.lock().unwrap();
            (
                tracker.watermark(),
                tracker.count_dropped_up_to(snap.last_accepted_sequence),
            )
        };
        let pending = snap
            .last_accepted_sequence
            .saturating_sub(watermark)
            .saturating_sub(dropped_in_gap);
        HighFrequencyReconciliation {
            accepted: snap.received,
            committed: snap.committed,
            dropped: snap.dropped,
            pending,
            watermark,
            last_accepted_sequence: snap.last_accepted_sequence,
        }
    }

    /// Reset all counters (used after snapshot extraction for cumulative deltas).
    pub fn reset(&self) {
        self.received.store(0, Ordering::Relaxed);
        self.committed.store(0, Ordering::Relaxed);
        self.dropped.store(0, Ordering::Relaxed);
        self.retrying.store(0, Ordering::Relaxed);
        self.oldest_batch_at.store(0, Ordering::Relaxed);
        self.received_points.store(0, Ordering::Relaxed);
        self.committed_points.store(0, Ordering::Relaxed);
        self.dropped_points.store(0, Ordering::Relaxed);
        self.queue_full_count.store(0, Ordering::Relaxed);
        self.last_database_error_at.store(0, Ordering::Relaxed);
        self.admission_sequence.store(1, Ordering::Relaxed);
        self.last_accepted_sequence.store(0, Ordering::Relaxed);
        self.committed_sequence.store(0, Ordering::Relaxed);
        self.continuous_committed_watermark
            .store(0, Ordering::Relaxed);
        *self.sequence_tracker.lock().unwrap() = SequenceTracker::new();
    }
}

/// Point-in-time copy of [`HighFrequencyStats`]. Exportable over JSON.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HighFrequencyStatsSnapshot {
    pub received: u64,
    pub committed: u64,
    pub dropped: u64,
    pub retrying: u64,
    pub oldest_batch_at: u64,
    // ── Point-level metrics ──────────────────────────────
    pub received_points: u64,
    pub committed_points: u64,
    pub dropped_points: u64,
    pub queue_full_count: u64,
    pub last_database_error_at: u64,
    // ── Sequence counters ────────────────────────────────
    pub admission_sequence: u64,
    pub last_accepted_sequence: u64,
    pub committed_sequence: u64,
    pub continuous_committed_watermark: u64,
}

/// Shutdown reconciliation for the high-frequency writer.
///
/// Produced by [`HighFrequencyStats::reconciliation`] after the writer has
/// stopped.  Emitted on graceful shutdown so operators can verify how many
/// items were accepted, durably committed, permanently dropped, and left
/// pending, alongside the sequence watermark and last accepted sequence.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HighFrequencyReconciliation {
    /// Items accepted into a queue (main or overflow) via `enqueue`.
    pub accepted: u64,
    /// Items durably committed to PostgreSQL.
    pub committed: u64,
    /// Items permanently dropped (enqueue overflow or retry exhaustion).
    pub dropped: u64,
    /// Accepted sequences neither committed nor dropped at exit
    /// (`last_accepted_sequence - watermark - dropped_in_gap`).
    pub pending: u64,
    /// Continuous committed watermark — every sequence <= this value is
    /// durably committed.
    pub watermark: u64,
    /// Last admission sequence accepted by the writer.
    pub last_accepted_sequence: u64,
}

// ── EnqueueOutcome ───────────────────────────────────────────────────────────

/// Result of enqueuing a high-frequency telemetry item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// Item was accepted into the main bounded channel.
    MainQueue,
    /// Item was accepted into the overflow queue (main queue was full).
    OverflowQueue,
    /// Item was dropped because both main and overflow queues were full.
    Dropped,
}

// ── Utilities ────────────────────────────────────────────────────────────────

/// Unix-millis timestamp helper.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_item(kind: HighFrequencyKind, user_id: i32) -> HighFrequencyItem {
        let event_id = uuid::Uuid::new_v4().to_string();
        HighFrequencyItem {
            kind,
            round_id: "round-1".to_string(),
            user_id,
            payload: json!({
                "event_id": event_id,
                "room_id": "room-1",
                "round_id": "round-1",
                "user_id": user_id,
                "count": 3,
                "data": [
                    {"time": 1.0, "x": 0.1, "y": 0.2},
                    {"time": 1.5, "x": 0.3, "y": 0.4},
                    {"time": 2.0, "x": 0.5, "y": 0.6},
                ],
            }),
            created_at_ms: now_ms(),
            admission_seq: 0,
        }
    }

    #[test]
    fn item_accessors_extract_from_payload() {
        let item = make_item(HighFrequencyKind::Touch, 42);
        assert_eq!(item.event_id().len(), 36);
        assert_eq!(item.room_id(), Some("room-1".to_string()));
        assert_eq!(item.item_count(), 3);
    }

    #[test]
    fn kind_as_str_returns_lowercase() {
        assert_eq!(HighFrequencyKind::Touch.as_str(), "touch");
        assert_eq!(HighFrequencyKind::Judge.as_str(), "judge");
    }

    #[test]
    fn count_dropped_up_to_counts_only_accepted_range() {
        let mut tracker = SequenceTracker::new();
        // Seq 1-3 committed, then 4-5 dropped, 6 pending, 7-8 dropped.
        tracker.mark_committed(1, 3);
        tracker.mark_dropped(4);
        tracker.mark_dropped(5);
        tracker.mark_dropped(7);
        tracker.mark_dropped(8);
        assert_eq!(tracker.watermark(), 3);
        // Dropped in (3, 6] = {4,5} => 2.  Seq 7-8 are past the target.
        assert_eq!(tracker.count_dropped_up_to(6), 2);
        // Target past the last dropped seq includes {4,5,7,8} => 4.
        assert_eq!(tracker.count_dropped_up_to(9), 4);
        // Target at/below the watermark finds nothing.
        assert_eq!(tracker.count_dropped_up_to(3), 0);
        assert_eq!(tracker.count_dropped_up_to(0), 0);
        // A dropped interval overlapping the watermark range still counts
        // fully: mark 2 as dropped would already have halted the watermark.
        let mut t2 = SequenceTracker::new();
        t2.mark_committed(1, 1);
        t2.mark_dropped(2);
        t2.mark_committed(3, 4);
        assert_eq!(t2.watermark(), 1);
        assert_eq!(t2.count_dropped_up_to(4), 1);
    }

    #[test]
    fn reconciliation_splits_accepted_into_committed_dropped_pending() {
        let stats = HighFrequencyStats {
            received: AtomicU64::new(10),
            committed: AtomicU64::new(6),
            dropped: AtomicU64::new(2),
            retrying: AtomicU64::new(0),
            oldest_batch_at: AtomicU64::new(0),
            received_points: AtomicU64::new(30),
            committed_points: AtomicU64::new(18),
            dropped_points: AtomicU64::new(6),
            queue_full_count: AtomicU64::new(0),
            last_database_error_at: AtomicU64::new(0),
            admission_sequence: AtomicU64::new(11),
            last_accepted_sequence: AtomicU64::new(10),
            committed_sequence: AtomicU64::new(10),
            continuous_committed_watermark: AtomicU64::new(6),
            sequence_tracker: Mutex::new(SequenceTracker::new()),
        };
        // Simulate a shutdown that committed 1-6, dropped 7-8, left 9-10 pending.
        {
            let mut t = stats.sequence_tracker.lock().unwrap();
            t.mark_committed(1, 6);
            t.mark_dropped(7);
            t.mark_dropped(8);
        }
        let r = stats.reconciliation();
        assert_eq!(r.accepted, 10);
        assert_eq!(r.watermark, 6);
        assert_eq!(r.dropped, 2);
        assert_eq!(r.pending, 2); // seq 9, 10
        assert_eq!(r.last_accepted_sequence, 10);
    }

    #[test]
    fn stats_snapshot_is_consistent() {
        let stats = HighFrequencyStats {
            received: AtomicU64::new(10),
            committed: AtomicU64::new(8),
            dropped: AtomicU64::new(2),
            retrying: AtomicU64::new(1),
            oldest_batch_at: AtomicU64::new(12345),
            received_points: AtomicU64::new(30),
            committed_points: AtomicU64::new(24),
            dropped_points: AtomicU64::new(6),
            queue_full_count: AtomicU64::new(3),
            last_database_error_at: AtomicU64::new(67890),
            admission_sequence: AtomicU64::new(100),
            last_accepted_sequence: AtomicU64::new(99),
            committed_sequence: AtomicU64::new(95),
            continuous_committed_watermark: AtomicU64::new(80),
            sequence_tracker: Mutex::new(SequenceTracker::new()),
        };
        let snap = stats.snapshot();
        assert_eq!(snap.received, 10);
        assert_eq!(snap.committed, 8);
        assert_eq!(snap.dropped, 2);
        assert_eq!(snap.retrying, 1);
        assert_eq!(snap.oldest_batch_at, 12345);
        assert_eq!(snap.received_points, 30);
        assert_eq!(snap.committed_points, 24);
        assert_eq!(snap.dropped_points, 6);
        assert_eq!(snap.queue_full_count, 3);
        assert_eq!(snap.last_database_error_at, 67890);
        assert_eq!(snap.admission_sequence, 100);
        assert_eq!(snap.last_accepted_sequence, 99);
        assert_eq!(snap.committed_sequence, 95);
        assert_eq!(snap.continuous_committed_watermark, 80);
    }
}
