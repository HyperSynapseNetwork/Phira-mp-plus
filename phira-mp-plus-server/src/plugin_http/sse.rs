use axum::response::sse::Event;
use futures::{stream, Stream, StreamExt};
use phira_mp_common::RoomEvent;
use serde::Serialize;
use serde_json::json;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;

const CHANNEL_CAPACITY: usize = 512;

/// Emit a lag report for the first skipped window and then periodically.
/// A slow subscriber can lag repeatedly; logging every occurrence would flood
/// the operator log without adding information.
pub(super) const LAGGED_LOG_INTERVAL: u64 = 128;

/// Samples repeated broadcast lag notices for rate-limited logging.
pub(super) struct LaggedLog {
    every: u64,
    occurrences: AtomicU64,
    skipped_total: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LaggedLogReport {
    pub occurrences: u64,
    pub skipped: u64,
    pub skipped_total: u64,
}

impl LaggedLog {
    pub(super) fn new(every: u64) -> Self {
        Self {
            every: every.max(1),
            occurrences: AtomicU64::new(0),
            skipped_total: AtomicU64::new(0),
        }
    }

    /// Record one lag notice.  Returns a report for the first occurrence and
    /// every `every` occurrences thereafter; all others are absorbed.
    pub(super) fn observe(&self, skipped: u64) -> Option<LaggedLogReport> {
        let occurrences = self.occurrences.fetch_add(1, Ordering::Relaxed) + 1;
        let skipped_total = self.skipped_total.fetch_add(skipped, Ordering::Relaxed) + skipped;
        if occurrences == 1 || occurrences % self.every == 0 {
            Some(LaggedLogReport {
                occurrences,
                skipped,
                skipped_total,
            })
        } else {
            None
        }
    }
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

#[derive(Debug, Clone, Serialize)]
pub struct SseEvent {
    pub event_type: String,
    pub data: String,
}

impl SseEvent {
    pub fn new(event_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            event_type: event_type.into(),
            data: data.into(),
        }
    }

    pub(crate) fn into_axum(self) -> Event {
        Event::default().event(self.event_type).data(self.data)
    }
}

#[derive(Debug)]
pub struct SseHub {
    general: broadcast::Sender<SseEvent>,
}

impl Default for SseHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SseHub {
    pub fn new() -> Self {
        let (general, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self { general }
    }

    pub fn general_sender(&self) -> broadcast::Sender<SseEvent> {
        self.general.clone()
    }

    pub fn subscribe_general(&self) -> broadcast::Receiver<SseEvent> {
        self.general.subscribe()
    }

    pub fn publish(&self, event: SseEvent) {
        let _ = self.general.send(event);
    }

    pub fn publish_room_event(&self, event: RoomEvent) {
        let event = SseEvent::new(event.event_type(), event.inner().to_string());
        let _ = self.general.send(event);
    }
}

pub fn general_stream(rx: broadcast::Receiver<SseEvent>) -> EventStream {
    let ready = SseEvent::new(
        "ready",
        json!({"stream": "events", "version": env!("CARGO_PKG_VERSION")}).to_string(),
    );
    Box::pin(stream::once(async move { Ok(ready.into_axum()) }).chain(updates(rx)))
}

fn updates(rx: broadcast::Receiver<SseEvent>) -> impl Stream<Item = Result<Event, Infallible>> {
    let lagged = Arc::new(LaggedLog::new(LAGGED_LOG_INTERVAL));
    BroadcastStream::new(rx).filter_map(move |message| {
        let lagged = Arc::clone(&lagged);
        async move {
            match message {
                Ok(event) => Some(Ok(event.into_axum())),
                Err(BroadcastStreamRecvError::Lagged(skipped)) => {
                    if let Some(report) = lagged.observe(skipped) {
                        tracing::debug!(
                            occurrences = report.occurrences,
                            skipped = report.skipped,
                            skipped_total = report.skipped_total,
                            "SSE client lagged behind event stream"
                        );
                    }
                    // Keep telling the client that events were dropped; only
                    // the operator log is rate-limited.
                    Some(Ok(Event::default()
                        .event("stream_lagged")
                        .data(json!({"skipped": skipped}).to_string())))
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use phira_mp_common::{RoomData, RoomId, StrippedRoomState};

    #[tokio::test]
    async fn room_events_reach_general_stream() {
        let hub = SseHub::new();
        let mut general = hub.subscribe_general();

        hub.publish_room_event(RoomEvent::CreateRoom {
            room: RoomId::try_from("test".to_string()).unwrap(),
            data: RoomData {
                host: 0,
                users: Vec::new(),
                lock: false,
                cycle: false,
                chart: None,
                state: StrippedRoomState::SelectingChart,
                rounds: Vec::new(),
            },
        });

        assert_eq!(general.recv().await.unwrap().event_type, "create_room");
    }

    #[test]
    fn lagged_log_reports_first_and_periodic_only() {
        let log = LaggedLog::new(3);

        assert_eq!(
            log.observe(2),
            Some(LaggedLogReport {
                occurrences: 1,
                skipped: 2,
                skipped_total: 2,
            })
        );
        assert_eq!(log.observe(4), None);
        assert_eq!(
            log.observe(5),
            Some(LaggedLogReport {
                occurrences: 3,
                skipped: 5,
                skipped_total: 11,
            })
        );
        assert_eq!(log.observe(1), None);
        assert_eq!(log.observe(1), None);
        assert_eq!(
            log.observe(1),
            Some(LaggedLogReport {
                occurrences: 6,
                skipped: 1,
                skipped_total: 14,
            })
        );
    }
}
