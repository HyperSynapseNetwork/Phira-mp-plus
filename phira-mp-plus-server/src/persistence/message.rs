//! Typed persistence event envelope.
//!
//! PostgreSQL is the single persistence authority. Every event is classified
//! as either authoritative (the caller only receives success after PostgreSQL
//! commits the transaction) or best-effort (the write is attempted in queue
//! order and dropped, with counters, when the queue is saturated or PostgreSQL
//! fails). There is no local write-ahead log or dead-letter journal.

#![allow(clippy::large_enum_variant)]

use crate::benchmark::report::BenchmarkReport;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PersistenceEvent {
    RoomSnapshot {
        room_id: String,
        payload: Arc<Value>,
    },
    ServerEvent {
        kind: String,
        /// Stable idempotency key for `mp_events`.
        ///
        /// Generated once when the event is constructed so retries insert the
        /// logical event at most once. Frames written before this field existed
        /// deserialize it as an empty string; the persistence pipeline then
        /// falls back to the payload key or a fresh UUID.
        #[serde(default)]
        event_id: String,
        payload: Arc<Value>,
    },
    BenchmarkReport {
        report: BenchmarkReport,
    },
    /// User room history entry (per-join). Best-effort statistics write.
    UserRoomHistory {
        user_id: i32,
        room_id: String,
        room_uuid: String,
        joined_at: i64,
    },
    /// User offline status (per-disconnect). Authoritative write: carries
    /// server_instance_id + session_id so that old offline events cannot close
    /// a NEWER session's playtime after a same-instance reconnect.
    UserOffline {
        user_id: i32,
        #[serde(default)]
        server_instance_id: String,
        #[serde(default)]
        session_id: String,
        /// Time the disconnect occurred (ms since epoch).
        #[serde(default)]
        occurred_at: i64,
    },
    /// User disconnect event (per-disconnect). Authoritative write: carries
    /// server_instance_id + session_id for the same generation protection.
    UserDisconnect {
        user_id: i32,
        user_name: String,
        #[serde(default)]
        server_instance_id: String,
        #[serde(default)]
        session_id: String,
        /// Time the disconnect occurred (ms since epoch).
        #[serde(default)]
        occurred_at: i64,
    },
    /// User authenticated event — merged UserSeen + UserOnline committed in one
    /// PostgreSQL transaction (upsert user + playtime session + visit/ip).
    /// Contains event_id and session_id for idempotency: retrying the same
    /// event cannot duplicate login_count.
    ///
    /// The `server_instance_id` is captured when the event is created (not at
    /// write time) so a retried write preserves the original session ownership.
    UserAuthenticated {
        event_id: String,
        session_id: String,
        user_id: i32,
        user_name: String,
        language: String,
        ip: String,
        connected_at: i64,
        #[serde(default)]
        server_instance_id: String,
    },
    /// Batch round completed event: all results, aborted markers and the round
    /// close are committed in one PostgreSQL transaction (no partial commit).
    RoundCompleted {
        round_uuid: String,
        room_id: String,
        event_id: String,
        results: Vec<crate::room::PlayResult>,
        finished_at: i64,
        aborted_users: Vec<i32>,
    },
}

impl PersistenceEvent {
    /// Build a `ServerEvent` whose idempotency key is fixed at construction.
    ///
    /// The id is generated once here rather than per write attempt, so retries
    /// insert the logical event only once. A payload that already carries a
    /// non-empty `event_id` keeps that value.
    pub fn server_event(kind: impl Into<String>, payload: Value) -> Self {
        let payload = Arc::new(payload);
        let event_id = payload
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        Self::ServerEvent {
            kind: kind.into(),
            event_id,
            payload,
        }
    }

    /// Whether this event must be committed to PostgreSQL before success is
    /// reported to the producer.
    ///
    /// Authoritative events are user/round/room state: a failed commit is
    /// surfaced to the caller and degrades readiness. The remaining events are
    /// best-effort audit/statistics writes that are dropped (and counted) on
    /// failure rather than blocking gameplay.
    pub fn is_authoritative(&self) -> bool {
        match self {
            Self::RoomSnapshot { .. }
            | Self::UserOffline { .. }
            | Self::UserDisconnect { .. }
            | Self::UserAuthenticated { .. }
            | Self::RoundCompleted { .. } => true,
            Self::ServerEvent { .. }
            | Self::BenchmarkReport { .. }
            | Self::UserRoomHistory { .. } => false,
        }
    }

