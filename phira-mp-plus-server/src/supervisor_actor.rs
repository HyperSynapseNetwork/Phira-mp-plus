//! Process task supervisor.
//!
//! Long-running background tasks register here so completion and panic are
//! observed instead of becoming detached. Tasks may be marked `Critical`;
//! unexpected completion of a critical task before the process enters its
//! shutdown phase moves the supervisor to a degraded state and records the
//! failure. The supervisor never silently restarts a task whose side effects
//! may not be idempotent.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

const MAX_RECENT_FAILURES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShutdownOrder {
    /// Network listeners (accept new connections). Stopped first.
    Listeners = 0,
    /// Active game sessions. Stopped second.
    Sessions = 1,
    /// Room actors and mailboxes. Stopped third.
    Rooms = 2,
    /// WASM plugin runtime. Stopped fourth.
    Plugins = 3,
    /// Persistence worker + WAL. Stopped fifth.
    Persistence = 4,
    /// Telemetry batcher. Stopped last.
    Telemetry = 5,
    /// No specific ordering (default).
    Unordered = 99,
}

impl ShutdownOrder {
    pub fn label(self) -> &'static str {
        match self {
            Self::Listeners => "listeners",
            Self::Sessions => "sessions",
            Self::Rooms => "rooms",
            Self::Plugins => "plugins",
            Self::Persistence => "persistence",
            Self::Telemetry => "telemetry",
            Self::Unordered => "unordered",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskCriticality {
    BestEffort,
    Critical,
}

impl TaskCriticality {
    fn is_critical(self) -> bool {
        matches!(self, Self::Critical)
    }
}

struct ChildTask {
    name: String,
    criticality: TaskCriticality,
    shutdown_order: ShutdownOrder,
    handle: tokio::task::JoinHandle<()>,
}

/// Outcome of one ordered supervisor shutdown.
///
/// `stopped` counts tasks whose `JoinHandle` was observed to finish
/// successfully (including cancellation), not the number of tasks that were
/// merely handed to `abort()`. Any non-zero failure or timeout makes the
/// report unclean so the process can return a non-zero exit code.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    pub total: usize,
    pub stopped: usize,
    /// Tasks that did not reach a terminal state within the shared deadline.
    pub timed_out: Vec<String>,
    /// Tasks that panicked or returned a join error during shutdown.
    pub failed: Vec<String>,
    /// Tasks aborted after the deadline was exhausted; their termination was
    /// not confirmed.
    pub not_waited: Vec<String>,
    /// The supervisor itself could not be contacted or did not answer.
    pub supervisor_error: Option<String>,
}

impl ShutdownReport {
    fn new(total: usize) -> Self {
        Self {
            total,
            ..Self::default()
        }
    }

    fn unavailable(error: impl Into<String>) -> Self {
        Self {
            supervisor_error: Some(error.into()),
            ..Self::default()
        }
    }

    pub fn is_clean(&self) -> bool {
        self.supervisor_error.is_none()
            && self.stopped == self.total
            && self.timed_out.is_empty()
            && self.failed.is_empty()
            && self.not_waited.is_empty()
    }

