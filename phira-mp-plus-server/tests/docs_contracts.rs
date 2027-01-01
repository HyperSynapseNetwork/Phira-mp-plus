//! Documentation content contract tests.
//!
//! These tests verify that docs/README are kept in sync with the actual
//! code: no stale command names, no deprecated mode references in
//! primary documentation, no legacy WIT recommendations.
//!
//! All required docs must exist — missing files cause test panic.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .expect("server crate should have a parent")
        .to_path_buf()
}

fn readme_path() -> PathBuf {
    workspace_root().join("README.md")
}

fn read_readme() -> String {
    std::fs::read_to_string(readme_path()).expect("README.md should be readable")
}

/// Read a doc file, panicking if missing.
fn read_doc_required(filename: &str) -> String {
    let path = workspace_root().join("docs").join(filename);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("required doc {} missing/unreadable: {err}", path.display()))
}

// ── Required docs exist ─────────────────────────────────────────────

#[test]
fn required_docs_exist() {
    for doc in &[
        "features.md",
        "message-display.md",
        "deployment.md",
        "api.md",
        "cli.md",
        "plugin-dev.md",
        "reference/config.md",
        "reference/protocol.md",
        "operations/troubleshooting.md",
        "development/persistence.md",
        "development/data-model.md",
    ] {
        let path = workspace_root().join("docs").join(doc);
        assert!(
            path.exists(),
            "required doc {doc} not found at {}",
            path.display()
        );
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("required doc {doc} unreadable: {err}"));
        assert!(!content.is_empty(), "required doc {doc} is empty");
    }
}

// ── README checks ───────────────────────────────────────────────────

#[test]
fn readme_no_underscore_plus() {
    let content = read_readme();
    assert!(!content.contains("_+"), "README must not contain '_+'");
}

#[test]
fn readme_no_benchmark_phira_tokens() {
    let content = read_readme();
    assert!(
        !content.contains("benchmark_phira_tokens"),
        "README must not contain benchmark_phira_tokens"
    );
}

#[test]
fn readme_no_benchmark_phira_token() {
    let content = read_readme();
    assert!(
        !content.contains("benchmark_phira_token"),
        "README must not contain benchmark_phira_token"
    );
}

#[test]
fn readme_no_benchmark_bind() {
    let content = read_readme();
    assert!(
        !content.contains("benchmark-bind"),
        "README must not contain benchmark-bind"
    );
}

#[test]
fn readme_no_benchmark_cleanup() {
    let content = read_readme();
    assert!(
        !content.contains("benchmark-cleanup"),
        "README must not contain benchmark-cleanup"
    );
}

#[test]
fn readme_no_ext_list_or_ext_get() {
    let content = read_readme();
    assert!(
        !content.contains("ext-list"),
        "README must not contain ext-list"
    );
    assert!(
        !content.contains("ext-get"),
        "README must not contain ext-get"
    );
}

#[test]
fn readme_no_dual_write() {
    let content = read_readme();
    assert!(
        !content.contains("dual_write"),
        "README must not contain dual_write"
    );
}

#[test]
fn readme_no_fallback_only() {
    let content = read_readme();
    assert!(
        !content.contains("fallback_only"),
        "README must not contain fallback_only"
    );
}

#[test]
fn readme_no_worker_only() {
    let content = read_readme();
    assert!(
        !content.contains("worker_only"),
        "README must not contain worker_only"
    );
}

// ── server_config.yml checks ────────────────────────────────────────

#[test]
fn server_config_no_benchmark_token_examples() {
    let content = std::fs::read_to_string(workspace_root().join("server_config.yml"))
        .expect("server_config.yml should be readable");
    assert!(
        !content.contains("benchmark_phira_tokens"),
        "server_config must not contain benchmark_phira_tokens"
    );
    assert!(
        !content.contains("benchmark_phira_token"),
        "server_config must not contain benchmark_phira_token"
    );
    assert!(
        !content.contains("your-phira-token"),
        "server_config must not contain your-phira-token"
    );
    assert!(
        !content.contains("benchmark-bind"),
        "server_config must not contain benchmark-bind"
    );
    assert!(
        !content.contains("benchmark-auth"),
        "server_config must not contain benchmark-auth"
    );
}

