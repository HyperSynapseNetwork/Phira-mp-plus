//! Message-display helpers for system Chat content.
//!
//! PMP system messages use `Message::Chat { user: 0, content }`, which the
//! official client renders as `?：<content>` in white. Because the client does
//! not distinguish system messages by color, every message must identify its
//! kind through a short localized prefix, stay plain text (no ANSI/control
//! characters), and stay within a readable size. This module is the single
//! place that builds those prefixes, joins/bounds multi-line payloads, and
//! summarizes long admin CLI output.

use crate::l10n::{translate_system, Language};
use crate::room::PlayResult;
use fluent::FluentArgs;

/// Upper bound for a single system Chat message (after prefixing).
pub const SYSTEM_CHAT_MAX_CHARS: usize = 1500;
pub const SYSTEM_CHAT_MAX_LINES: usize = 20;

/// Admin CLI output shown in Chat: aggregate/truncate to at most 20 lines or
/// 1500 characters; the full output remains available from `pmp exec`/logs.
pub const CLI_CHAT_MAX_LINES: usize = 20;
pub const CLI_CHAT_MAX_CHARS: usize = 1500;

/// Settlement broadcast: at most two multi-line Chat messages, each bounded.
pub const RESULT_CHAT_MAX_MESSAGES: usize = 2;
pub const RESULT_CHAT_MAX_LINES: usize = 20;
pub const RESULT_CHAT_MAX_CHARS: usize = 1500;