    pub fn failure_summary(&self) -> String {
        if self.is_clean() {
            return "clean".to_string();
        }
        let mut parts = Vec::new();
        if let Some(error) = &self.supervisor_error {
            parts.push(format!("supervisor error: {error}"));
        }
        if self.stopped != self.total {
            parts.push(format!("stopped {}/{} tasks", self.stopped, self.total));
        }
        if !self.failed.is_empty() {
            parts.push(format!("failed: {}", self.failed.join(", ")));
        }
        if !self.timed_out.is_empty() {
            parts.push(format!("timed out: {}", self.timed_out.join(", ")));
        }
        if !self.not_waited.is_empty() {
            parts.push(format!(
                "deadline exhausted without confirmation: {}",
                self.not_waited.join(", ")
            ));
        }
        parts.join("; ")
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct SupervisorFailure {
    pub task: String,
    pub critical: bool,
    pub outcome: String,
    pub observed_at_ms: u64,
}

#[allow(dead_code)]
pub(crate) enum SupervisorCmd {
    Status {
        reply: oneshot::Sender<SupervisorStatus>,
    },
    Register {
        id: u64,
        name: String,
        criticality: TaskCriticality,
        shutdown_order: ShutdownOrder,
        handle: tokio::task::JoinHandle<()>,
    },
    ReportFailure {
        task: String,
        critical: bool,
        outcome: String,
    },
    Shutdown {
        timeout: Duration,
        reply: oneshot::Sender<ShutdownReport>,
    },
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct SupervisorStatus {
    pub shutdown_requested: bool,
    pub degraded: bool,
    pub critical_failures: u64,
    pub children: Vec<(String, bool, bool)>,
    pub recent_failures: Vec<SupervisorFailure>,
}

#[derive(Clone)]
struct SupervisorHandle {
    generation: u64,
    tx: mpsc::Sender<SupervisorCmd>,
}

static SUPERVISOR: once_cell::sync::Lazy<std::sync::RwLock<Option<SupervisorHandle>>> =
    once_cell::sync::Lazy::new(|| std::sync::RwLock::new(None));
static NEXT_SUPERVISOR_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);
static SHUTDOWN_PHASE: AtomicBool = AtomicBool::new(false);
static CRITICAL_FAILURES: AtomicU64 = AtomicU64::new(0);
/// Subsystem degradations that may clear themselves once the dependency
/// recovers (for example the server-instance heartbeat). This is deliberately
/// separate from [`CRITICAL_FAILURES`]: a critical task exit is permanent,
/// while a transient dependency outage must not lock readiness forever.
static RECOVERABLE_DEGRADATIONS: once_cell::sync::Lazy<std::sync::RwLock<HashMap<String, String>>> =
    once_cell::sync::Lazy::new(|| std::sync::RwLock::new(HashMap::new()));

fn current_sender() -> Option<mpsc::Sender<SupervisorCmd>> {
    SUPERVISOR
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .map(|handle| handle.tx.clone())
}

fn clear_supervisor(generation: u64) {
    let mut guard = SUPERVISOR
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard
        .as_ref()
        .map(|handle| handle.generation == generation)
        .unwrap_or(false)
    {
        *guard = None;
    }
}

/// Initialize the process-wide supervisor. A completed supervisor can be
/// recreated in the same process, which keeps integration tests and embedded
/// lifecycle restarts from inheriting a permanently closed sender.
pub fn init() {
    let mut guard = SUPERVISOR
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard
        .as_ref()
        .map(|handle| !handle.tx.is_closed())
        .unwrap_or(false)
    {
        return;
    }

    let generation = NEXT_SUPERVISOR_GENERATION.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel::<SupervisorCmd>(256);
    *guard = Some(SupervisorHandle {
        generation,
        tx: tx.clone(),
    });
    SHUTDOWN_PHASE.store(false, Ordering::Release);
    CRITICAL_FAILURES.store(0, Ordering::Release);
    RECOVERABLE_DEGRADATIONS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    drop(guard);

    tokio::spawn(async move {
        run_supervisor(rx).await;
        clear_supervisor(generation);
    });
}

/// Mark the beginning of the ordered process shutdown phase. Critical tasks
/// that finish after this point are treated as expected shutdown completion.
pub fn begin_shutdown() {
    SHUTDOWN_PHASE.store(true, Ordering::Release);
}

/// Number of unexpected critical task exits observed in this process.
pub fn critical_failure_count() -> u64 {
    CRITICAL_FAILURES.load(Ordering::Acquire)
}

pub fn is_degraded() -> bool {
    critical_failure_count() > 0
        || !RECOVERABLE_DEGRADATIONS
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
}

/// Record a degradation that can heal once its dependency recovers.
///
/// Unlike [`report_critical_failure`], the signal is not folded into the
/// permanent critical counter: callers that observe a later success must use
/// [`clear_recoverable_degraded`] so readiness can return to `ready` without a
/// process restart.
pub fn mark_recoverable_degraded(task: impl Into<String>, outcome: impl Into<String>) {
    let task = task.into();
    let outcome = outcome.into();
    warn!(
        task = %task,
        outcome = %outcome,
        "recoverable subsystem degradation reported"
    );
    RECOVERABLE_DEGRADATIONS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(task, outcome);
}

/// Clear a previously reported recoverable degradation.
///
/// Returns `true` when the subsystem was degraded, which lets the caller log
/// the recovery exactly once.
pub fn clear_recoverable_degraded(task: &str) -> bool {
    let removed = RECOVERABLE_DEGRADATIONS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(task)
        .is_some();
    if removed {
        info!(task = %task, "recoverable subsystem degradation cleared");
    }
    removed
}

/// Active recoverable degradation names, sorted for stable diagnostics.
pub fn recoverable_degradations() -> Vec<String> {
    let guard = RECOVERABLE_DEGRADATIONS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut names: Vec<String> = guard.keys().cloned().collect();
    names.sort_unstable();
    names
}

/// Consecutive-failure tracker for a subsystem whose degradation is
/// recoverable.
///
/// The first [`Self::FAILURE_THRESHOLD`] consecutive failures only log a
/// warning; crossing the threshold reports one degradation. A subsequent
/// success reports exactly one recovery and resets the counter, so a healthy
/// heartbeat removes the readiness block instead of leaving it latched until
/// the process restarts.
#[derive(Debug, Default)]
pub struct RecoverableFailureTracker {
    consecutive_failures: u32,
    degraded: bool,
}

impl RecoverableFailureTracker {
    pub const FAILURE_THRESHOLD: u32 = 3;

    pub fn new() -> Self {
        Self::default()
    }

    /// Record one failure. Returns the consecutive-failure count exactly when
    /// the tracker first crosses the degradation threshold.
    pub fn record_failure(&mut self) -> Option<u32> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if !self.degraded && self.consecutive_failures >= Self::FAILURE_THRESHOLD {
            self.degraded = true;
            Some(self.consecutive_failures)
        } else {
            None
        }
    }

    /// Record one success. Returns `true` when the subsystem was degraded and
    /// readiness can recover.
    pub fn record_success(&mut self) -> bool {
        let recovered = self.degraded;
        self.consecutive_failures = 0;
        self.degraded = false;
        recovered
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded
    }
}

async fn run_supervisor(mut rx: mpsc::Receiver<SupervisorCmd>) {
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let mut children: HashMap<u64, ChildTask> = HashMap::new();
    let mut recent_failures = VecDeque::<SupervisorFailure>::new();
    let mut health_tick = tokio::time::interval(Duration::from_secs(1));
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else {
                    begin_shutdown();
                    abort_and_join(&mut children, Duration::from_secs(5)).await;
                    break;
                };
                match command {
                    SupervisorCmd::Status { reply } => {
                        let mut status = children
                            .values()
                            .map(|child| (
                                child.name.clone(),
                                !child.handle.is_finished(),
                                child.criticality.is_critical(),
                            ))
                            .collect::<Vec<_>>();
                        status.sort_by(|a, b| a.0.cmp(&b.0));
                        let _ = reply.send(SupervisorStatus {
                            shutdown_requested: shutdown_flag.load(Ordering::Acquire)
                                || SHUTDOWN_PHASE.load(Ordering::Acquire),
                            degraded: is_degraded(),
                            critical_failures: critical_failure_count(),
                            children: status,
                            recent_failures: recent_failures.iter().cloned().collect(),
                        });
                    }
                    SupervisorCmd::Register { id, name, criticality, shutdown_order, handle } => {
                        if shutdown_flag.load(Ordering::Acquire)
                            || SHUTDOWN_PHASE.load(Ordering::Acquire)
                        {
                            handle.abort();
                            continue;
                        }
                        children.insert(id, ChildTask { name, criticality, shutdown_order, handle });
                    }
                    SupervisorCmd::ReportFailure { task, critical, outcome } => {
                        if !SHUTDOWN_PHASE.load(Ordering::Acquire) {
                            if critical {
                                CRITICAL_FAILURES.fetch_add(1, Ordering::AcqRel);
                            }
                            push_failure(
                                &mut recent_failures,
                                SupervisorFailure {
                                    task,
                                    critical,
                                    outcome,
                                    observed_at_ms: unix_time_ms(),
                                },
                            );
                        }
                    }
                    SupervisorCmd::Shutdown { timeout, reply } => {
                        begin_shutdown();
                        shutdown_flag.store(true, Ordering::Release);
                        let stopped = abort_and_join(&mut children, timeout).await;
                        let _ = reply.send(stopped);
                        break;
                    }
                }
            }
            _ = health_tick.tick() => {
                reap_finished(&mut children, &mut recent_failures).await;
            }
        }
    }
}