#[test]
fn database_pool_settings_are_documented_everywhere() {
    let config = std::fs::read_to_string(workspace_root().join("server_config.yml"))
        .expect("server_config.yml should be readable");
    let config_reference = read_doc_required("reference/config.md");
    let deployment = read_doc_required("deployment.md");
    let schema =
        std::fs::read_to_string(workspace_root().join("docs/operations/config-schema.json"))
            .expect("config-schema.json readable");
    assert!(
        deployment.contains("reference/config.md"),
        "deployment.md must link to reference/config.md"
    );
    for key in [
        "db_max_connections",
        "db_acquire_timeout_ms",
        "db_statement_timeout_ms",
        "db_lock_timeout_ms",
        "db_idle_in_transaction_timeout_ms",
    ] {
        assert!(
            config.contains(key),
            "server_config.yml must document {key}"
        );
        assert!(
            config_reference.contains(key),
            "reference/config.md must document {key}"
        );
        assert!(
            schema.contains(&format!("\"{key}\"")),
            "config-schema.json must describe {key}"
        );
    }
}

// ── docs/deployment.md checks ───────────────────────────────────────

fn unsupported_telemetry_mode(doc: &str) -> Option<&'static str> {
    ["dual_write", "fallback_only"]
        .into_iter()
        .find(|mode| doc.contains(*mode))
}

#[test]
fn configuration_no_unsupported_telemetry_modes() {
    let content = read_doc_required("deployment.md");
    if let Some(mode) = unsupported_telemetry_mode(&content) {
        panic!("deployment.md must not mention removed telemetry mode '{mode}'");
    }
}

#[test]
fn telemetry_mode_guard_rejects_removed_modes() {
    // Negative control: the guard must actually flag the removed modes so the
    // documentation test cannot pass vacuously.
    assert_eq!(unsupported_telemetry_mode("dual_write"), Some("dual_write"));
    assert_eq!(
        unsupported_telemetry_mode("fallback_only"),
        Some("fallback_only")
    );
    assert_eq!(unsupported_telemetry_mode("primary + wal"), None);
}

#[test]
fn configuration_docs_do_not_show_real_benchmark_token_example() {
    let content = read_doc_required("deployment.md");
    for token in &[
        "benchmark-bind",
        "benchmark-auth",
        "benchmark_phira_tokens",
        "benchmark_phira_token",
        "your-token",
        "your-phira-token",
    ] {
        assert!(
            !content.contains(token),
            "deployment.md must not contain '{}' (real benchmark token)",
            token
        );
    }
}

// ── docs/plugin-dev.md WIT checks ───────────────────────────────────

#[test]
fn plugin_dev_has_wit_abi_fields() {
    let content = read_doc_required("plugin-dev.md");
    assert!(
        content.contains("abi-wit-v3"),
        "plugin-dev.md must mention abi-wit-v3"
    );
    // abi-json-v1 may be mentioned only in context of its removal
    if content.contains("abi-json-v1") {
        assert!(
            content.contains("已移除") || content.contains("removed") || content.contains("legacy"),
            "plugin-dev.md must only reference abi-json-v1 in context of its removal"
        );
    }
    assert!(
        content.contains("wit/phira-plugin.wit"),
        "plugin-dev.md must mention canonical WIT path"
    );
    assert!(
        content.contains("phira-plugin-v3"),
        "plugin-dev.md must mention the WIT world phira-plugin-v3"
    );
}

// ── docs/plugin-dev.md checks ───────────────────────────────────────

fn canonical_wit_violation(doc: &str) -> Option<&'static str> {
    // Non-vacuous: the canonical WIT path and world must always be documented.
    if !doc.contains("wit/phira-plugin.wit") {
        return Some("missing canonical WIT path");
    }
    if !doc.contains("phira-plugin-v3") {
        return Some("missing canonical WIT world");
    }
    // A legacy path may only appear when explicitly marked deprecated.
    if doc.contains("wit/phira/mpplus.wit")
        && !(doc.contains("legacy") || doc.contains("deprecated") || doc.contains("已废弃"))
    {
        return Some("legacy WIT path must be marked deprecated");
    }
    None
}

#[test]
fn plugin_dev_prefers_canonical_wit() {
    let content = read_doc_required("plugin-dev.md");
    if let Some(violation) = canonical_wit_violation(&content) {
        panic!("plugin-dev.md: {violation}");
    }
}

