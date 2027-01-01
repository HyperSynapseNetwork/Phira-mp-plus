//! Command surface contract tests.
//!
//! These tests verify the CommandAudience separation, that primary commands
//! are within the productised limit, and that advanced/dev views work
//! correctly. Also validates help formatting, deprecated command removal,
//! and namespace structure.

use phira_mp_plus_server::command_registry::{runtime_registry, CommandAudience};

// ── Command surface counts ────────────────────────────────────────────

#[test]
fn primary_count_is_within_product_limit() {
    let registry = runtime_registry();
    let (primary, _advanced, _developer) = registry.command_surface_counts();
    assert!(
        primary <= 40,
        "primary count {primary} exceeds 40 product limit"
    );
    assert!(primary >= 15, "primary count {primary} too low");
}

#[test]
fn command_count_is_stable() {
    let registry = runtime_registry();
    let count = registry.iter().count();
    assert!(
        (50..=85).contains(&count),
        "unexpected command count: {count}"
    );
}

#[test]
fn default_help_is_concise() {
    let registry = runtime_registry();
    let overview = registry.format_overview();
    assert!(
        overview.len() < 9000,
        "default help too long: {} chars",
        overview.len()
    );
}

// ── Default overview ──────────────────────────────────────────────────

fn audience_count_header(overview: &str) -> Option<&'static str> {
    ["primary=", "advanced=", "dev="]
        .into_iter()
        .find(|header| overview.contains(*header))
}

#[test]
fn default_overview_omits_audience_count_header() {
    // The default overview intentionally lists every command with an audience
    // marker (see default_overview_shows_all_commands). What it must not do is
    // print the `help all` style count header, which belongs to the full view.
    assert_eq!(
        audience_count_header(&runtime_registry().format_overview()),
        None
    );
}

#[test]
fn audience_count_header_guard_detects_full_view() {
    // Negative control: the full view prints the counts, so the guard must
    // detect them. This proves the default-overview assertion is not vacuous.
    assert_eq!(
        audience_count_header(&runtime_registry().format_overview_all()),
        Some("primary=")
    );
}

#[test]
fn default_overview_shows_primary_commands() {
    let registry = runtime_registry();
    let overview = registry.format_overview();
    for cmd_name in &[
        "help",
        "exit",
        "check-config",
        "users",
        "rooms",
        "room start",
        "plugin list",
    ] {
        assert!(
            overview.contains(cmd_name),
            "primary command '{cmd_name}' should appear in default help"
        );
    }
}

#[test]
fn default_overview_shows_all_commands() {
    let registry = runtime_registry();
    let overview = registry.format_overview();
    for cmd_name in &["runtime", "ban", "benchmark run"] {
        assert!(
            overview.contains(cmd_name),
            "command '{cmd_name}' should appear in default overview"
        );
    }
    // Advanced commands must be visibly marked, never disguised as primary.
    for cmd_name in ["runtime", "benchmark run"] {
        assert!(
            overview
                .lines()
                .any(|line| line.contains(cmd_name) && line.contains("advanced")),
            "advanced command '{cmd_name}' must carry the advanced marker"
        );
    }
}

// ── Help views ────────────────────────────────────────────────────────

#[test]
fn help_all_shows_all_commands() {
    let registry = runtime_registry();
    let all = registry.format_overview_all();
    assert!(
        all.contains("primary="),
        "help all should show primary count"
    );
    assert!(
        all.contains("advanced="),
        "help all should show advanced count"
    );
    assert!(all.contains("dev="), "help all should show dev count");
}

#[test]
fn help_advanced_shows_benchmark_commands() {
    let registry = runtime_registry();
    let adv = registry.format_advanced();
    assert!(
        adv.contains("benchmark run"),
        "advanced view should show benchmark run"
    );
}

#[test]
fn help_advanced_shows_runtime_command() {
    let registry = runtime_registry();
    let adv = registry.format_advanced();
    assert!(adv.contains("runtime"), "advanced view should show runtime");
}

#[test]
fn help_command_format_is_unified() {
    let registry = runtime_registry();
    let help = registry
        .format_help("check-config")
        .expect("check-config command should exist");
    assert!(help.contains("NAME"), "help should contain NAME section");
    assert!(
        help.contains("DESCRIPTION"),
        "help should contain DESCRIPTION"
    );
    assert!(help.contains("USAGE"), "help should contain USAGE");
}

#[test]
fn help_unknown_command_shows_suggestion() {
    let registry = runtime_registry();
    let suggestion = registry.format_unknown("notacommand");
    assert!(
        suggestion.contains("未知命令"),
        "should show unknown command message"
    );
}

#[test]
fn unknown_namespace_root_lists_subcommands_not_self() {
    let registry = runtime_registry();
    // 纯命名空间根（无兄弟根命令）：列出子命令。
    let msg = registry.format_unknown("plugin");
    assert!(
        msg.contains("需要子命令"),
        "namespace root should suggest subcommands: {msg}"
    );
    assert!(
        !msg.contains("你可能想输入: plugin"),
        "should not suggest the identical input: {msg}"
    );
    assert!(msg.contains("list"), "should list subcommand tokens: {msg}");
    // 有兄弟根命令的根（`room` → `rooms`/`roomcreation`）：过滤自身建议。
    // 注意不能用 contains("你可能想输入: room")——`rooms` 也以 room 开头会误中。
    let room_msg = registry.format_unknown("room");
    assert!(
        !room_msg.contains("你可能想输入: room |") && !room_msg.ends_with("你可能想输入: room"),
        "should not suggest the identical input: {room_msg}"
    );
    assert!(
        room_msg.contains("rooms"),
        "should suggest sibling root `rooms`: {room_msg}"
    );
}

