//! Low-risk message-display contracts: host changes and admin game starts use
//! the official protocol messages (which clients render locally) without an
//! extra duplicate system chat from PMP.
//!
//! System host changes keep an explanatory chat because `NewHost { user: -1 }`
//! has no real user name to render.

use phira_mp_common::{Message, ServerCommand};
use phira_mp_plus_server::benchmark::sandbox::BenchmarkSandbox;
use phira_mp_plus_server::l10n::Language;
use phira_mp_plus_server::message_display::{
    admin_message_content, broadcast_all_content, broadcast_room_content, chart_info_message,
    clean_chat_text, cli_chat_messages, cli_message, decorate_welcome_messages,
    message_with_prefix, result_chat_messages, system_message, CLI_CHAT_MAX_CHARS,
    CLI_CHAT_MAX_LINES,
};
use phira_mp_plus_server::room::Room;
use phira_mp_plus_server::room_actor::test_harness::{RoomHarness, TestRoomCommand};
use phira_mp_plus_server::server::config::PlusConfig;
use phira_mp_plus_server::session::User;
use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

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

fn lang(tag: &str) -> Language {
    Language(tag.parse().expect("valid test language"))
}

fn translated(tag: &str, key: &str) -> String {
    phira_mp_plus_server::l10n::try_translate(&lang(tag).0, key)
}

#[test]
fn localized_prefixes_are_consistent_across_three_languages() {
    for (
        tag,
        all_prefix,
        room_prefix,
        admin_prefix,
        system_prefix,
        welcome_prefix,
        chart_prefix,
        result_prefix,
        cli_prefix,
    ) in [
        (
            "zh-CN",
            "[系统广播]",
            "[房间广播]",
            "[管理员消息]",
            "[系统]",
            "[欢迎]",
            "[谱面]",
            "[结算]",
            "[CLI]",
        ),
        (
            "en-US",
            "[Broadcast]",
            "[Room Broadcast]",
            "[Admin Message]",
            "[System]",
            "[Welcome]",
            "[Chart]",
            "[Results]",
            "[CLI]",
        ),
        (
            "zh-TW",
            "[系統廣播]",
            "[房間廣播]",
            "[管理員訊息]",
            "[系統]",
            "[歡迎]",
            "[譜面]",
            "[結算]",
            "[CLI]",
        ),
    ] {
        let language = lang(tag);
        assert_eq!(
            broadcast_all_content(&language, "hi"),
            format!("{all_prefix} hi")
        );
        assert_eq!(
            broadcast_room_content(&language, "hi"),
            format!("{room_prefix} hi")
        );
        assert_eq!(
            admin_message_content(&language, "hi"),
            format!("{admin_prefix} hi")
        );
        assert_eq!(
            system_message(&language, "hi"),
            format!("{system_prefix} hi")
        );
        assert_eq!(
            chart_info_message(&language, "info"),
            format!("{chart_prefix} info")
        );
        assert_eq!(cli_message(&language, "line"), format!("{cli_prefix} line"));
        let decorated =
            decorate_welcome_messages(&language, vec!["first".to_string(), "second".to_string()]);
        assert_eq!(
            decorated,
            vec![format!("{welcome_prefix} first"), "second".to_string()]
        );
        let results = result_chat_messages(&language, "chart", &[]);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].starts_with(&format!("{result_prefix} ")),
            "{tag} result must start with its prefix: {}",
            results[0]
        );
        assert!(results[0].contains("chart"));
        assert!(
            translated(tag, "room-progress-unavailable").starts_with(&format!(
                "{}{}",
                match tag {
                    "zh-CN" => "[进度]",
                    "zh-TW" => "[進度]",
                    _ => "[Progress]",
                },
                " "
            ))
        );
    }
}

#[test]
fn prefixes_are_not_doubled_and_content_is_plain_text() {
    let zh = lang("zh-CN");
    assert_eq!(
        message_with_prefix(&zh, "system-prefix", "[系统] 已有"),
        "[系统] 已有"
    );
    assert_eq!(system_message(&zh, "[系统] 已有"), "[系统] 已有");
    assert_eq!(
        clean_chat_text("\u{1b}[31m警报\u{1b}[0m\u{07}\n第二行"),
        "警报\n第二行"
    );
    assert_eq!(
        system_message(&zh, "\u{1b}[32m内容\u{1b}[0m"),
        "[系统] 内容"
    );
}