async fn reap_finished(
    children: &mut HashMap<u64, ChildTask>,
    recent_failures: &mut VecDeque<SupervisorFailure>,
) {
    let finished = children
        .iter()
        .filter_map(|(id, child)| child.handle.is_finished().then_some(*id))
        .collect::<Vec<_>>();

    for id in finished {
        let Some(child) = children.remove(&id) else {
            continue;
        };
        let expected_shutdown = SHUTDOWN_PHASE.load(Ordering::Acquire);
        let critical = child.criticality.is_critical();
        let outcome = match child.handle.await {
            Ok(()) => {
                debug!(task = %child.name, critical, "supervised task exited");
                "exited".to_string()
            }
            Err(err) if err.is_cancelled() => {
                debug!(task = %child.name, critical, "supervised task was cancelled");
                "cancelled".to_string()
            }
            Err(err) if err.is_panic() => {
                error!(task = %child.name, critical, ?err, "supervised task panicked");
                "panicked".to_string()
            }
            Err(err) => {
                warn!(task = %child.name, critical, ?err, "supervised task failed");
                format!("join_error:{err}")
            }
        };

        if !expected_shutdown && (critical || outcome == "panicked") {
            if critical {
                CRITICAL_FAILURES.fetch_add(1, Ordering::AcqRel);
            }
            push_failure(
                recent_failures,
                SupervisorFailure {
                    task: child.name,
                    critical,
                    outcome,
                    observed_at_ms: unix_time_ms(),
                },
            );
        }
    }
}

