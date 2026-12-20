//! Low-risk message-display contracts: host changes and admin game starts use
//! the official protocol messages (which clients render locally) without an
//! extra duplicate system chat from PMP.
//!
//! System host changes keep an explanatory chat because `NewHost { user: -1 }`
//! has no real user name to render.

use phira_mp_common::{Message, ServerCommand};
use phira_mp_plus_server::room_actor::test_harness::{RoomHarness, TestRoomCommand};

fn chat_contents(harness: &RoomHarness) -> Vec<String> {
    harness
        .lifecycle()
        .member_commands()
        .into_iter()
        .filter_map(|command| match command {
            ServerCommand::Message(Message::Chat { user: 0, content }) => Some(content),
            _ => None,
        })
        .collect()
}

fn has_new_host(harness: &RoomHarness, user_id: i32) -> bool {
    harness
        .lifecycle()
        .sent_messages()
        .into_iter()
        .any(|message| matches!(message, Message::NewHost { user } if user == user_id))
}

#[tokio::test]
async fn real_host_transfer_uses_new_host_without_duplicate_chat() {
    let mut harness = RoomHarness::new("t-host-msg", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));

    let result = harness
        .execute(TestRoomCommand::SetHost { target_id: Some(2) })
        .await;
    assert!(
        result.is_ok(),
        "SetHost failed: {:?}",
        result.error_message()
    );
    assert!(
        has_new_host(&harness, 2),
        "official NewHost must still be broadcast"
    );
    let chats = chat_contents(&harness);
    assert!(
        chats.is_empty(),
        "real-user host change must not add a duplicate system chat: {chats:?}"
    );
}

#[tokio::test]
async fn system_host_transfer_keeps_new_host_without_protocol_chat() {
    let mut harness = RoomHarness::new("t-syshost-msg", &[(1, "p1")], &[]);
    harness.set_host(Some(1));

    let result = harness
        .execute(TestRoomCommand::SetHost { target_id: None })
        .await;
    assert!(
        result.is_ok(),
        "SetHost(None) failed: {:?}",
        result.error_message()
    );
    assert!(
        has_new_host(&harness, -1),
        "system-host NewHost(-1) must still be broadcast"
    );
    // The explanatory `host-set-to-system` line is a Room system chat delivered
    // to real `User` connections (the harness's mock members do not populate
    // `Room::users`), so it is covered by the source contract below rather than
    // by the harness outbox.
    let chats = chat_contents(&harness);
    assert!(
        chats.is_empty(),
        "system host change must not add a protocol-level Chat duplicate: {chats:?}"
    );
}

/// The duplicate suppression is about *room system chats* (`Room::send_system_msg`),
/// which the harness cannot observe because it does not attach real `User`
/// connections to `Room::users`. Pin the handler source contract instead: real
/// host changes and admin starts rely on the official `NewHost` / `GameStart`
/// events, while system-host changes keep exactly one explanatory chat.
#[test]
fn handler_does_not_emit_duplicate_host_or_admin_start_chats() {
    let source = include_str!("../src/room_actor/handler.rs");
    for key in [
        "host-transferred-to",
        "user-became-host",
        "admin-started-game",
    ] {
        assert!(
            !source.contains(key),
            "handler must not send the duplicate system chat `{key}`"
        );
    }
    assert_eq!(
        source.matches("host-set-to-system").count(),
        1,
        "system-host change keeps exactly one explanatory chat"
    );
    assert!(
        source.contains("Message::NewHost"),
        "official NewHost broadcast must remain"
    );
    assert!(
        source.contains("Message::GameStart { user: 0 }"),
        "official admin-start GameStart broadcast must remain"
    );
}

#[tokio::test]
async fn admin_start_does_not_duplicate_official_game_start() {
    let mut harness = RoomHarness::new("t-adminstart", &[(1, "p1")], &[]);
    harness.set_host(Some(1));
    harness.set_chart(7, "chart-7");

    let result = harness.execute(TestRoomCommand::StartRoom).await;
    assert!(
        result.is_ok(),
        "admin StartRoom failed: {:?}",
        result.error_message()
    );
    let messages = harness.lifecycle().sent_messages();
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::GameStart { user: 0 })),
        "official GameStart must still be broadcast: {messages:?}"
    );
    let chats = chat_contents(&harness);
    assert!(
        chats.is_empty(),
        "admin start must not add a duplicate system chat on top of GameStart: {chats:?}"
    );
}
