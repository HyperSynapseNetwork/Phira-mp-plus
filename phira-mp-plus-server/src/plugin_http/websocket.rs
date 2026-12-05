//! WebSocket live event stream.
//!
//! Provides a WebSocket endpoint at `/api/ws` that streams the same live events
//! as the SSE endpoint (`/api/events`), but over a binary WebSocket connection.
//! Messages are serialized SseEvent JSON bytes.

use super::sse::{LaggedLog, LAGGED_LOG_INTERVAL};
use super::HttpAppState;
use axum::{
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::Extension,
    response::IntoResponse,
};
use std::sync::Arc;
use tokio::sync::broadcast;

pub async fn handler(
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
    Extension(state): Extension<Arc<HttpAppState>>,
) -> axum::response::Response {
    if !super::origin_allowed(&headers) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = state.ws_gate.clone().try_acquire_owned() else {
        return axum::http::StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    ws.max_message_size(4096)
        .max_frame_size(4096)
        .on_upgrade(move |socket| run(socket, state, permit))
        .into_response()
}

async fn run(
    mut socket: WebSocket,
    state: Arc<HttpAppState>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let mut events = state.events.general_sender().subscribe();
    let lagged = LaggedLog::new(LAGGED_LOG_INTERVAL);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(data) => {
                    let payload = serde_json::to_vec(&data).unwrap_or_default();
                    let sent = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        socket.send(Message::Binary(payload.into())),
                    )
                    .await;
                    if !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    if let Some(report) = lagged.observe(n) {
                        tracing::debug!(
                            occurrences = report.occurrences,
                            skipped = report.skipped,
                            skipped_total = report.skipped_total,
                            "WebSocket client lagged behind event stream"
                        );
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Ping(data))) => {
                    if socket.send(Message::Pong(data)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}
