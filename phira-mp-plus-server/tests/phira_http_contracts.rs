//! Phira HTTP client contract tests.
//!
//! These tests verify that:
//! - Core Phira API paths use PhiraRetryClient (not bare reqwest)
//! - The scanned surface actually exists (a deleted/renamed file must fail
//!   instead of silently shrinking coverage)
//!
//! Static source scanning prevents bare reqwest from reappearing in core
//! business logic paths.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .expect("server crate should have a parent")
        .to_path_buf()
}

struct ScanTarget {
    rel_path: &'static str,
    /// Lines that may legitimately contain a banned pattern (for example the
    /// hardened `reqwest::Client::builder()` construction in auto_update.rs).
    allowed_line_patterns: &'static [&'static str],
}

/// Explicit files that must exist and be scanned. A deleted file is a hard
/// failure, not a silent skip.
const SCAN_FILES: &[ScanTarget] = &[
    ScanTarget {
        rel_path: "phira-mp-plus-server/src/session.rs",
        allowed_line_patterns: &[],
    },
    ScanTarget {
        rel_path: "phira-mp-plus-server/src/session_auth.rs",
        allowed_line_patterns: &[],
    },
    ScanTarget {
        rel_path: "phira-mp-plus-server/src/session_room.rs",
        allowed_line_patterns: &[],
    },
    ScanTarget {
        rel_path: "phira-mp-plus-server/src/room.rs",
        allowed_line_patterns: &[],
    },
    ScanTarget {
        rel_path: "phira-mp-plus-server/src/cli/commands/benchmark.rs",
        allowed_line_patterns: &[],
    },
    ScanTarget {
        // auto_update.rs owns the GitHub release download client. It may use
        // `reqwest::Client::builder()` (hardened separately) but must never
        // fall back to `reqwest::get` or the unconfigured `Client::new()`.
        rel_path: "phira-mp-plus-server/src/auto_update.rs",
        allowed_line_patterns: &["reqwest::Client::builder()"],
    },
];

/// Directories scanned recursively. `src/server.rs` was split into
/// `src/server/`; scanning the directory keeps new submodules covered.
const SCAN_DIRS: &[&str] = &["phira-mp-plus-server/src/server"];

// Exclude PhiraRetryClient::new(...) because it matches Client::new(
// but is not a bare reqwest usage.
const EXCLUDED_PATTERNS: &[&str] = &["PhiraRetryClient"];

const REQWEST_PATTERNS: &[&str] = &["reqwest::Client", "Client::new(", "reqwest::get"];

fn collect_rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read contract directory {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.unwrap_or_else(|e| panic!("cannot read entry in {}: {e}", dir.display()));
        let path = entry.path();
        if path.is_dir() {
            files.extend(collect_rs_files(&path));
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    files.sort();
    files
}

fn scan_targets(root: &Path) -> Vec<(String, PathBuf, &'static [&'static str])> {
    let mut targets = Vec::new();
    for target in SCAN_FILES {
        targets.push((
            target.rel_path.to_string(),
            root.join(target.rel_path),
            target.allowed_line_patterns,
        ));
    }
    for dir in SCAN_DIRS {
        for path in collect_rs_files(&root.join(dir)) {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path.as_path())
                .to_string_lossy()
                .replace('\\', "/");
            targets.push((rel, path, &[]));
        }
    }
    targets
}

#[test]
fn scan_targets_exist_and_cover_server_directory() {
    let root = workspace_root();

    // Regression guard: the previous contract listed `src/server.rs`, which
    // had been deleted. It silently skipped every file, including the real
    // HTTP surface under `src/server/`.
    for target in SCAN_FILES {
        let path = root.join(target.rel_path);
        assert!(
            path.is_file(),
            "contract target missing: {} (renamed/deleted files must update this contract)",
            path.display()
        );
    }

    for dir in SCAN_DIRS {
        let path = root.join(dir);
        assert!(
            path.is_dir(),
            "contract directory missing: {}",
            path.display()
        );
        assert!(
            !collect_rs_files(&path).is_empty(),
            "contract directory contains no Rust files: {}",
            path.display()
        );
    }

    // auto_update.rs must be part of the scanned surface.
    assert!(
        SCAN_FILES
            .iter()
            .any(|target| target.rel_path.ends_with("src/auto_update.rs")),
        "auto_update.rs must stay covered by the HTTP contract"
    );
}

fn find_violations(rel_path: &str, content: &str, allowed_patterns: &[&str]) -> Vec<String> {
    let mut failures = Vec::new();
    for pattern in REQWEST_PATTERNS {
        for (line_no, line) in content.lines().enumerate() {
            if !line.contains(pattern) {
                continue;
            }
            // Skip lines that are known non-bare-reqwest (e.g. PhiraRetryClient::new)
            if EXCLUDED_PATTERNS.iter().any(|e| line.contains(e)) {
                continue;
            }
            if allowed_patterns.iter().any(|p| line.contains(p)) {
                continue;
            }
            failures.push(format!(
                "  {}:{}: contains '{}'",
                rel_path,
                line_no + 1,
                pattern
            ));
        }
    }
    failures
}

#[test]
fn banned_core_paths_have_no_bare_reqwest() {
    let root = workspace_root();
    let mut failures = Vec::new();
    for (rel_path, full_path, allowed_patterns) in scan_targets(&root) {
        let content = std::fs::read_to_string(&full_path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", full_path.display()));
        failures.extend(find_violations(&rel_path, &content, allowed_patterns));
    }
    if !failures.is_empty() {
        panic!(
            "Core business logic files must not contain bare reqwest:\n{}\n\
             Use PhiraRetryClient (phira_client.rs) instead.\n\
             (wasm_host.rs and phira_client.rs are the only allowed exceptions.)",
            failures.join("\n")
        );
    }
}

#[test]
fn scanner_detects_bare_reqwest_and_honours_allowlist() {
    // Negative control: the detector must actually flag bare reqwest even
    // though the current tree is clean.
    assert!(!find_violations("x.rs", "let c = reqwest::get(url);", &[]).is_empty());
    assert!(!find_violations("x.rs", "let c = reqwest::Client::new();", &[]).is_empty());
    // Documented exceptions stay allowed.
    assert!(find_violations("x.rs", "let c = PhiraRetryClient::new();", &[]).is_empty());
    assert!(find_violations(
        "auto_update.rs",
        "let c = reqwest::Client::builder();",
        &["reqwest::Client::builder()"]
    )
    .is_empty());
}

#[test]
fn phira_retry_client_exists() {
    use phira_mp_plus_server::phira_client::PhiraRetryClient;
    let _ = std::any::TypeId::of::<PhiraRetryClient>();
}