#[test]
fn welcome_prefix_only_marks_first_non_empty_message() {
    let en = lang("en-US");
    let messages = decorate_welcome_messages(
        &en,
        vec![
            "  ".to_string(),
            "[Welcome] already".to_string(),
            "rest".to_string(),
        ],
    );
    assert_eq!(
        messages,
        vec![
            "  ".to_string(),
            "[Welcome] already".to_string(),
            "rest".to_string()
        ]
    );
    let messages = decorate_welcome_messages(&en, vec!["hello".to_string(), "rest".to_string()]);
    assert_eq!(
        messages,
        vec!["[Welcome] hello".to_string(), "rest".to_string()]
    );
}

#[test]
fn cli_output_chat_is_bounded_and_keeps_command_header() {
    let lines: Vec<String> = (0..300)
        .map(|index| format!("line {index} {}", "x".repeat(30)))
        .collect();
    for tag in ["zh-CN", "en-US", "zh-TW"] {
        let chats = cli_chat_messages(&lang(tag), "rooms", &lines);
        assert_eq!(
            chats.len(),
            2,
            "{tag} CLI output must be aggregated/truncated"
        );
        assert_eq!(chats[0], "[CLI] > rooms");
        assert!(chats[1].lines().count() <= CLI_CHAT_MAX_LINES);
        assert!(chats[1].chars().count() <= CLI_CHAT_MAX_CHARS);
        assert!(
            chats[1].contains("300"),
            "{tag} note must carry total line count"
        );
    }
    let short = cli_chat_messages(
        &lang("zh-CN"),
        "room info",
        &["第一行".to_string(), "第二行".to_string()],
    );
    assert_eq!(
        short,
        vec!["[CLI] > room info", "[CLI] 第一行\n[CLI] 第二行"]
    );
}

#[tokio::test]
async fn settlement_merges_into_one_multiline_chat_per_recipient() {
    let mut harness = RoomHarness::new("t-result-merged", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));
    harness.set_chart(7, "chart-7");
    let phase = harness.execute(TestRoomCommand::EnterReadyPhase).await;
    assert!(
        phase.is_ok(),
        "EnterReadyPhase failed: {:?}",
        phase.error_message()
    );
    let ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 2 })
        .await;
    assert!(
        ready.is_ok(),
        "SetReady failed: {:?}",
        ready.error_message()
    );
    assert!(harness.is_playing());
    for user_id in [1, 2] {
        let submit = harness
            .execute(TestRoomCommand::SubmitResult {
                user_id,
                round_id: None,
            })
            .await;
        assert!(
            submit.is_ok(),
            "SubmitResult({user_id}) failed: {:?}",
            submit.error_message()
        );
    }
    let chats = chat_contents(&harness);
    assert_eq!(
        chats.len(),
        2,
        "2-player settlement must be one merged Chat per recipient: {chats:?}"
    );
    for content in &chats {
        assert!(
            content.starts_with("[Results] "),
            "missing result prefix: {content}"
        );
        assert!(content.lines().count() <= 20, "too many lines: {content}");
        assert!(content.chars().count() <= 1500, "too long: {content}");
        assert!(content.contains("chart-7"));
        assert!(content.contains("p1") && content.contains("p2"));
        assert!(content.contains("Perfect:"));
    }
}

#[tokio::test]
async fn settlement_remains_suppressed_in_tournament_mode() {
    let mut harness = RoomHarness::new("t-result-tournament", &[(1, "p1"), (2, "p2")], &[]);
    harness.set_host(Some(1));
    harness.set_chart(7, "chart-7");
    let phase = harness.execute(TestRoomCommand::EnterReadyPhase).await;
    assert!(phase.is_ok());
    let ready = harness
        .execute(TestRoomCommand::SetReady { user_id: 2 })
        .await;
    assert!(ready.is_ok());
    assert!(harness.is_playing());
    harness.set_tournament(true);
    for user_id in [1, 2] {
        let submit = harness
            .execute(TestRoomCommand::SubmitResult {
                user_id,
                round_id: None,
            })
            .await;
        assert!(submit.is_ok());
    }
    let chats = chat_contents(&harness);
    assert!(
        chats
            .iter()
            .all(|content| !content.starts_with("[Results]")),
        "tournament mode must suppress settlement chat: {chats:?}"
    );
}

#[test]
fn handler_merges_settlement_instead_of_emitting_per_player_lines() {
    let source = include_str!("../src/room_actor/handler.rs");
    assert!(source.contains("result_chat_messages"));
    for key in [
        "result-ranking-title",
        "result-player-line",
        "result-detail-line",
    ] {
        assert!(
            !source.contains(key),
            "handler must not format `{key}` per recipient/player directly"
        );
    }
    let display = include_str!("../src/message_display.rs");
    assert!(display.contains("RESULT_CHAT_MAX_MESSAGES"));
    assert!(display.contains("SYSTEM_CHAT_MAX_CHARS"));
}