fn push_failure(failures: &mut VecDeque<SupervisorFailure>, failure: SupervisorFailure) {
    if failures.len() >= MAX_RECENT_FAILURES {
        failures.pop_front();
    }
    failures.push_back(failure);
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

async fn abort_and_join(
    children: &mut HashMap<u64, ChildTask>,
    timeout: Duration,
) -> ShutdownReport {
    // Sort by shutdown order: lower order = shut down first (Listeners → Sessions → ...)
    let mut tasks = children.drain().map(|(_, child)| child).collect::<Vec<_>>();
    tasks.sort_by_key(|child| child.shutdown_order);
    let mut report = ShutdownReport::new(tasks.len());

    // Log the shutdown sequence for observability
    if !tasks.is_empty() {
        let order_str: Vec<String> = tasks
            .iter()
            .map(|t| format!("{}:{}", t.shutdown_order.label(), t.name))
            .collect();
        info!(sequence = %order_str.join(" → "), "shutting down tasks in order");
    }

    let deadline = Instant::now() + timeout;
    for child in tasks {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // The budget is exhausted: abort the task so it does not outlive
            // the process, but do not claim it stopped successfully.
            warn!(
                task = %child.name,
                order = child.shutdown_order.label(),
                "supervisor shutdown deadline exhausted; aborting without confirmation"
            );
            child.handle.abort();
            report.not_waited.push(child.name);
            continue;
        }

        info!(
            task = %child.name,
            order = child.shutdown_order.label(),
            "stopping supervised task"
        );
        child.handle.abort();
        match tokio::time::timeout(remaining, child.handle).await {
            Ok(Ok(())) => report.stopped += 1,
            Ok(Err(err)) if err.is_cancelled() => report.stopped += 1,
            Ok(Err(err)) if err.is_panic() => {
                warn!(task = %child.name, ?err, "task panicked during shutdown");
                report.failed.push(format!("{}: panicked", child.name));
            }
            Ok(Err(err)) => {
                warn!(task = %child.name, ?err, "task failed during shutdown");
                report.failed.push(format!("{}: {err}", child.name));
            }
            Err(_) => {
                warn!(
                    task = %child.name,
                    order = child.shutdown_order.label(),
                    "task did not stop before shutdown deadline"
                );
                report.timed_out.push(child.name);
            }
        }
    }
    report
}

