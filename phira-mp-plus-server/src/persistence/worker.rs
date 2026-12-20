//! Runtime persistence writer backed directly by PostgreSQL.
//!
//! PostgreSQL is the single persistence authority. Events enter one ordered,
//! bounded in-process queue and the worker writes each one through the
//! concrete `DbManager` transaction method:
//!
//! - **Authoritative events** (user/round/room state) reply only after the
//!   PostgreSQL commit succeeds, so the producer's success means "committed".
//!   A write that still fails after its bounded retry budget returns an error
//!   to the producer and latches the worker as degraded until a later
//!   authoritative commit succeeds.
//! - **Best-effort events** (audit/statistics/benchmark) are admitted without
//!   waiting for the database write and are dropped, with counters, when the
//!   queue is saturated or the write fails.
//!
//! There is no local write-ahead log or dead-letter journal. `Flush` and
//! `Shutdown` are ordered control messages: because the channel is FIFO, the
//! worker answers them only after every earlier event has been processed.

use crate::db::DbManager;
use crate::persistence::message::PersistenceEvent;
use crate::persistence::pipeline::{persist_event, PersistOutcome};
use crate::persistence::stats::{
    record_authoritative_failure, record_best_effort_failure, record_db_dispatch_failure,
    record_db_dispatch_success, record_dropped, record_processed, record_queued, PersistenceStats,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};
use tracing::{info, warn};

enum WorkerMessage {
    Event {
        event: PersistenceEvent,
        reply: Option<oneshot::Sender<Result<(), PersistenceError>>>,
    },
    Flush {
        reply: oneshot::Sender<Result<(), String>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<(), String>>,
    },
}

/// Error returned when an authoritative persistence write did not commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceError {
    kind: String,
    message: String,
}

impl PersistenceError {
    fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }

    /// Logical event kind (for example `user_offline` or `round_completed`).
    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for PersistenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for PersistenceError {}

/// Point-in-time persistence health exposed to readiness probes.
///
/// This is a read-only mirror of worker state. Reading it never changes
/// persistence behavior and never performs database I/O.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PersistenceHealth {
    /// An authoritative write failed after its retry budget and no later
    /// authoritative commit has succeeded yet.
    pub degraded: bool,
    /// The worker has been closed for admission (shutdown in progress).
    pub closed: bool,
    /// Events currently accepted but not yet processed (queued + in flight).
    pub pending: usize,
    /// Bounded queue capacity (`0` for an inert sandbox worker).
    pub capacity: usize,
}

#[derive(Debug)]
pub struct PersistenceWorker {
    tx: mpsc::Sender<WorkerMessage>,
    /// Serializes admission and shutdown so nothing can be accepted behind a
    /// Shutdown control message and then remain unprocessed.
    send_gate: Arc<Mutex<()>>,
    closed: AtomicBool,
    /// Inert sandbox mode: accept and discard every event without touching
    /// PostgreSQL. Only isolated sandboxes (see `benchmark::sandbox`) construct
    /// a worker in this mode; production always spawns a database-backed worker.
    sink_disabled: AtomicBool,
    stats: Arc<RwLock<PersistenceStats>>,
    /// Set when an authoritative PostgreSQL write fails after retries; cleared
    /// by the next successful authoritative commit.
    degraded: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    capacity: usize,
}