    pub fn kind(&self) -> String {
        match self {
            Self::RoomSnapshot { .. } => "room_snapshot".to_string(),
            Self::ServerEvent { kind, .. } => kind.clone(),
            Self::BenchmarkReport { .. } => "benchmark.completed".to_string(),
            Self::UserRoomHistory { .. } => "user_room_history".to_string(),
            Self::UserOffline { .. } => "user_offline".to_string(),
            Self::UserDisconnect { .. } => "user_disconnect".to_string(),
            Self::UserAuthenticated { .. } => "user_authenticated".to_string(),
            Self::RoundCompleted { .. } => "round_completed".to_string(),
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::RoomSnapshot { room_id, .. } => {
                format!("room_id={room_id}")
            }
            Self::ServerEvent { kind, .. } => {
                format!("kind={kind}")
            }
            Self::BenchmarkReport { report } => {
                format!("title={} errors={}", report.title, report.errors_total,)
            }
            Self::UserRoomHistory {
                user_id, room_id, ..
            } => {
                format!("user_id={user_id} room_id={room_id}")
            }
            Self::UserOffline { user_id, .. } => format!("user_id={user_id}"),
            Self::UserDisconnect { user_id, .. } => format!("user_id={user_id}"),
            Self::UserAuthenticated {
                event_id,
                user_id,
                user_name,
                ..
            } => format!("event_id={event_id} user_id={user_id} user_name={user_name}"),
            Self::RoundCompleted { round_uuid, .. } => {
                format!("round_uuid={round_uuid}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::benchmark::environment::EnvironmentSnapshot;

    #[allow(dead_code)]
    fn make_benchmark_report() -> BenchmarkReport {
        let env = EnvironmentSnapshot {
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
        BenchmarkReport::new("benchmark", env, params)
    }

    #[test]
    fn state_events_are_authoritative() {
        assert!(PersistenceEvent::RoomSnapshot {
            room_id: "room-a".to_string(),
            payload: Arc::new(serde_json::json!({})),
        }
        .is_authoritative());
        assert!(PersistenceEvent::UserOffline {
            user_id: 42,
            server_instance_id: "inst-1".to_string(),
            session_id: "sess-1".to_string(),
            occurred_at: 1_000_000,
        }
        .is_authoritative());
        assert!(PersistenceEvent::UserDisconnect {
            user_id: 42,
            user_name: "alice".to_string(),
            server_instance_id: "inst-1".to_string(),
            session_id: "sess-1".to_string(),
            occurred_at: 1_000_000,
        }
        .is_authoritative());
        assert!(PersistenceEvent::UserAuthenticated {
            event_id: "event-1".to_string(),
            session_id: "sess-1".to_string(),
            user_id: 42,
            user_name: "alice".to_string(),
            language: "zh-CN".to_string(),
            ip: "127.0.0.1".to_string(),
            connected_at: 1_000_000,
            server_instance_id: "inst-1".to_string(),
        }
        .is_authoritative());
        assert!(PersistenceEvent::RoundCompleted {
            round_uuid: "round-1".to_string(),
            room_id: "room-a".to_string(),
            event_id: "event-2".to_string(),
            results: Vec::new(),
            finished_at: 1_000_001,
            aborted_users: Vec::new(),
        }
        .is_authoritative());
    }

    #[test]
    fn audit_and_statistics_events_are_best_effort() {
        assert!(
            !PersistenceEvent::server_event("room_joined", serde_json::json!({}))
                .is_authoritative()
        );
        assert!(!PersistenceEvent::UserRoomHistory {
            user_id: 42,
            room_id: "room-a".to_string(),
            room_uuid: "uuid".to_string(),
            joined_at: 1_000,
        }
        .is_authoritative());
        assert!(!PersistenceEvent::BenchmarkReport {
            report: make_benchmark_report(),
        }
        .is_authoritative());
    }

    #[test]
    fn user_offline_event_keeps_generation_identity() {
        let event = PersistenceEvent::UserOffline {
            user_id: 42,
            server_instance_id: "inst-1".to_string(),
            session_id: "sess-1".to_string(),
            occurred_at: 1_000_000,
        };
        assert_eq!(event.kind(), "user_offline");
        match &event {
            PersistenceEvent::UserOffline {
                server_instance_id,
                session_id,
                occurred_at,
                ..
            } => {
                assert_eq!(server_instance_id.as_str(), "inst-1");
                assert_eq!(session_id.as_str(), "sess-1");
                assert_eq!(*occurred_at, 1_000_000);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn server_event_without_id_deserializes_from_legacy_payloads() {
        let event: PersistenceEvent = serde_json::from_str(
            r#"{"ServerEvent":{"kind":"room_joined","payload":{"room_id":"room-a"}}}"#,
        )
        .expect("legacy server event payload must deserialize");
        match event {
            PersistenceEvent::ServerEvent {
                kind,
                event_id,
                payload,
            } => {
                assert_eq!(kind, "room_joined");
                assert!(event_id.is_empty(), "missing field defaults to empty");
                assert_eq!(payload["room_id"], "room-a");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn server_event_generates_the_id_once() {
        let event =
            PersistenceEvent::server_event("room_joined", serde_json::json!({"room_id": "room-a"}));
        let PersistenceEvent::ServerEvent { event_id, .. } = &event else {
            panic!("server_event must build a ServerEvent");
        };
        assert!(!event_id.is_empty(), "a stable id must be generated");
        assert!(
            uuid::Uuid::parse_str(event_id).is_ok(),
            "generated id must be a UUID"
        );
    }

    #[test]
    fn server_event_reuses_payload_id() {
        let event = PersistenceEvent::server_event(
            "room_joined",
            serde_json::json!({"event_id": "event-1"}),
        );
        let PersistenceEvent::ServerEvent { event_id, .. } = &event else {
            panic!("server_event must build a ServerEvent");
        };
        assert_eq!(event_id, "event-1");
    }
}

impl PersistenceEvent {
    /// Events produced by the in-process benchmark must never reach PostgreSQL.
    pub fn is_benchmark_artifact(&self) -> bool {
        fn bench_room(room: &str) -> bool {
            room.starts_with(crate::benchmark::BENCHMARK_ROOM_PREFIX)
        }
        match self {
            Self::UserRoomHistory { user_id, .. }
            | Self::UserOffline { user_id, .. }
            | Self::UserDisconnect { user_id, .. }
            | Self::UserAuthenticated { user_id, .. } => *user_id < 0,
            Self::RoomSnapshot { room_id, .. } | Self::RoundCompleted { room_id, .. } => {
                bench_room(room_id)
            }
            Self::ServerEvent { payload, .. } => payload
                .get("room_id")
                .and_then(Value::as_str)
                .is_some_and(bench_room),
            Self::BenchmarkReport { .. } => true,
        }
    }
}

#[cfg(test)]
mod benchmark_artifact_tests {
    use super::PersistenceEvent;

    #[test]
    fn negative_users_and_benchmark_rooms_are_isolated() {
        let user = PersistenceEvent::UserOffline {
            user_id: -3,
            server_instance_id: String::new(),
            session_id: String::new(),
            occurred_at: 0,
        };
        assert!(user.is_benchmark_artifact());
        let room = PersistenceEvent::RoomSnapshot {
            room_id: format!("{}1", crate::benchmark::BENCHMARK_ROOM_PREFIX),
            payload: std::sync::Arc::new(serde_json::json!({})),
        };
        assert!(room.is_benchmark_artifact());
        let real = PersistenceEvent::UserOffline {
            user_id: 3,
            server_instance_id: String::new(),
            session_id: String::new(),
            occurred_at: 0,
        };
        assert!(!real.is_benchmark_artifact());
    }
}