#[test]
fn broadcast_and_cli_paths_share_the_message_display_helpers() {
    let cli_broadcast = include_str!("../src/cli/commands/broadcast.rs");
    let openuds = include_str!("../src/openuds/dispatch.rs");
    let events = include_str!("../src/server/events.rs");
    for (name, source) in [
        ("cli broadcast", cli_broadcast),
        ("openuds dispatch", openuds),
        ("server events", events),
    ] {
        for literal in ["[系统广播]", "[房间广播]", "[管理员消息]", "[Broadcast]"] {
            assert!(
                !source.contains(literal),
                "{name} must not hardcode broadcast prefix `{literal}`"
            );
        }
    }
    assert!(events.contains("broadcast_all_content"));
    assert!(events.contains("broadcast_system_message"));
    assert!(cli_broadcast.contains("broadcast_system_message"));
    assert!(openuds.contains("broadcast_system_message"));
    for source in [cli_broadcast, openuds] {
        assert!(source.contains("send_room_broadcast"));
        assert!(source.contains("send_admin_message"));
    }
    let room = include_str!("../src/room.rs");
    assert!(room.contains("send_room_broadcast"));
    assert!(room.contains("broadcast_room_content"));
    assert!(room.contains("system_message"));
    let lifecycle = include_str!("../src/session_lifecycle.rs");
    assert!(lifecycle.contains("send_admin_message"));
    assert!(lifecycle.contains("admin_message_content"));
    assert!(lifecycle.contains("system_message"));
}

#[test]
fn cli_chat_summary_keeps_the_exec_api_line_limit() {
    let cli_source = include_str!("../src/cli.rs");
    assert!(
        cli_source.contains("const CLIENT_CLI_OUTPUT_LINE_LIMIT: usize = 512;"),
        "pmp exec/OpenUDS API limit must remain 512 lines"
    );
    let session_room = include_str!("../src/session_room.rs");
    let session_actor = include_str!("../src/session_actor.rs");
    for source in [session_room, session_actor] {
        assert!(source.contains("cli_chat_messages"));
        assert!(
            !source.contains("format!(\"[CLI] {line}\")"),
            "in-game CLI must not send one Chat per raw output line"
        );
    }
}

#[tokio::test]
async fn room_broadcast_localizes_prefix_and_history_matches_delivery() {
    let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
        .expect("benchmark sandbox for room broadcast test");
    let state = Arc::clone(sandbox.state());
    let room = Room::new_empty(
        "t-broadcast-history".to_string().try_into().unwrap(),
        None,
        Weak::new(),
        100,
        None,
        16,
        16,
    );
    let user = Arc::new(User::new(
        1,
        "p1".to_string(),
        lang("zh-CN"),
        Arc::clone(&state),
        None,
    ));
    assert!(room.add_user(Arc::downgrade(&user), false).await);
    room.send_room_broadcast("公告内容").await;
    let history = room.chat_history.read().await;
    assert_eq!(history.len(), 1);
    match &history[0] {
        Message::Chat { user, content } => {
            assert_eq!(*user, 0);
            assert_eq!(content.as_str(), "[房间广播] 公告内容");
        }
        other => panic!("unexpected history message: {other:?}"),
    }
}

#[test]
fn locale_files_share_the_same_key_set_and_prefix_keys() {
    fn keys(source: &str) -> BTreeSet<String> {
        source
            .lines()
            .filter_map(|line| {
                let (key, _) = line.split_once(" = ")?;
                let key = key.trim();
                if key.is_empty()
                    || key.starts_with('#')
                    || key.chars().any(|ch| ch.is_whitespace())
                {
                    None
                } else {
                    Some(key.to_string())
                }
            })
            .collect()
    }
    let zh_cn = keys(include_str!("../locales/zh-CN.ftl"));
    let en_us = keys(include_str!("../locales/en-US.ftl"));
    let zh_tw = keys(include_str!("../locales/zh-TW.ftl"));
    assert_eq!(zh_cn, en_us, "zh-CN/en-US key sets must match");
    assert_eq!(zh_cn, zh_tw, "zh-CN/zh-TW key sets must match");
    for key in [
        "welcome-prefix",
        "chart-info-prefix",
        "result-prefix",
        "system-prefix",
        "cli-prefix",
        "system-broadcast-prefix",
        "room-broadcast-prefix",
        "admin-message-prefix",
        "result-continuation",
        "result-overflow",
        "cli-chat-truncated",
    ] {
        assert!(zh_cn.contains(key), "missing locale key {key}");
    }
}