/// Ordered worker loop: every event is written directly to PostgreSQL before
/// the next message is handled.
async fn run_worker_loop(
    rx: &mut mpsc::Receiver<WorkerMessage>,
    db: &DbManager,
    stats: &Arc<RwLock<PersistenceStats>>,
    degraded: &Arc<AtomicBool>,
    pending: &Arc<AtomicUsize>,
) {
    while let Some(message) = rx.recv().await {
        match message {
            WorkerMessage::Event { event, reply } => {
                pending.fetch_sub(1, Ordering::AcqRel);
                let kind = event.kind();
                let summary = event.summary();
                let authoritative = event.is_authoritative();
                match persist_event(db, &event).await {
                    PersistOutcome::Committed {
                        pipeline,
                        elapsed_ms,
                    } => {
                        record_db_dispatch_success(stats, pipeline, elapsed_ms).await;
                        record_processed(stats, kind, summary).await;
                        if authoritative {
                            degraded.store(false, Ordering::Release);
                        }
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                    }
                    PersistOutcome::Failed {
                        pipeline,
                        elapsed_ms,
                        error,
                    } => {
                        record_db_dispatch_failure(
                            stats,
                            pipeline,
                            elapsed_ms,
                            error.clone(),
                        )
                        .await;
                        record_processed(stats, kind.clone(), summary.clone()).await;
                        if authoritative {
                            degraded.store(true, Ordering::Release);
                            record_authoritative_failure(
                                stats,
                                kind.clone(),
                                summary,
                                error.clone(),
                            )
                            .await;
                            warn!(
                                kind = %kind,
                                %error,
                                "authoritative persistence write failed; producer receives an error"
                            );
                        } else {
                            record_best_effort_failure(
                                stats,
                                kind.clone(),
                                summary,
                                error.clone(),
                            )
                            .await;
                            warn!(
                                kind = %kind,
                                %error,
                                "best-effort persistence write failed; event dropped"
                            );
                        }
                        if let Some(reply) = reply {
                            let _ = reply.send(Err(PersistenceError::new(kind, error)));
                        }
                    }
                }
            }
            WorkerMessage::Flush { reply } => {
                // The channel is FIFO: every event admitted before this control
                // message has already been processed (or dropped) above.
                let _ = reply.send(Ok(()));
            }
            WorkerMessage::Shutdown { reply } => {
                let _ = reply.send(Ok(()));
                info!("persistence worker shut down");
                break;
            }
        }
    }
}

impl PersistenceWorker {
    /// Build an inert worker that accepts and discards all events.
    ///
    /// No background task or PostgreSQL pool is touched. This exists solely
    /// for isolated sandboxes (benchmark) where a `PlusServerState` requires a
    /// `PersistenceWorker` field but must not persist anything. Production must
    /// use [`Self::spawn`].
    pub fn noop() -> Arc<Self> {
        let (tx, _rx) = mpsc::channel(16);
        Arc::new(Self {
            tx,
            send_gate: Arc::new(Mutex::new(())),
            closed: AtomicBool::new(false),
            sink_disabled: AtomicBool::new(true),
            stats: Arc::new(RwLock::new(PersistenceStats::default())),
            degraded: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(AtomicUsize::new(0)),
            capacity: 0,
        })
    }

    /// Spawn the ordered PostgreSQL writer task behind a bounded queue.
    pub fn spawn(queue_capacity: usize, db: DbManager) -> Arc<Self> {
        let capacity = queue_capacity.max(16);
        let (tx, mut rx) = mpsc::channel::<WorkerMessage>(capacity);
        let stats = Arc::new(RwLock::new(PersistenceStats {
            capacity,
            ..PersistenceStats::default()
        }));
        let worker_stats = Arc::clone(&stats);
        let degraded = Arc::new(AtomicBool::new(false));
        let worker_degraded = Arc::clone(&degraded);
        let pending = Arc::new(AtomicUsize::new(0));
        let worker_pending = Arc::clone(&pending);

        crate::supervisor_actor::spawn_critical("persistence-worker", async move {
            run_worker_loop(
                &mut rx,
                &db,
                &worker_stats,
                &worker_degraded,
                &worker_pending,
            )
            .await;
        });

        Arc::new(Self {
            tx,
            send_gate: Arc::new(Mutex::new(())),
            closed: AtomicBool::new(false),
            sink_disabled: AtomicBool::new(false),
            stats,
            degraded,
            pending,
            capacity,
        })
    }