#[test]
fn canonical_wit_guard_rejects_legacy_only_doc() {
    // Negative control: a legacy-only or unmarked-legacy doc must be rejected.
    assert_eq!(
        canonical_wit_violation("wit/phira/mpplus.wit"),
        Some("missing canonical WIT path")
    );
    assert_eq!(
        canonical_wit_violation("wit/phira-plugin.wit phira-plugin-v3"),
        None
    );
    assert_eq!(
        canonical_wit_violation("wit/phira-plugin.wit phira-plugin-v3 wit/phira/mpplus.wit"),
        Some("legacy WIT path must be marked deprecated")
    );
    assert_eq!(
        canonical_wit_violation("wit/phira-plugin.wit phira-plugin-v3 wit/phira/mpplus.wit legacy"),
        None
    );
}

// ── Removed phrases and stale capacity claims ───────────────────────

const REMOVED_DOC_PHRASES: &[&str] = &[
    "留空时自动连接",
    "round_data_retention_days",
    "touch_judge_retention_days",
    "--trusted-forwarded-http-port",
    "persistence_wal_path",
    "persistence_dead_letter_path",
    "--allow-empty",
];

fn find_forbidden_phrase<'a>(text: &str, phrases: &'a [&str]) -> Option<&'a str> {
    phrases.iter().copied().find(|phrase| text.contains(phrase))
}

fn readme_capacity_marker(text: &str) -> Option<&'static str> {
    let markers = ["6,208", "1,478", "127 cmd/s"];
    markers.into_iter().find(|marker| text.contains(marker))
}

/// The README benchmark block is auto-generated sandbox evidence, explicitly
/// not a capacity commitment. Keep the anti-capacity guard outside that block:
/// otherwise a legitimate benchmark reading such as "6,208" would fail CI.
fn strip_readme_benchmark_block(text: &str) -> String {
    const START: &str = "<!-- BENCHMARK:START -->";
    const END: &str = "<!-- BENCHMARK:END -->";
    let Some(start) = text.find(START) else {
        return text.to_string();
    };
    let Some(end) = text[start..].find(END).map(|offset| start + offset) else {
        return text.to_string();
    };
    let mut stripped = String::with_capacity(text.len());
    stripped.push_str(&text[..start]);
    stripped.push_str(&text[end + END.len()..]);
    stripped
}

fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read docs dir {}: {err}", dir.display()));
    for entry in entries {
        let path = entry.expect("docs entry").path();
        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

#[test]
fn removed_phrases_do_not_reappear() {
    let mut files = vec![readme_path(), workspace_root().join("SECURITY.md")];
    markdown_files(&workspace_root().join("docs"), &mut files);
    for path in files {
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        if let Some(phrase) = find_forbidden_phrase(&content, REMOVED_DOC_PHRASES) {
            panic!(
                "{} must not contain removed phrase '{phrase}'",
                path.display()
            );
        }
    }
}

#[test]
fn removed_phrase_guard_rejects_probe() {
    // Negative control: the guard must flag the removed wording, not pass vacuously.
    assert_eq!(
        find_forbidden_phrase(
            "database_url 留空时自动连接本地 PostgreSQL",
            REMOVED_DOC_PHRASES
        ),
        Some("留空时自动连接")
    );
    assert_eq!(
        find_forbidden_phrase(
            "start with --trusted-forwarded-http-port 12344",
            REMOVED_DOC_PHRASES
        ),
        Some("--trusted-forwarded-http-port")
    );
    assert_eq!(
        find_forbidden_phrase("safe text", REMOVED_DOC_PHRASES),
        None
    );
}

#[test]
fn readme_has_no_capacity_numbers() {
    let content = strip_readme_benchmark_block(&read_readme());
    if let Some(marker) = readme_capacity_marker(&content) {
        panic!("README must not contain capacity number '{marker}'");
    }
}

#[test]
fn capacity_marker_guard_rejects_probe() {
    // Negative control: the guard must flag the old benchmark table values.
    assert_eq!(readme_capacity_marker("峰值会话数 | 6,208"), Some("6,208"));
    assert_eq!(
        readme_capacity_marker("峰值游玩房间数 | 1,478"),
        Some("1,478")
    );
    assert_eq!(readme_capacity_marker("127 cmd/s"), Some("127 cmd/s"));
    assert_eq!(readme_capacity_marker("no capacity table"), None);
}

#[test]
fn capacity_marker_guard_skips_the_generated_benchmark_block() {
    let readme = "\
# Example

<!-- BENCHMARK:START -->
| 峰值会话 | 6,208 |
| 峰值游玩房间 | 1,478 |
| 平均命令速率 | 127 cmd/s |
<!-- BENCHMARK:END -->

No capacity table outside the markers.
";
    let stripped = strip_readme_benchmark_block(readme);
    assert_eq!(readme_capacity_marker(&stripped), None);
    assert!(!stripped.contains("BENCHMARK:START"));
    // Outside the managed block the old guard still rejects the same values.
    assert_eq!(
        readme_capacity_marker(&format!("{readme}\n峰值会话数 | 6,208")),
        Some("6,208")
    );
}

fn removed_console_entry(text: &str) -> Option<&'static str> {
    let entries = [
        "| `status`",
        "| `doctor`",
        "| `runtime status`",
        "| `runtime events`",
        "| `runtime persistence`",
        "| `runtime commands`",
        "| `backup create",
        "restore verify",
    ];
    entries.into_iter().find(|entry| text.contains(entry))
}