fn spawn_with_criticality<F>(name: impl Into<String>, criticality: TaskCriticality, future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    init();
    let name = name.into();
    let id = NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed);
    let handle = tokio::spawn(future);
    if SHUTDOWN_PHASE.load(Ordering::Acquire) {
        handle.abort();
        return;
    }
    let Some(tx) = current_sender() else {
        handle.abort();
        return;
    };
    let command = SupervisorCmd::Register {
        id,
        name,
        criticality,
        shutdown_order: ShutdownOrder::Unordered,
        handle,
    };
    match tx.try_send(command) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(command)) => {
            tokio::spawn(async move {
                if let Err(err) = tx.send(command).await {
                    if let SupervisorCmd::Register { handle, .. } = err.0 {
                        handle.abort();
                    }
                }
            });
        }
        Err(mpsc::error::TrySendError::Closed(command)) => {
            if let SupervisorCmd::Register { handle, .. } = command {
                handle.abort();
            }
        }
    }
}

/// Spawn and register a best-effort named task.
pub fn spawn_named<F>(name: impl Into<String>, future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    spawn_with_criticality(name, TaskCriticality::BestEffort, future);
}

/// Spawn a named task with an explicit shutdown order.
pub fn spawn_with_order<F>(name: impl Into<String>, shutdown_order: ShutdownOrder, future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let name = name.into();
    let criticality = TaskCriticality::BestEffort;
    let id = NEXT_TASK_ID.fetch_add(1, Ordering::SeqCst);
    let handle = tokio::spawn({
        let n = name.clone();
        async move {
            future.await;
            info!(task = %n, "supervisor registered task completed");
        }
    });
    let command = SupervisorCmd::Register {
        id,
        name: name.clone(),
        criticality,
        shutdown_order,
        handle,
    };
    let Some(tx) = current_sender() else {
        warn!("supervisor not initialized; task '{name}' is unregistered");
        return;
    };
    match tx.try_send(command) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(command)) => {
            tokio::spawn(async move {
                if let Err(err) = tx.send(command).await {
                    if let SupervisorCmd::Register { handle, .. } = err.0 {
                        handle.abort();
                    }
                }
            });
        }
        Err(mpsc::error::TrySendError::Closed(command)) => {
            if let SupervisorCmd::Register { handle, .. } = command {
                handle.abort();
            }
        }
    }
}

/// Spawn and register a process-critical named task. Unexpected completion
/// before [`begin_shutdown`] marks the supervisor degraded.
pub fn spawn_critical<F>(name: impl Into<String>, future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    spawn_with_criticality(name, TaskCriticality::Critical, future);
}

/// Report a critical subsystem failure that did not terminate its task, such
/// as loss of both the database write and the local dead-letter journal.
pub async fn report_critical_failure(task: impl Into<String>, outcome: impl Into<String>) {
    init();
    let Some(tx) = current_sender() else {
        CRITICAL_FAILURES.fetch_add(1, Ordering::AcqRel);
        return;
    };
    if tx
        .send(SupervisorCmd::ReportFailure {
            task: task.into(),
            critical: true,
            outcome: outcome.into(),
        })
        .await
        .is_err()
    {
        // The supervisor channel itself is unavailable. Preserve the degraded
        // signal in the process-wide counter instead of silently discarding it.
        CRITICAL_FAILURES.fetch_add(1, Ordering::AcqRel);
    }
}