/// Strip ANSI escape sequences and control characters from Chat content.
/// Newlines and tabs are preserved so multi-line blocks keep their layout.
pub fn clean_chat_text(input: &str) -> String {
    let stripped = crate::terminal::strip_ansi(input);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn localized(lang: &Language, key: &str) -> String {
    let text = translate_system(lang, key, &FluentArgs::new());
    if text.is_empty() || text == key {
        String::new()
    } else {
        text
    }
}

/// Prefix a body with a localized short tag. The body is cleaned first; a
/// body that already starts with the same tag is not prefixed twice.
pub fn message_with_prefix(lang: &Language, prefix_key: &str, body: &str) -> String {
    let prefix = localized(lang, prefix_key);
    let body = clean_chat_text(body);
    if prefix.is_empty() || body.trim_start().starts_with(&prefix) {
        body
    } else if body.trim().is_empty() {
        prefix
    } else {
        format!("{prefix} {body}")
    }
}

pub fn system_message(lang: &Language, body: &str) -> String {
    message_with_prefix(lang, "system-prefix", body)
}

pub fn cli_message(lang: &Language, body: &str) -> String {
    message_with_prefix(lang, "cli-prefix", body)
}

pub fn chart_info_message(lang: &Language, body: &str) -> String {
    message_with_prefix(lang, "chart-info-prefix", body)
}

pub fn broadcast_all_content(lang: &Language, message: &str) -> String {
    message_with_prefix(lang, "system-broadcast-prefix", message)
}

pub fn broadcast_room_content(lang: &Language, message: &str) -> String {
    message_with_prefix(lang, "room-broadcast-prefix", message)
}

pub fn admin_message_content(lang: &Language, message: &str) -> String {
    message_with_prefix(lang, "admin-message-prefix", message)
}

/// Put the localized welcome prefix on the first non-empty welcome message.
/// Remaining lines are kept as separate Chat messages (unchanged behavior) and
/// are cleaned, but not prefixed again.
pub fn decorate_welcome_messages(lang: &Language, texts: Vec<String>) -> Vec<String> {
    let prefix = localized(lang, "welcome-prefix");
    let mut prefixed = false;
    let mut out = Vec::with_capacity(texts.len());
    for text in texts {
        let mut clean = clean_chat_text(&text);
        if !prefixed && !clean.trim().is_empty() {
            prefixed = true;
            if !prefix.is_empty() && !clean.trim_start().starts_with(&prefix) {
                clean = format!("{prefix} {clean}");
            }
        }
        out.push(clean);
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn single_line(text: &str) -> String {
    clean_chat_text(text)
        .replace('\n', " ")
        .replace('\r', " ")
        .trim()
        .to_string()
}

/// Build the Chat messages for an admin CLI command run from the game client.
///
/// The first message is always the command echo `[CLI] > command`. The output
/// is aggregated into one extra message (at most 20 lines / 1500 characters);
/// when truncated, a localized note with the total line count is appended.
pub fn cli_chat_messages(lang: &Language, command: &str, lines: &[String]) -> Vec<String> {
    let header = cli_message(lang, &format!("> {}", single_line(command)));
    if lines.is_empty() {
        return vec![header];
    }

    let entries: Vec<String> = lines
        .iter()
        .map(|line| message_with_prefix(lang, "cli-prefix", &single_line(line)))
        .collect();
    let full_chars: usize = entries
        .iter()
        .map(|entry| entry.chars().count())
        .sum::<usize>()
        .saturating_add(entries.len().saturating_sub(1));

    if entries.len() <= CLI_CHAT_MAX_LINES && full_chars <= CLI_CHAT_MAX_CHARS {
        return vec![header, entries.join("\n")];
    }

    let total = lines.len();
    let mut args = FluentArgs::new();
    args.set("total", total as i64);
    let note = clean_chat_text(&translate_system(lang, "cli-chat-truncated", &args));
    let note_chars = note.chars().count();
    let max_line_rows = CLI_CHAT_MAX_LINES.saturating_sub(1).max(1);
    let budget_chars = CLI_CHAT_MAX_CHARS.saturating_sub(note_chars + 1);
    let mut included: Vec<String> = Vec::new();
    let mut used_chars = 0usize;

    for entry in &entries {
        if included.len() >= max_line_rows {
            break;
        }
        let sep = usize::from(!included.is_empty());
        let entry_chars = entry.chars().count();
        if used_chars + sep + entry_chars <= budget_chars {
            used_chars += sep + entry_chars;
            included.push(entry.clone());
        } else {
            if included.is_empty() && budget_chars > sep {
                let remaining = budget_chars - sep;
                let piece = truncate_chars(entry, remaining);
                if !piece.is_empty() {
                    included.push(piece);
                }
            }
            break;
        }
    }

    let mut output = included.join("\n");
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(&note);
    vec![header, truncate_chars(&output, CLI_CHAT_MAX_CHARS)]
}

fn result_metrics(header: &str, blocks: &[[String; 2]], footer: Option<&str>) -> (usize, usize) {
    let mut lines = 1 + blocks.len() * 2 + usize::from(footer.is_some());
    let mut chars = header.chars().count();
    if !blocks.is_empty() || footer.is_some() {
        chars += 1;
    }
    for (index, block) in blocks.iter().enumerate() {
        chars += block[0].chars().count() + 1 + block[1].chars().count();
        if index + 1 < blocks.len() || footer.is_some() {
            chars += 1;
        }
    }
    if let Some(footer) = footer {
        chars += footer.chars().count();
    }
    lines = lines.max(1);
    (lines, chars)
}

fn can_add_result_block(
    header: &str,
    blocks: &[[String; 2]],
    footer: Option<&str>,
    block: &[String; 2],
) -> bool {
    let mut candidate = blocks.to_vec();
    candidate.push(block.clone());
    let (lines, chars) = result_metrics(header, &candidate, footer);
    lines <= RESULT_CHAT_MAX_LINES && chars <= RESULT_CHAT_MAX_CHARS
}

fn can_add_result_footer(header: &str, blocks: &[[String; 2]], footer: &str) -> bool {
    let (lines, chars) = result_metrics(header, blocks, Some(footer));
    lines <= RESULT_CHAT_MAX_LINES && chars <= RESULT_CHAT_MAX_CHARS
}

/// Build the merged settlement broadcast for one recipient language.
///
/// `results` must already be sorted by rank (highest score first). The title
/// and each player's score/accuracy/std/FC/status + judgement lines are merged
/// into a single multi-line Chat; when the room is too large the content is
/// split into at most two messages, each within 20 lines / 1500 characters.
/// Any player that still does not fit is counted in a localized overflow line.
pub fn result_chat_messages(
    lang: &Language,
    chart_name: &str,
    results: &[PlayResult],
) -> Vec<String> {
    let mut title_args = FluentArgs::new();
    title_args.set("chart_name", chart_name);
    let title_body = translate_system(lang, "result-ranking-title", &title_args);
    let title_line = message_with_prefix(lang, "result-prefix", &title_body);
    let continuation_body = translate_system(lang, "result-continuation", &FluentArgs::new());
    let continuation_line = message_with_prefix(lang, "result-prefix", &continuation_body);

    let mut player_blocks: Vec<[String; 2]> = Vec::with_capacity(results.len());
    for (index, result) in results.iter().enumerate() {
        let status = if result.aborted {
            translate_system(lang, "result-aborted", &FluentArgs::new())
        } else {
            String::new()
        };
        let fc = if result.full_combo {
            translate_system(lang, "result-fc", &FluentArgs::new())
        } else {
            String::new()
        };
        let mut args = FluentArgs::new();
        args.set("rank", (index + 1) as i64);
        args.set("name", &result.user_name);
        args.set("score", result.score);
        args.set("accuracy", format!("{:.2}", result.accuracy * 100.0));
        args.set("std", format!("{:.1}", result.std * 1000.0));
        args.set("fc", &fc);
        args.set("status", &status);
        let player_line = translate_system(lang, "result-player-line", &args);

        let mut detail = FluentArgs::new();
        detail.set("perfect", result.perfect);
        detail.set("good", result.good);
        detail.set("bad", result.bad);
        detail.set("miss", result.miss);
        detail.set("max_combo", result.max_combo);
        let detail_line = translate_system(lang, "result-detail-line", &detail);
        player_blocks.push([player_line, detail_line]);
    }

    let mut plans: Vec<(String, Vec<[String; 2]>, Option<String>)> =
        vec![(title_line, Vec::new(), None)];
    let mut omitted = 0usize;

    for block in player_blocks {
        let last = plans.len() - 1;
        if can_add_result_block(
            &plans[last].0,
            &plans[last].1,
            plans[last].2.as_deref(),
            &block,
        ) {
            plans[last].1.push(block);
        } else if plans.len() < RESULT_CHAT_MAX_MESSAGES {
            let mut blocks = Vec::new();
            if can_add_result_block(&continuation_line, &blocks, None, &block) {
                blocks.push(block);
                plans.push((continuation_line.clone(), blocks, None));
            } else {
                omitted += 1;
            }
        } else {
            omitted += 1;
        }
    }

    while omitted > 0 {
        let mut args = FluentArgs::new();
        args.set("count", omitted as i64);
        let note = clean_chat_text(&translate_system(lang, "result-overflow", &args));
        let last = plans.len() - 1;
        if can_add_result_footer(&plans[last].0, &plans[last].1, &note) {
            plans[last].2 = Some(note);
            break;
        }
        if plans[last].1.pop().is_some() {
            omitted += 1;
            continue;
        }
        if plans.len() > 1 {
            plans.pop();
            continue;
        }
        break;
    }

    plans
        .into_iter()
        .map(|(header, blocks, footer)| {
            let mut text = header;
            for block in blocks {
                text.push('\n');
                text.push_str(&block[0]);
                text.push('\n');
                text.push_str(&block[1]);
            }
            if let Some(footer) = footer {
                text.push('\n');
                text.push_str(&footer);
            }
            text
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang(tag: &str) -> Language {
        Language(tag.parse().expect("valid test language"))
    }

    #[test]
    fn clean_chat_text_strips_ansi_and_controls_but_keeps_layout() {
        assert_eq!(
            clean_chat_text("\u{1b}[31mred\u{1b}[0m\u{07}\nnext\tcell"),
            "red\nnext\tcell"
        );
    }

    #[test]
    fn message_with_prefix_skips_duplicate_prefix() {
        let en = lang("en-US");
        assert_eq!(
            message_with_prefix(&en, "system-prefix", "[System] already"),
            "[System] already"
        );
        assert_eq!(
            message_with_prefix(&en, "system-prefix", "hello"),
            "[System] hello"
        );
    }

    #[test]
    fn cli_summary_enforces_line_and_char_budget() {
        let en = lang("en-US");
        let lines: Vec<String> = (0..80).map(|i| format!("line {i}")).collect();
        let chats = cli_chat_messages(&en, "rooms", &lines);
        assert_eq!(chats.len(), 2);
        assert_eq!(chats[0], "[CLI] > rooms");
        assert!(chats[1].lines().count() <= CLI_CHAT_MAX_LINES);
        assert!(chats[1].chars().count() <= CLI_CHAT_MAX_CHARS);
        assert!(chats[1].contains("80 lines total"));
    }

    #[test]
    fn cli_summary_keeps_short_output_without_note() {
        let zh = lang("zh-CN");
        let chats = cli_chat_messages(&zh, "room info", &["a".to_string(), "b".to_string()]);
        assert_eq!(chats, vec!["[CLI] > room info", "[CLI] a\n[CLI] b"]);
    }

    fn sample_result(index: i32) -> PlayResult {
        PlayResult {
            user_id: index,
            record_id: index,
            user_name: format!("player-{index}"),
            score: 900_000 + index,
            accuracy: 0.98,
            perfect: 900,
            good: 10,
            bad: 1,
            miss: 0,
            max_combo: 800,
            full_combo: true,
            aborted: false,
            std: 0.012,
            std_score: 0.0,
        }
    }

    #[test]
    fn result_merge_eight_players_fits_one_message_per_language() {
        let results: Vec<PlayResult> = (1..=8).map(sample_result).collect();
        for tag in ["zh-CN", "en-US", "zh-TW"] {
            let chats = result_chat_messages(&lang(tag), "chart-A", &results);
            assert_eq!(chats.len(), 1, "{tag} 8-player settlement should merge");
            let message = &chats[0];
            assert!(message.lines().count() <= RESULT_CHAT_MAX_LINES);
            assert!(message.chars().count() <= RESULT_CHAT_MAX_CHARS);
            for player in 1..=8 {
                assert!(
                    message.contains(&format!("player-{player}")),
                    "{tag} missing player-{player}: {message}"
                );
            }
            assert!(message.contains("chart-A"));
            assert!(message.contains("Perfect:") || message.contains("Perfect："));
        }
    }

    #[test]
    fn result_merge_large_room_uses_at_most_two_messages_with_overflow_note() {
        let results: Vec<PlayResult> = (1..=80).map(sample_result).collect();
        for (tag, marker) in [
            ("zh-CN", "未显示"),
            ("en-US", "not shown"),
            ("zh-TW", "未顯示"),
        ] {
            let chats = result_chat_messages(&lang(tag), "chart-B", &results);
            assert!(!chats.is_empty() && chats.len() <= RESULT_CHAT_MAX_MESSAGES);
            for message in &chats {
                assert!(message.lines().count() <= RESULT_CHAT_MAX_LINES);
                assert!(message.chars().count() <= RESULT_CHAT_MAX_CHARS);
            }
            let last = chats.last().unwrap();
            assert!(
                last.contains(marker),
                "{tag} large-room settlement must carry an overflow note: {last}"
            );
        }
    }
}