    /// Persist one event.
    ///
    /// Authoritative events wait for the PostgreSQL commit and return `Err`
    /// when the write fails. Best-effort events are admitted without waiting
    /// for the database; queue overflow or write failure drops them and is
    /// counted in [`PersistenceStats`]. `Err` is returned when the worker is
    /// shutting down or its queue is closed.
    pub async fn enqueue(&self, event: PersistenceEvent) -> Result<(), PersistenceError> {
        if self.sink_disabled.load(Ordering::Acquire) || event.is_benchmark_artifact() {
            return Ok(());
        }
        let authoritative = event.is_authoritative();
        let kind = event.kind();
        let summary = event.summary();
        let send_guard = self.send_gate.lock().await;
        if self.closed.load(Ordering::Acquire) {
            drop(send_guard);
            record_dropped(
                &self.stats,
                kind.clone(),
                summary,
                "persistence worker is shutting down".to_string(),
            )
            .await;
            return Err(PersistenceError::new(
                kind,
                "persistence worker is shutting down",
            ));
        }
        if authoritative {
            let (reply, reply_rx) = oneshot::channel();
            self.pending.fetch_add(1, Ordering::AcqRel);
            if self
                .tx
                .send(WorkerMessage::Event {
                    event,
                    reply: Some(reply),
                })
                .await
                .is_err()
            {
                self.pending.fetch_sub(1, Ordering::AcqRel);
                drop(send_guard);
                record_dropped(
                    &self.stats,
                    kind.clone(),
                    summary,
                    "persistence worker channel is closed".to_string(),
                )
                .await;
                return Err(PersistenceError::new(
                    kind,
                    "persistence worker channel is closed",
                ));
            }
            record_queued(&self.stats, kind.clone(), summary).await;
            drop(send_guard);
            return match reply_rx.await {
                Ok(result) => result,
                Err(_) => {
                    record_dropped(
                        &self.stats,
                        kind.clone(),
                        "reply channel closed".to_string(),
                        "persistence worker stopped before acknowledging the write".to_string(),
                    )
                    .await;
                    Err(PersistenceError::new(
                        kind,
                        "persistence worker stopped before acknowledging the write",
                    ))
                }
            };
        }
        // Best-effort admission: never block the producer on queue capacity.
        self.pending.fetch_add(1, Ordering::AcqRel);
        match self.tx.try_send(WorkerMessage::Event {
            event,
            reply: None,
        }) {
            Ok(()) => {
                drop(send_guard);
                record_queued(&self.stats, kind, summary).await;
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.pending.fetch_sub(1, Ordering::AcqRel);
                drop(send_guard);
                record_dropped(
                    &self.stats,
                    kind,
                    summary,
                    "persistence queue is full; best-effort event dropped".to_string(),
                )
                .await;
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.pending.fetch_sub(1, Ordering::AcqRel);
                drop(send_guard);
                record_dropped(
                    &self.stats,
                    kind.clone(),
                    summary,
                    "persistence worker channel is closed".to_string(),
                )
                .await;
                Err(PersistenceError::new(
                    kind,
                    "persistence worker channel is closed",
                ))
            }
        }
    }