#[test]
fn help_namespace_root_lists_subcommands() {
    let registry = runtime_registry();
    let help = registry.format_help("room").expect("help room should work");
    assert!(
        help.contains("SUBCOMMANDS"),
        "help should list subcommands: {help}"
    );
    assert!(
        help.contains("room info"),
        "help should include room info: {help}"
    );
}

#[test]
fn help_group_is_available() {
    let registry = runtime_registry();
    let group_help = registry.format_group("rooms", false);
    assert!(
        group_help.contains("rooms"),
        "rooms group help should contain group name"
    );
}

// ── Canonical commands ────────────────────────────────────────────────

#[test]
fn canonical_help_is_primary_command() {
    let registry = runtime_registry();
    let spec = registry.get("help").expect("help should exist");
    assert_eq!(spec.name, "help");
    assert_eq!(spec.audience, CommandAudience::Primary);
}

#[test]
fn canonical_exit_is_command() {
    let registry = runtime_registry();
    let spec = registry.get("exit").expect("exit should exist");
    assert_eq!(spec.name, "exit");
}

#[test]
fn canonical_namespaces_exist() {
    let registry = runtime_registry();
    // D3 收敛：`runtime` 已合并为直接命令（一次打印全部分区），不再是命名空间。
    for name in &["room", "plugin"] {
        assert!(
            registry.get(name).is_none(),
            "'{name}' as a direct command should not exist (it's a namespace)"
        );
        assert!(
            !registry.child_commands(name).is_empty(),
            "namespace '{name}' should have child commands"
        );
    }
    assert!(
        registry.get("runtime").is_some(),
        "runtime should now be a direct command (D3 merge)"
    );
    assert!(
        !registry.child_commands("benchmark").is_empty(),
        "benchmark should have child commands"
    );
}

// ── Audience validation ───────────────────────────────────────────────

#[test]
fn runtime_command_is_advanced() {
    let registry = runtime_registry();
    let spec = registry
        .get("runtime")
        .expect("runtime should be in registry");
    assert_eq!(
        spec.audience,
        CommandAudience::Advanced,
        "command 'runtime' must be advanced"
    );
}

#[test]
fn all_primary_commands_have_valid_help() {
    let registry = runtime_registry();
    for cmd in registry.iter() {
        if cmd.audience == CommandAudience::Primary {
            let help = registry.format_help(&cmd.name);
            assert!(
                help.is_some(),
                "primary command '{}' should have format_help output",
                cmd.name
            );
        }
    }
}

// ── Dangerous command metadata ───────────────────────────────────────

#[test]
fn dangerous_commands_are_marked_explicitly() {
    let registry = runtime_registry();
    let expected = [
        "exit",
        "room close",
        "room kick",
        "room force-move",
        "kick",
        "ban",
        "broadcast all",
        "broadcast room",
        "update apply",
        "update force",
        "update schedule",
        "plugin remove",
        "plugin update",
        "plugin rollback",
    ];
    for name in expected {
        let spec = registry
            .get(name)
            .unwrap_or_else(|| panic!("dangerous command '{name}' missing from registry"));
        assert!(spec.dangerous, "'{name}' must be marked dangerous");
    }
    let mut actual: Vec<&str> = registry
        .iter()
        .filter(|spec| spec.dangerous)
        .map(|spec| spec.name.as_str())
        .collect();
    let mut expected_sorted = expected.to_vec();
    expected_sorted.sort_unstable();
    actual.sort_unstable();
    assert_eq!(
        actual, expected_sorted,
        "the dangerous set must stay limited to irreversible/wide-impact commands"
    );
    // Low-risk or view operations must not be marked dangerous (confirmation
    // fatigue guard); `detach`/`logout` are not registry commands.
    for name in [
        "config reload",
        "room set",
        "room ready",
        "room start",
        "room cancel",
        "admin-id",
        "unban",
        "room unban",
        "broadcast user",
        "banlist",
        "plugin approve",
        "plugin reject",
        "plugin enable",
        "plugin disable",
        "update check",
        "update cancel",
        "update auto",
        "help",
        "rooms",
        "check-config",
    ] {
        let spec = registry
            .get(name)
            .unwrap_or_else(|| panic!("command '{name}' missing from registry"));
        assert!(!spec.dangerous, "'{name}' must not require confirmation");
    }
}

// ── Force-start aliases removed ──────────────────────────────────────

// ── Deprecated / legacy command removal ───────────────────────────────

#[test]
fn deprecated_commands_removed_from_registry() {
    let registry = runtime_registry();
    for name in &[
        "ext-list",
        "ext-get",
        "welcome-config",
        "player-count",
        "playtime",
        "round-last",
        "wal inspect",
        "dead-letter list",
        "dead-letter replay",
    ] {
        assert!(
            registry.get(name).is_none(),
            "'{name}' must be removed from registry"
        );
    }
}

#[test]
fn benchmark_bind_and_cleanup_removed_from_registry() {
    let registry = runtime_registry();
    assert!(
        registry.get("benchmark-bind").is_none(),
        "benchmark-bind must be removed from registry"
    );
    assert!(
        registry.get("benchmark-cleanup").is_none(),
        "benchmark-cleanup must be removed from registry"
    );
}

#[test]
fn registry_has_no_legacy_or_alias_surface() {
    let registry = runtime_registry();
    assert!(registry.get("h").is_none());
    assert!(registry.get("q").is_none());
    assert!(registry.get("quit").is_none());
    assert!(registry.get("room list").is_none());
    assert!(registry.get("benchmark-bind").is_none());
    assert!(registry.get("benchmark-cleanup").is_none());
    assert!(registry.get("ext-list").is_none());
    assert!(registry.get("ext-get").is_none());
    assert!(registry.get("playtime").is_none());
    assert!(registry.get("round-last").is_none());
}
