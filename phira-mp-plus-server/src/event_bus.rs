//! Runtime event bus.
//!
//! The current server still uses direct calls for most side effects. This bus is
//! introduced as an opt-in spine for new Runtime features first, so old
//! room/session/plugin behavior can be migrated gradually instead of rewritten
//! in one risky patch.

use phira_mp_common::RoomId;
use phira_mp_plus_server_api::PluginEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;
use uuid::Uuid;

const DEFAULT_MAX_EVENT_TRACE: usize = crate::runtime_diagnostics::EVENT_TRACE_WINDOW;

/// Schema version for domain events. Increment on breaking changes to MpEvent.
pub const MP_EVENT_SCHEMA_VERSION: u32 = 1;

/// A unique event ID for deduplication and tracing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventId(pub String);

impl EventId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}

impl Default for EventId {
    fn default() -> Self {
        Self::new()
    }
}

/// Envelope wrapping every domain event with schema version and trace context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainEvent<T: Clone> {
    pub event_id: EventId,
    pub schema_version: u32,
    pub inner: T,
    pub created_at_ms: u64,
}

impl<T: Clone> DomainEvent<T> {
    pub fn new(inner: T) -> Self {
        Self {
            event_id: EventId::new(),
            schema_version: MP_EVENT_SCHEMA_VERSION,
            inner,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone)]
pub enum MpEvent {
    /// A normal game client authenticated or reconnected. Monitor/console sessions are excluded.
    UserConnected {
        user_id: i32,
        user_name: String,
        user_ip: String,
        user_language: String,
    },
    UserDisconnected {
        user_id: i32,
        user_name: String,
    },
    RoomCreated {
        room_id: RoomId,
        room_uuid: Uuid,
    },
    RoomJoined {
        room_id: RoomId,
        user_id: i32,
    },
    RoomLeft {
        room_id: RoomId,
        user_id: i32,
    },
    RoomUpdated {
        room_id: RoomId,
    },
    RoomLocked {
        room_id: RoomId,
        locked: bool,
    },
    RoomCycled {
        room_id: RoomId,
        cycle: bool,
    },
    RoomStateChanged {
        room_id: RoomId,
        state: String,
    },
    HostChanged {
        room_id: RoomId,
        host: Option<i32>,
    },
    ChartSelected {
        room_id: RoomId,
        chart_id: i32,
    },
    GameStarted {
        room_id: RoomId,
        round_id: String,
    },
    PlayerReadyChanged {
        room_id: RoomId,
        user_id: i32,
        ready: bool,
    },
    TouchesReceived {
        room_id: RoomId,
        user_id: i32,
        count: usize,
    },
    JudgesReceived {
        room_id: RoomId,
        user_id: i32,
        count: usize,
    },
    RoundCompleted {
        room_id: RoomId,
        round_id: String,
    },
    ChatMessage {
        room_id: Option<RoomId>,
        user_id: i32,
    },
    AdminCommandExecuted {
        user_id: Option<i32>,
        command: String,
    },
    PersistenceWritten {
        table: String,
        rows: usize,
    },
    BenchmarkCompleted {
        report: crate::benchmark::report::BenchmarkReport,
    },
    /// Diagnostic copy of a plugin event. Reliable delivery is owned by the
    /// dedicated PluginManager queue; broadcast subscribers must not re-trigger it.
    PluginEventDispatched(Arc<PluginEvent>),
    Custom {
        kind: String,
        payload: Value,
    },
}

impl MpEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UserConnected { .. } => "user.connected",
            Self::UserDisconnected { .. } => "user.disconnected",
            Self::RoomCreated { .. } => "room.created",
            Self::RoomJoined { .. } => "room.joined",
            Self::RoomLeft { .. } => "room.left",
            Self::RoomUpdated { .. } => "room.updated",
            Self::RoomLocked { .. } => "room.locked",
            Self::RoomCycled { .. } => "room.cycled",
            Self::RoomStateChanged { .. } => "room.state_changed",
            Self::HostChanged { .. } => "room.host_changed",
            Self::ChartSelected { .. } => "room.chart_selected",
            Self::GameStarted { .. } => "game.started",
            Self::PlayerReadyChanged { .. } => "player.ready_changed",
            Self::TouchesReceived { .. } => "touches.received",
            Self::JudgesReceived { .. } => "judges.received",
            Self::RoundCompleted { .. } => "round.completed",
            Self::ChatMessage { .. } => "chat.message",
            Self::AdminCommandExecuted { .. } => "admin.command_executed",
            Self::PersistenceWritten { .. } => "persistence.written",
            Self::BenchmarkCompleted { .. } => "benchmark.completed",
            Self::PluginEventDispatched(event) => match &**event {
                PluginEvent::UserConnect { .. } => "plugin.user_connect",
                PluginEvent::UserDisconnect { .. } => "plugin.user_disconnect",
                PluginEvent::RoomCreate { .. } => "plugin.room_create",
                PluginEvent::RoomJoin { .. } => "plugin.room_join",
                PluginEvent::RoomLeave { .. } => "plugin.room_leave",
                PluginEvent::RoomModify { .. } => "plugin.room_modify",
                PluginEvent::GameStart { .. } => "plugin.game_start",
                PluginEvent::GameEnd { .. } => "plugin.game_end",
                PluginEvent::PlayerTouches { .. } => "plugin.player_touches",
                PluginEvent::PlayerJudges { .. } => "plugin.player_judges",
                PluginEvent::RoundComplete { .. } => "plugin.round_complete",
                // `PluginEvent` is non-exhaustive: newer hosts may add events.
                _ => "plugin.unknown",
            },
            Self::Custom { .. } => "custom",
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::UserConnected {
                user_id, user_name, ..
            } => format!("user_id={user_id} user_name={user_name}"),
            Self::UserDisconnected { user_id, user_name } => {
                format!("user_id={user_id} user_name={user_name}")
            }
            Self::RoomCreated { room_id, room_uuid } => {
                format!("room_id={room_id} uuid={room_uuid}")
            }
            Self::RoomJoined { room_id, user_id } => format!("room_id={room_id} user_id={user_id}"),
            Self::RoomLeft { room_id, user_id } => format!("room_id={room_id} user_id={user_id}"),
            Self::RoomUpdated { room_id } => format!("room_id={room_id}"),
            Self::RoomLocked { room_id, locked } => format!("room_id={room_id} locked={locked}"),
            Self::RoomCycled { room_id, cycle } => format!("room_id={room_id} cycle={cycle}"),
            Self::RoomStateChanged { room_id, state } => format!("room_id={room_id} state={state}"),
            Self::HostChanged { room_id, host } => format!("room_id={room_id} host={host:?}"),
            Self::ChartSelected { room_id, chart_id } => {
                format!("room_id={room_id} chart_id={chart_id}")
            }
            Self::GameStarted { room_id, round_id } => {
                format!("room_id={room_id} round_id={round_id}")
            }
            Self::PlayerReadyChanged {
                room_id,
                user_id,
                ready,
            } => format!("room_id={room_id} user_id={user_id} ready={ready}"),
            Self::TouchesReceived {
                room_id,
                user_id,
                count,
            } => format!("room_id={room_id} user_id={user_id} count={count}"),
            Self::JudgesReceived {
                room_id,
                user_id,
                count,
            } => format!("room_id={room_id} user_id={user_id} count={count}"),
            Self::RoundCompleted { room_id, round_id } => {
                format!("room_id={room_id} round_id={round_id}")
            }
            Self::ChatMessage { room_id, user_id } => {
                format!("room_id={room_id:?} user_id={user_id}")
            }
            Self::AdminCommandExecuted { user_id, command } => {
                format!("user_id={user_id:?} command={command}")
            }
            Self::PersistenceWritten { table, rows } => format!("table={table} rows={rows}"),
            Self::BenchmarkCompleted { report } => {
                format!("title={} errors={}", report.title, report.errors_total,)
            }
            Self::PluginEventDispatched(event) => format!("plugin.{}", event.kind()),
            Self::Custom { kind, .. } => format!("kind={kind}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventTraceEntry {
    pub seq: u64,
    pub at_ms: i64,
    pub kind: String,
    pub subscribers: usize,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventKindStats {
    pub kind: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventBusStats {
    pub published: u64,
    pub delivered_total: u64,
    pub no_subscriber: u64,
    pub lagged_or_closed: u64,
    pub receiver_count: usize,
    pub channel_capacity: usize,
    pub trace_capacity: usize,
    pub by_kind: Vec<EventKindStats>,
    pub recent: Vec<EventTraceEntry>,
}

#[derive(Debug, Default)]
struct EventBusCounters {
    published: AtomicU64,
    delivered_total: AtomicU64,
    no_subscriber: AtomicU64,
    lagged_or_closed: AtomicU64,
}

#[derive(Debug)]
pub struct EventBus {
    tx: broadcast::Sender<MpEvent>,
    counters: EventBusCounters,
    recent: Mutex<VecDeque<EventTraceEntry>>,
    by_kind: Mutex<BTreeMap<String, u64>>,
    channel_capacity: usize,
    trace_capacity: usize,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self::new_with_trace(capacity, DEFAULT_MAX_EVENT_TRACE)
    }

    pub fn new_with_trace(capacity: usize, trace_capacity: usize) -> Self {
        let channel_capacity = capacity.max(16);
        // Hard cap: the old upper bound was `max(DEFAULT, requested)`, which
        // can never clamp anything and let a caller allocate an unbounded
        // trace ring.
        let trace_capacity = trace_capacity.clamp(1, DEFAULT_MAX_EVENT_TRACE);
        let (tx, _) = broadcast::channel(channel_capacity);
        Self {
            tx,
            counters: EventBusCounters::default(),
            recent: Mutex::new(VecDeque::with_capacity(trace_capacity)),
            by_kind: Mutex::new(BTreeMap::new()),
            channel_capacity,
            trace_capacity,
        }
    }

    pub fn publish(&self, event: MpEvent) -> usize {
        if event.is_benchmark_artifact() {
            return 0;
        }
        let seq = self.counters.published.fetch_add(1, Ordering::Relaxed) + 1;
        let kind = event.kind().to_string();
        let summary = event.summary();
        self.bump_kind(&kind);
        let subscribers = self.tx.receiver_count();
        let delivered = match self.tx.send(event) {
            Ok(delivered) => delivered,
            Err(_) => {
                self.counters
                    .lagged_or_closed
                    .fetch_add(1, Ordering::Relaxed);
                0
            }
        };
        if delivered == 0 {
            self.counters.no_subscriber.fetch_add(1, Ordering::Relaxed);
        }
        self.counters
            .delivered_total
            .fetch_add(delivered as u64, Ordering::Relaxed);
        self.push_trace(EventTraceEntry {
            seq,
            at_ms: now_ms(),
            kind,
            subscribers,
            summary,
        });
        delivered
    }

    pub fn subscribe(&self) -> broadcast::Receiver<MpEvent> {
        self.tx.subscribe()
    }

    /// Spawn a task that receives events and calls `f` for each one.
    /// The task runs until the receiver is lagged/closed, then exits.
    /// Returns the `JoinHandle` so the caller can monitor or cancel it.
    pub fn subscribe_spawn<F, Fut>(&self, name: &'static str, f: F) -> tokio::task::JoinHandle<()>
    where
        F: Fn(MpEvent) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let mut rx = self.tx.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => f(event).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("event_bus subscriber '{name}' lagged by {n} events");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::info!("event_bus subscriber '{name}' channel closed");
                        break;
                    }
                }
            }
        })
    }

    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn stats(&self, limit: usize) -> EventBusStats {
        let limit = limit.clamp(1, self.trace_capacity.max(1));
        let recent = self
            .recent
            .lock()
            .map(|trace| trace.iter().rev().take(limit).cloned().collect())
            .unwrap_or_default();
        let by_kind = self
            .by_kind
            .lock()
            .map(|stats| {
                stats
                    .iter()
                    .map(|(kind, count)| EventKindStats {
                        kind: kind.clone(),
                        count: *count,
                    })
                    .collect()
            })
            .unwrap_or_default();
        EventBusStats {
            published: self.counters.published.load(Ordering::Relaxed),
            delivered_total: self.counters.delivered_total.load(Ordering::Relaxed),
            no_subscriber: self.counters.no_subscriber.load(Ordering::Relaxed),
            lagged_or_closed: self.counters.lagged_or_closed.load(Ordering::Relaxed),
            receiver_count: self.receiver_count(),
            channel_capacity: self.channel_capacity,
            trace_capacity: self.trace_capacity,
            by_kind,
            recent,
        }
    }

    fn bump_kind(&self, kind: &str) {
        if let Ok(mut stats) = self.by_kind.lock() {
            *stats.entry(kind.to_string()).or_insert(0) += 1;
        }
    }

    fn push_trace(&self, entry: EventTraceEntry) {
        if let Ok(mut trace) = self.recent.lock() {
            while trace.len() >= self.trace_capacity.max(1) {
                trace.pop_front();
            }
            trace.push_back(entry);
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_completed_has_stable_kind_and_summary() {
        let env = crate::benchmark::environment::EnvironmentSnapshot {
            version: "0.1.0".to_string(),
            git_commit: "abc123".to_string(),
            cpu_cores: 4,
            cpu_model: "Test CPU".to_string(),
            total_memory_bytes: 8_589_934_592,
            available_memory_bytes: 4_294_967_296,
            os_name: "linux".to_string(),
            os_version: "Ubuntu 22.04".to_string(),
            kernel_version: "6.2.0".to_string(),
            hostname: "test-host".to_string(),
            rust_version: "1.82.0".to_string(),
            target_triple: "x86_64-linux".to_string(),
            postgres_version: Some("16.2".to_string()),
            captured_at_ms: 1_000_000,
        };
        let params = crate::benchmark::mode::ModeParams {
            mode: crate::benchmark::mode::BenchmarkMode::Fixed,
            max_playing_rooms: 10,
            max_cpu_pct: 0.0,
            max_ram_bytes: 0,
            duration: Some(std::time::Duration::from_secs(60)),
        };
        let mut report =
            crate::benchmark::report::BenchmarkReport::new("benchmark probe", env, params);
        report.errors_total = 2;

        let event = MpEvent::BenchmarkCompleted { report };
        assert_eq!(event.kind(), "benchmark.completed");
        let summary = event.summary();
        assert!(summary.contains("errors=2"));
    }

    #[test]
    fn event_bus_trace_window_keeps_recent_observability_entries() {
        let bus = EventBus::new_with_trace(16, 2);
        bus.publish(MpEvent::Custom {
            kind: "a".to_string(),
            payload: serde_json::json!({}),
        });
        bus.publish(MpEvent::Custom {
            kind: "b".to_string(),
            payload: serde_json::json!({}),
        });
        bus.publish(MpEvent::Custom {
            kind: "c".to_string(),
            payload: serde_json::json!({}),
        });
        let stats = bus.stats(16);
        assert_eq!(stats.channel_capacity, 16);
        assert_eq!(stats.trace_capacity, 2);
        assert_eq!(stats.recent.len(), 2);
        assert_eq!(stats.recent[0].kind, "custom");
    }
}

#[cfg(test)]
mod trace_capacity_tests {
    use super::EventBus;

    #[test]
    fn trace_capacity_is_capped() {
        let bus = EventBus::new_with_trace(16, usize::MAX);
        assert!(
            bus.stats(1).trace_capacity <= crate::runtime_diagnostics::EVENT_TRACE_WINDOW,
            "requested capacity must be clamped to the hard maximum"
        );
        let small = EventBus::new_with_trace(16, 0);
        assert_eq!(small.stats(1).trace_capacity, 1);
    }
}

impl MpEvent {
    /// Benchmark rooms/users use a reserved prefix and negative ids; their
    /// events must not reach production subscribers or persistence.
    pub fn is_benchmark_artifact(&self) -> bool {
        fn bench_room(room: &RoomId) -> bool {
            room.to_string()
                .starts_with(crate::benchmark::BENCHMARK_ROOM_PREFIX)
        }
        match self {
            Self::UserConnected { user_id, .. }
            | Self::UserDisconnected { user_id, .. }
            | Self::PlayerReadyChanged { user_id, .. }
            | Self::TouchesReceived { user_id, .. }
            | Self::JudgesReceived { user_id, .. } => *user_id < 0,
            Self::RoomCreated { room_id, .. }
            | Self::RoomUpdated { room_id, .. }
            | Self::RoomLocked { room_id, .. }
            | Self::RoomCycled { room_id, .. }
            | Self::RoomStateChanged { room_id, .. }
            | Self::HostChanged { room_id, .. }
            | Self::ChartSelected { room_id, .. }
            | Self::GameStarted { room_id, .. }
            | Self::RoundCompleted { room_id, .. } => bench_room(room_id),
            Self::RoomJoined { room_id, user_id } | Self::RoomLeft { room_id, user_id } => {
                *user_id < 0 || bench_room(room_id)
            }
            Self::ChatMessage { room_id, user_id } => {
                *user_id < 0 || room_id.as_ref().is_some_and(bench_room)
            }
            Self::AdminCommandExecuted { user_id, .. } => user_id.is_some_and(|id| id < 0),
            Self::BenchmarkCompleted { .. } => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod benchmark_isolation_tests {
    use super::{EventBus, MpEvent};

    #[test]
    fn benchmark_events_do_not_reach_subscribers() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        let sys = bus.publish(MpEvent::UserConnected {
            user_id: -7,
            user_name: "bench".into(),
            user_ip: "127.0.0.1".into(),
            user_language: "zh-CN".into(),
        });
        assert_eq!(sys, 0);
        assert!(
            rx.try_recv().is_err(),
            "benchmark event leaked to subscribers"
        );

        let real = bus.publish(MpEvent::UserConnected {
            user_id: 42,
            user_name: "player".into(),
            user_ip: "127.0.0.1".into(),
            user_language: "zh-CN".into(),
        });
        assert_eq!(real, 1, "real events must still publish");
    }
}