    /// Wait until every event admitted before this call has been processed.
    ///
    /// The control message enters the same FIFO queue as events, so the reply
    /// is sent only after all earlier events finished their PostgreSQL write
    /// attempt (or were dropped).
    pub async fn flush(&self, timeout: Duration) -> Result<(), String> {
        if self.sink_disabled.load(Ordering::Acquire) {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        // A single absolute deadline covers send_gate acquisition + control
        // send + worker processing + reply.
        let deadline = Instant::now() + timeout;
        let remaining = move || deadline.saturating_duration_since(Instant::now());
        {
            let _send_guard = tokio::time::timeout(remaining(), self.send_gate.lock())
                .await
                .map_err(|_| "persistence flush timed out acquiring send gate".to_string())?;
            if self.closed.load(Ordering::Acquire) {
                return Err("persistence worker is shutting down".to_string());
            }
            tokio::time::timeout(remaining(), self.tx.send(WorkerMessage::Flush { reply }))
                .await
                .map_err(|_| "persistence flush timed out sending control".to_string())?
                .map_err(|_| "persistence worker is closed".to_string())?;
        }
        tokio::time::timeout(remaining(), rx)
            .await
            .map_err(|_| "persistence flush timed out".to_string())?
            .map_err(|_| "persistence flush acknowledgement was dropped".to_string())?
    }

    /// Drain accepted events, then stop the worker and close admission.
    pub async fn shutdown(&self, timeout: Duration) -> Result<(), String> {
        if self.sink_disabled.load(Ordering::Acquire) {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        let deadline = Instant::now() + timeout;
        let remaining = move || deadline.saturating_duration_since(Instant::now());
        {
            let _send_guard = tokio::time::timeout(remaining(), self.send_gate.lock())
                .await
                .map_err(|_| "persistence shutdown timed out acquiring send gate".to_string())?;
            if self.closed.swap(true, Ordering::AcqRel) {
                return Ok(());
            }
            match tokio::time::timeout(
                remaining(),
                self.tx.send(WorkerMessage::Shutdown { reply }),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    self.closed.store(false, Ordering::Release);
                    return Err("persistence worker is closed".to_string());
                }
                Err(_) => {
                    self.closed.store(false, Ordering::Release);
                    return Err("persistence shutdown timed out sending control".to_string());
                }
            }
        }
        let result = match tokio::time::timeout(remaining(), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("persistence shutdown acknowledgement was dropped".to_string()),
            Err(_) => Err("persistence shutdown timed out".to_string()),
        };
        if let Err(error) = result {
            self.closed.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }

    pub async fn stats(&self) -> PersistenceStats {
        let mut stats = self.stats.read().await.clone();
        stats.refresh_derived();
        stats
    }

    /// Snapshot persistence health for readiness probes.
    ///
    /// Cheap and non-blocking: every field is an atomic load, so probes cannot
    /// block admissions or database writes.
    pub fn health(&self) -> PersistenceHealth {
        PersistenceHealth {
            degraded: self.degraded.load(Ordering::Acquire),
            closed: self.closed.load(Ordering::Acquire),
            pending: self.pending.load(Ordering::Acquire),
            capacity: self.capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a handle around an unspawned channel so admission/health behavior
    /// can be tested without a database or background task.
    fn test_worker(capacity: usize) -> (PersistenceWorker, mpsc::Receiver<WorkerMessage>) {
        let (tx, rx) = mpsc::channel(capacity);
        let worker = PersistenceWorker {
            tx,
            send_gate: Arc::new(Mutex::new(())),
            closed: AtomicBool::new(false),
            sink_disabled: AtomicBool::new(false),
            stats: Arc::new(RwLock::new(PersistenceStats {
                capacity,
                ..PersistenceStats::default()
            })),
            degraded: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(AtomicUsize::new(0)),
            capacity,
        };
        (worker, rx)
    }

    /// 负对照：沙箱 worker 必须接受后丢弃，不写 PostgreSQL，
    /// 且 flush/shutdown 不依赖后台任务。
    #[tokio::test]
    async fn noop_worker_accepts_and_discards_without_io() {
        let worker = PersistenceWorker::noop();
        let event = PersistenceEvent::RoomSnapshot {
            room_id: "__pmp_bench_sandbox".to_string(),
            payload: Arc::new(serde_json::json!({"sandbox": true})),
        };
        assert!(worker.enqueue(event).await.is_ok());
        assert!(worker.flush(Duration::from_millis(1)).await.is_ok());
        assert!(worker.shutdown(Duration::from_millis(1)).await.is_ok());
    }

    #[test]
    fn health_snapshot_reflects_degraded_closed_and_pending() {
        let (worker, _rx) = test_worker(64);
        let healthy = worker.health();
        assert!(!healthy.degraded);
        assert!(!healthy.closed);
        assert_eq!(healthy.pending, 0);
        assert_eq!(healthy.capacity, 64);

        worker.degraded.store(true, Ordering::Release);
        assert!(worker.health().degraded);
        worker.degraded.store(false, Ordering::Release);
        assert!(!worker.health().degraded);

        worker.closed.store(true, Ordering::Release);
        assert!(worker.health().closed);

        worker.pending.store(7, Ordering::Release);
        assert_eq!(worker.health().pending, 7);
    }

    #[tokio::test]
    async fn closed_worker_rejects_enqueue_and_counts_drop() {
        let (worker, _rx) = test_worker(16);
        worker.closed.store(true, Ordering::Release);
        let event = PersistenceEvent::UserOffline {
            user_id: 42,
            server_instance_id: "inst-1".to_string(),
            session_id: "sess-1".to_string(),
            occurred_at: 1_000,
        };
        let error = worker
            .enqueue(event)
            .await
            .expect_err("closed worker must reject enqueue");
        assert_eq!(error.kind(), "user_offline");
        assert!(error.message().contains("shutting down"));
        let stats = worker.stats().await;
        assert_eq!(stats.dropped, 1);
        assert_eq!(stats.queued, 0);
        assert_eq!(worker.health().pending, 0);
    }

    #[tokio::test]
    async fn best_effort_events_drop_without_blocking_when_queue_is_full() {
        let (worker, _rx) = test_worker(1);
        let first = PersistenceEvent::server_event("room_joined", serde_json::json!({}));
        worker
            .enqueue(first)
            .await
            .expect("first best-effort event fits the queue");
        let second = PersistenceEvent::server_event("room_left", serde_json::json!({}));
        worker
            .enqueue(second)
            .await
            .expect("overflow must drop best-effort events without blocking");

        let stats = worker.stats().await;
        assert_eq!(stats.queued, 1);
        assert_eq!(stats.dropped, 1);
        assert_eq!(stats.pending, 1);
        assert_eq!(worker.health().pending, 1);
    }

    #[tokio::test]
    async fn authoritative_enqueue_waits_for_commit_acknowledgement() {
        let (worker, mut rx) = test_worker(4);
        let enqueue = worker.enqueue(PersistenceEvent::RoomSnapshot {
            room_id: "room-a".to_string(),
            payload: Arc::new(serde_json::json!({"room_seq": 1})),
        });
        let acknowledge = async {
            let Some(WorkerMessage::Event { reply, .. }) = rx.recv().await else {
                panic!("worker must receive the event");
            };
            assert_eq!(worker.health().pending, 1);
            reply
                .expect("authoritative events expect a reply")
                .send(Ok(()))
                .expect("reply receiver is alive");
        };
        let (result, ()) = tokio::join!(enqueue, acknowledge);
        result.expect("commit acknowledgement is success");
        assert_eq!(worker.health().pending, 0);
        assert!(!worker.health().degraded);
    }

    #[tokio::test]
    async fn authoritative_enqueue_propagates_worker_failure_and_degrades() {
        let (worker, mut rx) = test_worker(4);
        let enqueue = worker.enqueue(PersistenceEvent::RoundCompleted {
            round_uuid: "round-1".to_string(),
            room_id: "room-a".to_string(),
            event_id: "event-1".to_string(),
            results: Vec::new(),
            finished_at: 1_000,
            aborted_users: Vec::new(),
        });
        let fail = async {
            let Some(WorkerMessage::Event { reply, .. }) = rx.recv().await else {
                panic!("worker must receive the event");
            };
            worker.degraded.store(true, Ordering::Release);
            reply
                .expect("authoritative events expect a reply")
                .send(Err(PersistenceError::new(
                    "round_completed",
                    "database write failed",
                )))
                .expect("reply receiver is alive");
        };
        let (result, ()) = tokio::join!(enqueue, fail);
        let error = result.expect_err("failed commit must be reported to the producer");
        assert_eq!(error.kind(), "round_completed");
        assert!(worker.health().degraded);
        assert_eq!(worker.health().pending, 0);
    }

    #[tokio::test]
    async fn flush_and_shutdown_wait_for_ordered_worker_reply() {
        let (worker, mut rx) = test_worker(4);
        let flush = worker.flush(Duration::from_secs(1));
        let reply_flush = async {
            let Some(WorkerMessage::Flush { reply }) = rx.recv().await else {
                panic!("worker must receive the flush control");
            };
            reply.send(Ok(())).expect("flush reply receiver is alive");
        };
        let (flush_result, ()) = tokio::join!(flush, reply_flush);
        assert!(flush_result.is_ok());

        let shutdown = worker.shutdown(Duration::from_secs(1));
        let reply_shutdown = async {
            let Some(WorkerMessage::Shutdown { reply }) = rx.recv().await else {
                panic!("worker must receive the shutdown control");
            };
            reply
                .send(Ok(()))
                .expect("shutdown reply receiver is alive");
        };
        let (shutdown_result, ()) = tokio::join!(shutdown, reply_shutdown);
        assert!(shutdown_result.is_ok());
        assert!(worker.health().closed);
    }
}