#[test]
fn error_codes_only_lists_existing_console_commands() {
    let content = read_doc_required("development/error-codes.en.md");
    if let Some(removed) = removed_console_entry(&content) {
        panic!("error-codes.en.md must not list removed command '{removed}'");
    }
    assert!(
        content.contains("pmp-admin backup create"),
        "backups must point at the pmp-admin binary"
    );
}

#[test]
fn error_codes_guard_rejects_removed_commands() {
    // Negative control: removed entries are detected by the same guard.
    assert_eq!(
        removed_console_entry("| `runtime status` | Runtime diagnostics summary |"),
        Some("| `runtime status`")
    );
    assert_eq!(
        removed_console_entry("| `backup create` | Archive config |"),
        Some("| `backup create")
    );
    assert_eq!(
        removed_console_entry("| `runtime` | Print diagnostics |"),
        None
    );
}

fn api_overview_rows(doc: &str) -> Vec<&str> {
    doc.split("### 接口概览")
        .nth(1)
        .and_then(|rest| rest.split("\n### ").next())
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("| phira-"))
        .collect()
}

#[test]
fn api_overview_matches_wit_interface_counts() {
    let content = read_doc_required("api.md");
    assert!(
        !content.contains("自动生成"),
        "api.md must not claim auto-generation"
    );
    assert_eq!(
        api_overview_rows(&content).len(),
        16,
        "api.md overview must list the 16 WIT interfaces"
    );
    for row in [
        "| phira-room-mgmt | 10 |",
        "| phira-tcp | 7 |",
        "| phira-room-state | 4 |",
        "| phira-handler | 4 |",
        "| phira-runtime | 8 |",
    ] {
        assert!(content.contains(row), "api.md overview missing '{row}'");
    }
    for stale in [
        "| phira-room-mgmt | 8 |",
        "| phira-tcp | 4 |",
        "| phira-runtime | 3 |",
    ] {
        assert!(
            !content.contains(stale),
            "api.md overview still has '{stale}'"
        );
    }
}

#[test]
fn backup_docs_list_required_artifacts_and_dry_run_restore() {
    let content = read_doc_required("deployment.md");
    for artifact in [
        "server_config.yml",
        "extensions.json",
        "plugins/",
        "postgres.dump",
        "pg_dump",
        "restore --dry-run",
    ] {
        assert!(
            content.contains(artifact),
            "deployment.md backup section missing '{artifact}'"
        );
    }
    assert!(
        !content.contains("不包含 PostgreSQL 逻辑 dump"),
        "deployment.md must not claim the backup omits the PostgreSQL dump"
    );
}

#[test]
fn legacy_wal_upgrade_guidance_is_documented() {
    let content = read_doc_required("deployment.md");
    for needle in [
        "--ignore-legacy-wal",
        "persistence-worker.wal.jsonl",
        "persistence-dead-letter.jsonl",
        "legacy-artifact-check",
    ] {
        assert!(
            content.contains(needle),
            "deployment.md must document legacy WAL upgrade handling: '{needle}'"
        );
    }
    assert!(
        content.contains("fail-closed") || content.contains("拒绝启动"),
        "deployment.md must state that legacy artifacts fail closed"
    );
}

