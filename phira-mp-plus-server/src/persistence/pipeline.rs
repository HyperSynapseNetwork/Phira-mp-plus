//! Persistence pipeline adapters for production telemetry and benchmark reports.
//!
//! All DB-facing helpers in this module await the concrete database method when
//! one exists. That makes the latency metrics in `PersistenceStats` represent
//! write acknowledgement instead of only `tokio::spawn` dispatch cost.

use crate::persistence::{PersistenceEvent, PersistencePipeline};
use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistenceWriteStage {
    NotApplicable,
    Acknowledged {
        pipeline: PersistencePipeline,
        elapsed_ms: u64,
    },
    Failed {
        pipeline: PersistencePipeline,
        elapsed_ms: u64,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchmarkReportStage {
    NotBenchmark,
    Acknowledged { elapsed_ms: u64 },
    Failed { elapsed_ms: u64, error: String },
}

const DB_WRITE_ATTEMPTS: usize = 5;
const DB_RETRY_BACKOFF_MS: [u64; DB_WRITE_ATTEMPTS - 1] = [100, 200, 500, 2000];

async fn wait_before_retry(attempt: usize) {
    if let Some(delay_ms) = DB_RETRY_BACKOFF_MS.get(attempt) {
        tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub async fn persist_production_event_if_needed(event: &PersistenceEvent) -> PersistenceWriteStage {
    let db = crate::internal_hooks::DB
        .get()
        .expect("DB must be initialized before persistence worker starts");

    let started = Instant::now();
    let server_event_id = resolve_server_event_id(event);
    let mut result = false;
    for attempt in 0..DB_WRITE_ATTEMPTS {
        result = match event {
            PersistenceEvent::ServerEvent { kind, payload, .. } => {
                let payload =
                    with_persistence_meta((**payload).clone(), server_event_id.as_deref());
                db.record_room_event(
                    kind,
                    extract_room_id(&payload),
                    extract_user_id(&payload),
                    payload,
                )
                .await
            }
            PersistenceEvent::RoomSnapshot {
                room_id, payload, ..
            } => {
                let mut payload = with_persistence_meta((**payload).clone(), None);
                if let Some(obj) = payload.as_object_mut() {
                    obj.entry("room_id".to_string())
                        .or_insert_with(|| serde_json::json!(room_id));
                }
                let room_uuid = payload
                    .get("room_uuid")
                    .and_then(Value::as_str)
                    .unwrap_or(room_id)
                    .to_owned();
                db.record_room_snapshot(room_id, &room_uuid, payload).await
            }
            PersistenceEvent::UserRoomHistory {
                user_id,
                room_id,
                room_uuid,
                joined_at,
            } => {
                db.record_user_room_history(*user_id, room_id, room_uuid, *joined_at)
                    .await
            }
            PersistenceEvent::UserOffline {
                user_id,
                server_instance_id,
                session_id,
                occurred_at,
            } => {
                let affected = db
                    .set_offline(*user_id, server_instance_id, session_id, *occurred_at)
                    .await;
                if affected == 0 {
                    // Strict session generation: the offline event did not
                    // close any session (session already gone, or a generation
                    // mismatch after reconnect).  Not an error — the stale
                    // session is cleaned up by startup recovery.
                    tracing::debug!(
                        user_id = *user_id,
                        "offline event matched no playtime session (generation mismatch or already offline)"
                    );
                }
                affected >= 0
            }
            PersistenceEvent::UserDisconnect {
                user_id,
                user_name,
                session_id,
                occurred_at,
                ..
            } => {
                let occurred_at = if *occurred_at > 0 {
                    *occurred_at
                } else {
                    crate::db::now_ms()
                };
                let affected = db
                    .record_user_disconnect(*user_id, user_name, occurred_at, session_id)
                    .await;
                if affected == 0 {
                    // Session generation binding: the disconnect does not belong
                    // to the current session (a newer auth superseded it, or the
                    // session is unknown/legacy).  The update is deliberately
                    // skipped; a genuine mismatch is counted inside
                    // record_user_disconnect.  Not an error — no retry.
                    tracing::debug!(
                        user_id = *user_id,
                        "disconnect event did not update mp_users (session generation mismatch or unknown session)"
                    );
                }
                affected >= 0
            }
            PersistenceEvent::UserAuthenticated {
                event_id,
                session_id,
                user_id,
                user_name,
                language,
                ip,
                connected_at,
                server_instance_id,
            } => {
                db.commit_user_authenticated(
                    event_id,
                    session_id,
                    *user_id,
                    user_name,
                    language,
                    ip,
                    *connected_at,
                    server_instance_id,
                )
                .await
            }
            PersistenceEvent::RoundResult {
                round_uuid,
                room_id,
                result,
            } => db.record_round_result(round_uuid, room_id, result).await,
            PersistenceEvent::RoundCompleted {
                round_uuid,
                room_id,
                event_id,
                results,
                finished_at,
                aborted_users,
            } => {
                // Atomic single-transaction commit: all results + close_round
                // in one PostgreSQL transaction.  No more partial admission.
                db.commit_round_completed(
                    round_uuid,
                    room_id,
                    event_id,
                    results,
                    *finished_at,
                    aborted_users,
                )
                .await
            }
            PersistenceEvent::BenchmarkReport { .. }
            | PersistenceEvent::Flush
            | PersistenceEvent::Shutdown => {
                return PersistenceWriteStage::NotApplicable;
            }
        };
        if result {
            break;
        }
        wait_before_retry(attempt).await;
    }
    if result {
        PersistenceWriteStage::Acknowledged {
            pipeline: PersistencePipeline::ProductionEvent,
            elapsed_ms: elapsed_ms(started),
        }
    } else {
        PersistenceWriteStage::Failed {
            pipeline: PersistencePipeline::ProductionEvent,
            elapsed_ms: elapsed_ms(started),
            error: "production event database write failed".to_string(),
        }
    }
}

pub async fn persist_benchmark_report_if_needed(event: &PersistenceEvent) -> BenchmarkReportStage {
    let PersistenceEvent::BenchmarkReport { report } = event else {
        return BenchmarkReportStage::NotBenchmark;
    };
    let db = crate::internal_hooks::DB
        .get()
        .expect("DB must be initialized before persistence worker starts");
    let started = Instant::now();
    let record = crate::persistence::BenchmarkReportPersistenceRecord::from_report(
        report,
        "benchmark.completed.event_bus",
    );
    let mut persisted = false;
    for attempt in 0..DB_WRITE_ATTEMPTS {
        persisted = db.record_runtime_benchmark_report(record.clone()).await;
        if persisted {
            break;
        }
        wait_before_retry(attempt).await;
    }
    if persisted {
        BenchmarkReportStage::Acknowledged {
            elapsed_ms: elapsed_ms(started),
        }
    } else {
        BenchmarkReportStage::Failed {
            elapsed_ms: elapsed_ms(started),
            error: "benchmark report database write failed".to_string(),
        }
    }
}

fn payload_event_id(event: &PersistenceEvent) -> Option<String> {
    let payload = match event {
        PersistenceEvent::RoomSnapshot { payload, .. }
        | PersistenceEvent::ServerEvent { payload, .. } => payload,
        _ => return None,
    };
    payload
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// Resolve the idempotency key a production server event is persisted under.
///
/// The event field is authoritative because it survives WAL framing; a payload
/// key is the compatibility fallback for frames and dead-letter records written
/// before the field existed, and a fresh UUID is the last resort.
fn resolve_server_event_id(event: &PersistenceEvent) -> Option<String> {
    let PersistenceEvent::ServerEvent { event_id, .. } = event else {
        return None;
    };
    let event_id = event_id.trim();
    if !event_id.is_empty() {
        return Some(event_id.to_string());
    }
    Some(payload_event_id(event).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()))
}

fn with_persistence_meta(mut payload: Value, event_id: Option<&str>) -> Value {
    if let Some(obj) = payload.as_object_mut() {
        if let Some(event_id) = event_id {
            // Overwrite instead of only filling a missing key: the resolved
            // event id is authoritative, so a stale payload value cannot fork
            // the idempotency key of one logical event.
            obj.insert("event_id".to_string(), serde_json::json!(event_id));
        }
        obj.entry("source".to_string())
            .or_insert_with(|| serde_json::json!("persistence_worker"));
    }
    payload
}

pub(crate) fn extract_room_id(payload: &Value) -> Option<String> {
    payload
        .get("room_id")
        .and_then(Value::as_str)
        .filter(|room_id| !room_id.is_empty())
        .map(ToString::to_string)
}

fn extract_user_id(payload: &Value) -> Option<i32> {
    payload
        .get("user_id")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::message::PersistenceEvent;
    use serde_json::json;
    use std::sync::Arc;

    fn server_event(event_id: &str, payload: serde_json::Value) -> PersistenceEvent {
        PersistenceEvent::ServerEvent {
            kind: "room_joined".to_string(),
            event_id: event_id.to_string(),
            payload: Arc::new(payload),
        }
    }

    #[test]
    fn event_field_wins_over_payload_id() {
        let event = server_event("field-id", json!({"event_id": "payload-id"}));
        assert_eq!(resolve_server_event_id(&event).as_deref(), Some("field-id"));
    }

    #[test]
    fn empty_event_field_falls_back_to_payload_id() {
        let event = server_event("", json!({"event_id": "payload-id"}));
        assert_eq!(
            resolve_server_event_id(&event).as_deref(),
            Some("payload-id")
        );
    }

    #[test]
    fn event_without_any_id_gets_a_generated_key() {
        let event = server_event("", json!({"room_id": "room-a"}));
        let generated = resolve_server_event_id(&event).expect("server events have a key");
        assert!(
            uuid::Uuid::parse_str(&generated).is_ok(),
            "fallback key must be a UUID, got {generated}"
        );
    }

    #[test]
    fn non_server_events_have_no_event_key() {
        let event = PersistenceEvent::RoomSnapshot {
            room_id: "room-a".to_string(),
            payload: Arc::new(json!({"room_id": "room-a"})),
        };
        assert_eq!(resolve_server_event_id(&event), None);
    }

    #[test]
    fn persistence_meta_keeps_the_resolved_event_id() {
        let payload = with_persistence_meta(
            json!({"event_id": "payload-id", "room_id": "room-a"}),
            Some("field-id"),
        );
        assert_eq!(payload["event_id"], "field-id");
        assert_eq!(payload["source"], "persistence_worker");
        assert_eq!(payload["room_id"], "room-a");
    }
}
