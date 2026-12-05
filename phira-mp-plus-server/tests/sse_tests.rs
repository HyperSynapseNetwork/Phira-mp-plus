//! SSE stream integration tests.
//!
//! These tests drive the real `SseHub` broadcast path and the real
//! `PluginHttpServer` SSE registry. The previous suite only inserted a config
//! into a local `HashMap`, which proved nothing about event delivery, lag
//! handling, or plugin unload.

use phira_mp_plus_server::plugin_http::{PluginHttpServer, SseEvent, SseHub, SseStreamConfig};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;

/// Must match `plugin_http/sse.rs` channel capacity.
const SSE_CHANNEL_CAPACITY: usize = 512;

fn test_server(hub: Arc<SseHub>) -> PluginHttpServer {
    PluginHttpServer::new(0, "127.0.0.1", 0, hub)
}

fn stream_config(plugin: &str) -> SseStreamConfig {
    SseStreamConfig {
        plugin: plugin.to_string(),
        event_types: vec!["create_room".to_string()],
    }
}

#[tokio::test]
async fn sse_publish_subscribe_works() {
    let hub = Arc::new(SseHub::new());
    let server = test_server(Arc::clone(&hub));
    let mut rx = hub.subscribe_general();

    server.broadcast("test_event", "{\"key\": \"value\"}");

    let received = rx.recv().await.expect("should receive event");
    assert_eq!(received.event_type, "test_event");
    assert_eq!(received.data, "{\"key\": \"value\"}");
}

#[tokio::test]
async fn sse_multiple_events_in_order() {
    let hub = Arc::new(SseHub::new());
    let server = test_server(Arc::clone(&hub));
    let mut rx = hub.subscribe_general();

    server.broadcast("e1", "1");
    server.broadcast("e2", "2");
    server.broadcast("e3", "3");

    for i in 1..=3 {
        let received = rx.recv().await.expect("should receive event");
        assert_eq!(received.event_type, format!("e{i}"));
        assert_eq!(received.data, format!("{i}"));
    }
}

#[tokio::test]
async fn sse_room_events_format() {
    use phira_mp_common::{RoomData, RoomEvent, RoomId, StrippedRoomState};
    let hub = Arc::new(SseHub::new());
    let mut rx = hub.subscribe_general();

    hub.publish_room_event(RoomEvent::CreateRoom {
        room: RoomId::try_from("test-room".to_string()).unwrap(),
        data: RoomData {
            host: 42,
            users: vec![1, 2, 3],
            lock: false,
            cycle: false,
            chart: Some(100),
            state: StrippedRoomState::SelectingChart,
            rounds: Vec::new(),
        },
    });

    let received = rx.recv().await.expect("should receive room event");
    assert_eq!(received.event_type, "create_room");
    assert!(
        received.data.contains("test-room"),
        "data should contain room name"
    );
}

#[tokio::test]
async fn sse_lagged_subscriber_is_told_how_many_events_were_skipped() {
    let hub = SseHub::new();
    let mut rx = hub.subscribe_general();

    // Overrun the broadcast ring without consuming so the receiver lags.
    for i in 0..(SSE_CHANNEL_CAPACITY + 3) {
        hub.publish(SseEvent::new("bulk", i.to_string()));
    }

    match rx.recv().await {
        Err(RecvError::Lagged(skipped)) => {
            assert!(skipped >= 3, "expected at least 3 skipped, got {skipped}");
        }
        Ok(event) => panic!("expected Lagged, received {event:?}"),
        Err(err) => panic!("expected Lagged, received {err:?}"),
    }

    // A lagged receiver resumes at the oldest event still in the ring.
    let resumed = rx.recv().await.expect("receiver should resume after lag");
    assert_eq!(resumed.event_type, "bulk");
}

#[tokio::test]
async fn sse_registered_stream_delivers_and_unregister_removes_it() {
    let hub = Arc::new(SseHub::new());
    let server = test_server(Arc::clone(&hub));

    server
        .register_sse_stream("/api/rooms/listen", stream_config("test-plugin"))
        .await
        .expect("stream registration should succeed");
    assert!(server.sse_stream_registered("/api/rooms/listen").await);

    // Only events published while the stream is registered can reach a
    // subscriber attached through the server.
    let mut rx = server.sse_sender().subscribe();
    server.broadcast("create_room", "{\"room\":\"r1\"}");
    let event = rx.recv().await.expect("registered stream should deliver");
    assert_eq!(event.event_type, "create_room");
    drop(rx);

    server.unregister_plugin("test-plugin");
    assert!(!server.sse_stream_registered("/api/rooms/listen").await);
}

#[tokio::test]
async fn sse_unregistered_path_cannot_be_reused_without_a_new_owner() {
    let hub = Arc::new(SseHub::new());
    let server = test_server(Arc::clone(&hub));

    server
        .register_sse_stream("/api/rooms/listen", stream_config("plugin-a"))
        .await
        .expect("first registration should succeed");

    // A second plugin cannot hijack the live path.
    let error = server
        .register_sse_stream("/api/rooms/listen", stream_config("plugin-b"))
        .await
        .expect_err("cross-plugin registration should be rejected");
    assert!(error.contains("plugin-a"), "unexpected error: {error}");

    // After unload the path is free again, but it is still not retroactively
    // active: a new registration is required before delivery resumes.
    server.unregister_plugin("plugin-a");
    assert!(!server.sse_stream_registered("/api/rooms/listen").await);
    server
        .register_sse_stream("/api/rooms/listen", stream_config("plugin-b"))
        .await
        .expect("path should be reusable after unload");
    assert!(server.sse_stream_registered("/api/rooms/listen").await);
}