#[test]
fn embedded_postgres_is_documented_and_in_config_schema() {
    let config = std::fs::read_to_string(workspace_root().join("server_config.yml"))
        .expect("server_config.yml should be readable");
    let deployment = read_doc_required("deployment.md");
    let schema =
        std::fs::read_to_string(workspace_root().join("docs/operations/config-schema.json"))
            .expect("config-schema.json readable");
    for needle in [
        "embedded_postgres",
        "enabled: true",
        "binaries_dir",
        "data/postgres",
        "54329",
        "外部 PostgreSQL",
        "可选",
    ] {
        assert!(
            config.contains(needle),
            "server_config.yml must document embedded postgres default/option '{needle}'"
        );
    }
    assert!(
        !config.lines().any(|line| line
            .trim_start()
            .starts_with("database_url: \"postgres://pmp:CHANGE_ME")),
        "server_config.yml must not ship an active external placeholder database_url"
    );
    for needle in [
        "embedded_postgres",
        "binaries_dir",
        "127.0.0.1",
        "pg_ctl stop -m fast",
        "sslmode=disable",
        "默认",
        "推荐",
        "--external",
        "安装器",
    ] {
        assert!(
            deployment.contains(needle),
            "deployment.md must document embedded postgres behavior '{needle}'"
        );
    }
    assert!(
        deployment.contains("非 root"),
        "deployment.md must document the non-root requirement for embedded PostgreSQL"
    );
    for needle in [
        "\"embedded_postgres\"",
        "\"binaries_dir\"",
        "\"timeout_secs\"",
        "\"default\": true",
        "takes precedence",
    ] {
        assert!(
            schema.contains(needle),
            "config-schema.json must describe embedded postgres default/precedence '{needle}'"
        );
    }
}

#[test]
fn embedded_postgres_is_default_in_templates_and_reference_docs() {
    let readme = readme_path();
    let readme = std::fs::read_to_string(&readme).expect("README readable");
    assert!(
        readme.contains("内嵌 PostgreSQL（默认）"),
        "README must present embedded PostgreSQL as the default database mode"
    );
    assert!(
        readme.contains("一键安装脚本")
            && readme.contains("默认使用内嵌 PostgreSQL")
            && readme.contains("不创建系统角色/数据库"),
        "README must state the installer defaults to embedded PostgreSQL without creating system roles/databases"
    );
    let config_ref = read_doc_required("reference/config.md");
    for needle in [
        "默认内嵌 PostgreSQL",
        "database_mode",
        "--external",
        "外部 URL",
        "enabled: false",
    ] {
        assert!(
            config_ref.contains(needle),
            "reference/config.md must document embedded default/precedence '{needle}'"
        );
    }
    let cli = read_doc_required("cli.md");
    for needle in ["--external", "默认内嵌", "database_mode"] {
        assert!(
            cli.contains(needle),
            "cli.md must document embedded default/--external '{needle}'"
        );
    }
    let troubleshooting = read_doc_required("operations/troubleshooting.md");
    assert!(
        troubleshooting.contains("database_mode"),
        "troubleshooting.md must reference database_mode"
    );
    let persistence = read_doc_required("development/persistence.md");
    assert!(
        persistence.contains("默认使用内嵌 PostgreSQL"),
        "persistence.md must describe embedded PostgreSQL as the default"
    );
    let features = read_doc_required("features.md");
    assert!(
        features.contains("内嵌 PostgreSQL（默认）"),
        "features.md must present embedded PostgreSQL as the default"
    );
    let privacy = read_doc_required("privacy-policy.md");
    assert!(
        privacy.contains("默认数据库模式"),
        "privacy-policy.md must describe the embedded data directory as the default"
    );
    let changelog =
        std::fs::read_to_string(workspace_root().join("CHANGELOG.md")).expect("CHANGELOG readable");
    assert!(
        changelog.contains("默认与推荐数据库模式"),
        "CHANGELOG must record embedded PostgreSQL as the default/recommended mode"
    );
}

#[test]
fn config_schema_describes_welcome_humanize_switches() {
    let schema =
        std::fs::read_to_string(workspace_root().join("docs/operations/config-schema.json"))
            .expect("config-schema.json readable");
    for key in ["humanize", "random_messages"] {
        assert!(
            schema.contains(&format!("\"{key}\"")),
            "config-schema.json must describe welcome.{key}"
        );
    }
    assert!(
        schema.contains("\"humanize\": { \"type\": \"boolean\", \"default\": true"),
        "welcome.humanize must default to true in config-schema.json"
    );
}

#[test]
fn config_schema_drops_invented_fields() {
    let schema =
        std::fs::read_to_string(workspace_root().join("docs/operations/config-schema.json"))
            .expect("config-schema.json readable");
    assert!(
        !schema.contains("\"config_version\""),
        "config-schema.json must not invent config_version"
    );
    assert!(
        !schema.contains("\"required\": [\"time_col\"]"),
        "table_retention.time_col must not be required"
    );
}
