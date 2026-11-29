//! Documentation content contract tests.
//!
//! These tests verify that docs/README are kept in sync with the actual
//! code: no stale command names, no deprecated mode references in
//! primary documentation, no legacy WIT recommendations.
//!
//! All required docs must exist — missing files cause test panic.

use std::path::PathBuf;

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
        "deployment.md",
        "api.md",
        "cli.md",
        "plugin-dev.md",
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
        canonical_wit_violation(
            "wit/phira-plugin.wit phira-plugin-v3 wit/phira/mpplus.wit legacy"
        ),
        None
    );
}