/// Stop all registered background tasks in `ShutdownOrder` sequence and wait
/// for each `JoinHandle` before moving to the next stage. Every task consumes
/// the same deadline budget. The returned report distinguishes successfully
/// stopped tasks from timeouts and join failures so callers can fail the
/// process exit instead of reporting an attempted count as success.
pub async fn shutdown_all(timeout: Duration) -> ShutdownReport {
    begin_shutdown();
    let Some(tx) = current_sender() else {
        return ShutdownReport::unavailable("supervisor is not initialized");
    };
    let (reply, rx) = oneshot::channel();
    if tx
        .send(SupervisorCmd::Shutdown { timeout, reply })
        .await
        .is_err()
    {
        return ShutdownReport::unavailable("supervisor control channel is closed");
    }
    let report = match tokio::time::timeout(timeout + Duration::from_secs(1), rx).await {
        Ok(Ok(report)) => report,
        Ok(Err(_)) => ShutdownReport::unavailable("supervisor dropped the shutdown reply"),
        Err(_) => ShutdownReport::unavailable("supervisor did not answer before the deadline"),
    };
    // Wait until the receiver is actually dropped so an immediate same-process
    // restart cannot observe the previous generation as still active.
    let _ = tokio::time::timeout(Duration::from_secs(1), tx.closed()).await;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_order_ascending() {
        let orders = [
            ShutdownOrder::Listeners,
            ShutdownOrder::Sessions,
            ShutdownOrder::Rooms,
            ShutdownOrder::Plugins,
            ShutdownOrder::Persistence,
            ShutdownOrder::Telemetry,
        ];
        for pair in orders.windows(2) {
            assert!(
                pair[0] < pair[1],
                "{:?} should shut down before {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn shutdown_order_labels_are_unique() {
        let orders = [
            ShutdownOrder::Listeners,
            ShutdownOrder::Sessions,
            ShutdownOrder::Rooms,
            ShutdownOrder::Plugins,
            ShutdownOrder::Persistence,
            ShutdownOrder::Telemetry,
            ShutdownOrder::Unordered,
        ];
        let mut labels: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for o in &orders {
            assert!(labels.insert(o.label()), "duplicate label: {}", o.label());
        }
    }

    struct DropSignal(std::sync::mpsc::Sender<&'static str>, &'static str);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            let _ = self.0.send(self.1);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_awaits_each_stage_before_aborting_the_next() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let blocking = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            std::thread::sleep(Duration::from_millis(500));
        });
        started_rx.await.expect("blocking task started");

        let (later_started_tx, later_started_rx) = tokio::sync::oneshot::channel();
        let later = tokio::spawn(async move {
            let _signal = DropSignal(dropped_tx, "sessions");
            let _ = later_started_tx.send(());
            std::future::pending::<()>().await;
        });
        later_started_rx.await.expect("later task started");

        let mut children = HashMap::new();
        // Insert out of order: the shutdown sequence must sort by ShutdownOrder.
        children.insert(
            2,
            ChildTask {
                name: "sessions".to_string(),
                criticality: TaskCriticality::Critical,
                shutdown_order: ShutdownOrder::Sessions,
                handle: later,
            },
        );
        children.insert(
            1,
            ChildTask {
                name: "listeners".to_string(),
                criticality: TaskCriticality::BestEffort,
                shutdown_order: ShutdownOrder::Listeners,
                handle: blocking,
            },
        );

        let started_at = Instant::now();
        let report = abort_and_join(&mut children, Duration::from_secs(3)).await;
        assert!(children.is_empty());
        assert_eq!(report.total, 2);
        assert_eq!(report.stopped, 2, "{report:?}");
        assert!(report.is_clean(), "{report:?}");

        // The next stage must not be aborted until the first stage's join has
        // completed. The old implementation aborted every task up front, so
        // this signal would arrive almost immediately.
        let dropped = dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("later task should be dropped after the earlier stage is awaited");
        assert_eq!(dropped, "sessions");
        assert!(
            started_at.elapsed() >= Duration::from_millis(250),
            "later stage was aborted before the earlier stage finished"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_reports_deadline_exhaustion_instead_of_attempt_count() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocking = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx.await.expect("blocking task started");

        let mut children = HashMap::new();
        children.insert(
            1,
            ChildTask {
                name: "persistence".to_string(),
                criticality: TaskCriticality::Critical,
                shutdown_order: ShutdownOrder::Persistence,
                handle: blocking,
            },
        );

        let report = abort_and_join(&mut children, Duration::from_millis(20)).await;
        assert_eq!(report.total, 1);
        assert_eq!(report.stopped, 0, "{report:?}");
        assert_eq!(report.timed_out, vec!["persistence".to_string()]);
        assert!(!report.is_clean());
        assert!(report.failure_summary().contains("timed out"));
        drop(release_tx);
    }

    #[test]
    fn empty_shutdown_is_clean_and_unavailable_supervisor_is_not() {
        assert!(ShutdownReport::new(0).is_clean());
        let unavailable = ShutdownReport::unavailable("test");
        assert!(!unavailable.is_clean());
        assert!(unavailable.failure_summary().contains("supervisor error"));
    }
}
