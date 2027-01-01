//! Configuration schema contract tests.
//!
//! Keep `docs/operations/config-schema.json`, `PlusConfig::default()`,
//! `PhiraHttpPolicy::default()`, `CONFIG_SUMMARY_ROWS` tiers and `validate()`
//! ranges in sync. These tests are read-only and never start the server.

use phira_mp_plus_server::phira_client::{PhiraHttpPolicy, PhiraHttpPolicyConfig};
use phira_mp_plus_server::server::config::PlusConfig;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("server crate should have a parent")
        .to_path_buf()
}

fn read_schema() -> Value {
    let path = workspace_root().join("docs/operations/config-schema.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

/// PlusConfig fields skipped by serde; they are not config-schema properties.
const SKIPPED_SERDE_FIELDS: &[&str] = &[
    "config_path",
    "ignore_legacy_wal",
    "cli_monitors_override",
];

/// `runtime.phira_http` fields are nullable overrides resolved by
/// `PhiraHttpPolicy::default()`; the serialized default is `null`, so the
/// dedicated `schema_phira_http_defaults_match_policy` test compares the
/// schema's documented effective defaults with the policy defaults instead.
const DEFAULT_SKIP_PATHS: &[&str] = &["runtime.phira_http"];

fn path_is_skipped(path: &str, skip: &[&str]) -> bool {
    skip.iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}.")))
}

fn check_property_default(
    path: &str,
    spec: &Value,
    actual: &Value,
    skip: &[&str],
    issues: &mut Vec<String>,
) {
    if path_is_skipped(path, skip) {
        return;
    }
    let Some(spec_obj) = spec.as_object() else {
        issues.push(format!("schema property '{path}' is not an object"));
        return;
    };
    let Some(expected) = spec_obj.get("default") else {
        issues.push(format!("schema property '{path}' has no default"));
        return;
    };
    let child_props = spec_obj.get("properties").and_then(Value::as_object);
    let Some(child_props) = child_props else {
        if expected != actual {
            issues.push(format!(
                "schema default mismatch for '{path}': schema={expected}, code={actual}"
            ));
        }
        return;
    };
    if let Some(default_obj) = expected.as_object() {
        if let Some(actual_obj) = actual.as_object() {
            for key in actual_obj.keys() {
                if !child_props.contains_key(key) {
                    issues.push(format!(
                        "PlusConfig field '{path}.{key}' is not described in config-schema.json"
                    ));
                }
            }
            for (child_name, child_spec) in child_props {
                let child_path = format!("{path}.{child_name}");
                if path_is_skipped(&child_path, skip) {
                    continue;
                }
                if !default_obj.contains_key(child_name) {
                    issues.push(format!(
                        "schema default for '{path}' is missing nested key '{child_name}'"
                    ));
                }
                match actual_obj.get(child_name) {
                    Some(child_actual) => {
                        check_property_default(
                            &child_path,
                            child_spec,
                            child_actual,
                            skip,
                            issues,
                        );
                    }
                    None => issues.push(format!(
                        "schema key '{child_path}' is missing from PlusConfig serialization"
                    )),
                }
            }
            return;
        }
    }
    if expected != actual {
        issues.push(format!(
            "schema default mismatch for '{path}': schema={expected}, code={actual}"
        ));
    }
}

fn collect_default_issues(schema: &Value, actual: &Value, skip: &[&str]) -> Vec<String> {
    let mut issues = Vec::new();
    let Some(actual_obj) = actual.as_object() else {
        issues.push("PlusConfig default does not serialize to an object".to_string());
        return issues;
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        issues.push("config-schema.json has no top-level properties object".to_string());
        return issues;
    };
    for key in actual_obj.keys() {
        if !SKIPPED_SERDE_FIELDS.contains(&key.as_str()) && !properties.contains_key(key) {
            issues.push(format!(
                "PlusConfig field '{key}' is not described in config-schema.json"
            ));
        }
    }
    for (name, spec) in properties {
        if path_is_skipped(name, skip) {
            continue;
        }
        match actual_obj.get(name) {
            Some(value) => check_property_default(name, spec, value, skip, &mut issues),
            None => issues.push(format!(
                "schema key '{name}' is missing from PlusConfig serialization"
            )),
        }
    }
    issues
}

#[test]
fn schema_defaults_match_plusconfig_default() {
    let schema = read_schema();
    let actual = serde_json::to_value(PlusConfig::default()).expect("PlusConfig serializes");
    let issues = collect_default_issues(&schema, &actual, DEFAULT_SKIP_PATHS);
    assert!(
        issues.is_empty(),
        "config schema defaults drifted from PlusConfig::default():\n{}",
        issues.join("\n")
    );
}

#[test]
fn schema_default_guard_rejects_mismatch_and_missing_field() {
    let schema = json!({
        "properties": {
            "port": { "type": "integer", "default": 12346 }
        }
    });
    let matching = json!({ "port": 12346 });
    assert!(collect_default_issues(&schema, &matching, &[]).is_empty());

    let drifted = json!({ "port": 12347 });
    let issues = collect_default_issues(&schema, &drifted, &[]);
    assert!(
        issues.iter().any(|issue| issue.contains("port")),
        "default mismatch must be reported, got {issues:?}"
    );

    let empty_schema = json!({ "properties": {} });
    let issues = collect_default_issues(&empty_schema, &matching, &[]);
    assert!(
        issues.iter().any(|issue| issue.contains("port")),
        "schema field missing from schema must be reported, got {issues:?}"
    );
}

#[test]
fn schema_top_level_keys_match_plusconfig_fields() {
    let schema = read_schema();
    let actual = serde_json::to_value(PlusConfig::default()).expect("PlusConfig serializes");
    let actual_obj = actual.as_object().expect("PlusConfig serializes to object");
    let properties = schema["properties"]
        .as_object()
        .expect("schema top-level properties");
    let schema_keys: BTreeSet<&String> = properties.keys().collect();
    let actual_keys: BTreeSet<&String> = actual_obj.keys().collect();
    assert_eq!(
        schema_keys, actual_keys,
        "config-schema.json top-level keys must match PlusConfig serializable fields"
    );
    for skipped in SKIPPED_SERDE_FIELDS {
        assert!(
            !properties.contains_key(*skipped),
            "serde-skipped field '{skipped}' must stay out of config-schema.json"
        );
    }
    for (key, spec) in properties {
        let default = spec
            .get("default")
            .unwrap_or_else(|| panic!("schema key '{key}' must carry a default"));
        let mut object = Map::new();
        object.insert(key.clone(), default.clone());
        let parsed: Result<PlusConfig, _> = serde_json::from_value(Value::Object(object));
        assert!(
            parsed.is_ok(),
            "schema key '{key}' does not deserialize into PlusConfig: {:?}",
            parsed.err()
        );
    }
    let additional_properties = Value::Bool(true);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&additional_properties),
        "config-schema.json must keep additionalProperties: true"
    );
    let parsed: PlusConfig = serde_json::from_value(json!({ "unknown_config_key": true }))
        .expect("PlusConfig must ignore unknown configuration keys");
    assert_eq!(parsed.port, 12346);
}

fn parse_summary_rows(main_rs: &str) -> Vec<(String, String)> {
    let start = main_rs
        .find("const CONFIG_SUMMARY_ROWS")
        .expect("main.rs must define CONFIG_SUMMARY_ROWS");
    let block = &main_rs[start..];
    let end = block.find("];").expect("CONFIG_SUMMARY_ROWS must terminate");
    let mut rows = Vec::new();
    for line in block[..end].lines() {
        let Some(open) = line.find("(\"") else {
            continue;
        };
        let rest = &line[open + 2..];
        let Some(key_end) = rest.find('"') else {
            continue;
        };
        let key = &rest[..key_end];
        let rest = &rest[key_end + 1..];
        let Some(open_tier) = rest.find('"') else {
            continue;
        };
        let rest = &rest[open_tier + 1..];
        let Some(tier_end) = rest.find('"') else {
            continue;
        };
        let tier = &rest[..tier_end];
        if matches!(tier, "necessary" | "main" | "side") {
            rows.push((key.to_string(), tier.to_string()));
        }
    }
    rows
}

fn check_nested_group_tiers(
    path: &str,
    spec: &Value,
    inherited_tier: &str,
    issues: &mut Vec<String>,
) {
    let Some(properties) = spec.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (name, child) in properties {
        let child_path = format!("{path}.{name}");
        if child.get("properties").and_then(Value::as_object).is_none() {
            continue;
        }
        let Some(child_tier) = child.get("x-pmp-tier").and_then(Value::as_str) else {
            issues.push(format!("nested group '{child_path}' missing x-pmp-tier"));
            continue;
        };
        if child_tier != inherited_tier {
            issues.push(format!(
                "nested group '{child_path}' tier '{child_tier}' overrides inherited tier '{inherited_tier}'"
            ));
        }
        check_nested_group_tiers(&child_path, child, child_tier, issues);
    }
}

fn collect_tier_issues(schema: &Value, summary: &[(String, String)]) -> Vec<String> {
    let mut issues = Vec::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        issues.push("config-schema.json has no top-level properties object".to_string());
        return issues;
    };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (key, spec) in properties {
        let tier = spec.get("x-pmp-tier").and_then(Value::as_str);
        match tier {
            Some(tier) if matches!(tier, "necessary" | "main" | "side") => {
                *counts.entry(tier.to_string()).or_insert(0) += 1;
                check_nested_group_tiers(key, spec, tier, &mut issues);
            }
            _ => issues.push(format!(
                "schema key '{key}' missing/invalid x-pmp-tier (found {tier:?})"
            )),
        }
    }
    for (tier, expected) in [("necessary", 6usize), ("main", 19), ("side", 19)] {
        let actual = counts.get(tier).copied().unwrap_or(0);
        if actual != expected {
            issues.push(format!(
                "schema tier '{tier}' has {actual} top-level keys, expected {expected}"
            ));
        }
    }
    for (row_path, row_tier) in summary {
        let root = row_path.split('.').next().unwrap_or(row_path.as_str());
        let Some(spec) = properties.get(root) else {
            issues.push(format!(
                "CONFIG_SUMMARY_ROWS key '{row_path}' has no schema root '{root}'"
            ));
            continue;
        };
        let schema_tier = spec.get("x-pmp-tier").and_then(Value::as_str);
        if schema_tier != Some(row_tier.as_str()) {
            issues.push(format!(
                "CONFIG_SUMMARY_ROWS '{row_path}' tier '{row_tier}' != schema tier {schema_tier:?}"
            ));
        }
    }
    issues
}

#[test]
fn tier_metadata_matches_schema_counts_and_summary_rows() {
    let schema = read_schema();
    let main_rs_path = workspace_root().join("phira-mp-plus-server/src/main.rs");
    let main_rs = std::fs::read_to_string(&main_rs_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", main_rs_path.display()));
    let summary = parse_summary_rows(&main_rs);
    assert!(
        !summary.is_empty(),
        "CONFIG_SUMMARY_ROWS should parse into non-empty tier rows"
    );
    let issues = collect_tier_issues(&schema, &summary);
    assert!(
        issues.is_empty(),
        "config schema tier metadata drifted:\n{}",
        issues.join("\n")
    );
}

#[test]
fn tier_guard_rejects_missing_tier() {
    let schema = json!({
        "properties": {
            "port": { "type": "integer", "default": 12346 }
        }
    });
    let issues = collect_tier_issues(&schema, &[]);
    assert!(
        issues
            .iter()
            .any(|issue| issue.contains("port") && issue.contains("x-pmp-tier")),
        "missing tier metadata must be reported, got {issues:?}"
    );
}

#[test]
fn schema_phira_http_defaults_match_policy() {
    let schema = read_schema();
    let http = &schema["properties"]["runtime"]["properties"]["phira_http"];
    let http_props = http["properties"]
        .as_object()
        .expect("runtime.phira_http properties");
    let serialized = serde_json::to_value(PhiraHttpPolicyConfig::default())
        .expect("PhiraHttpPolicyConfig serializes");
    let serialized_obj = serialized
        .as_object()
        .expect("PhiraHttpPolicyConfig serializes to object");
    let schema_keys: BTreeSet<&String> = http_props.keys().collect();
    let code_keys: BTreeSet<&String> = serialized_obj.keys().collect();
    assert_eq!(
        schema_keys, code_keys,
        "runtime.phira_http schema fields must match PhiraHttpPolicyConfig"
    );
    let cb_schema_keys: BTreeSet<&String> = http_props["circuit_breaker"]["properties"]
        .as_object()
        .expect("circuit_breaker properties")
        .keys()
        .collect();
    let cb_code = serialized_obj["circuit_breaker"]
        .as_object()
        .expect("circuit_breaker serializes to object");
    let cb_code_keys: BTreeSet<&String> = cb_code.keys().collect();
    assert_eq!(
        cb_schema_keys, cb_code_keys,
        "runtime.phira_http.circuit_breaker schema fields must match PhiraCircuitBreakerConfig"
    );

    let defaults = http["default"]
        .as_object()
        .expect("runtime.phira_http default");
    let cb_defaults = &http["properties"]["circuit_breaker"]["default"];
    let snapshot = PhiraHttpPolicy::default().snapshot();
    assert_eq!(
        defaults["timeout_ms"].as_u64(),
        Some(snapshot.timeout_ms),
        "runtime.phira_http.timeout_ms default must match PhiraHttpPolicy"
    );
    assert_eq!(
        defaults["max_retries"].as_u64().map(|v| v as usize),
        Some(snapshot.max_retries),
        "runtime.phira_http.max_retries default must match PhiraHttpPolicy"
    );
    assert_eq!(
        defaults["base_backoff_ms"].as_u64(),
        Some(snapshot.base_backoff_ms),
        "runtime.phira_http.base_backoff_ms default must match PhiraHttpPolicy"
    );
    assert_eq!(
        defaults["max_backoff_ms"].as_u64(),
        Some(snapshot.max_backoff_ms),
        "runtime.phira_http.max_backoff_ms default must match PhiraHttpPolicy"
    );
    assert_eq!(
        &defaults["circuit_breaker"], cb_defaults,
        "runtime.phira_http.circuit_breaker default must match the nested schema default"
    );
    assert_eq!(
        cb_defaults["enabled"].as_bool(),
        Some(snapshot.circuit_breaker_enabled)
    );
    assert_eq!(
        cb_defaults["failure_threshold"].as_u64(),
        Some(snapshot.circuit_breaker_failure_threshold)
    );
    assert_eq!(
        cb_defaults["open_duration_ms"].as_u64(),
        Some(snapshot.circuit_breaker_open_ms)
    );
}

fn schema_range(schema: &Value, path: &[&str]) -> (u64, u64) {
    let mut node = schema;
    for part in path {
        node = &node["properties"][*part];
    }
    if let Some(branches) = node.get("oneOf").and_then(Value::as_array) {
        let integer_branches: Vec<&Value> = branches
            .iter()
            .filter(|branch| branch.get("type").and_then(Value::as_str) == Some("integer"))
            .collect();
        assert_eq!(
            integer_branches.len(),
            1,
            "range sample {} must have exactly one integer oneOf branch",
            path.join(".")
        );
        node = integer_branches[0];
    }
    let minimum = node
        .get("minimum")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{} missing minimum", path.join(".")));
    let maximum = node
        .get("maximum")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{} missing maximum", path.join(".")));
    (minimum, maximum)
}

fn config_after(edit: impl FnOnce(&mut PlusConfig)) -> PlusConfig {
    let mut config = PlusConfig::default();
    edit(&mut config);
    config
}

#[test]
fn schema_compatibility_ranges_match_validation() {
    let schema = read_schema();
    assert!(
        PlusConfig::default().validate().is_ok(),
        "default PlusConfig must be valid before boundary checks"
    );
    let range = |key: &str| schema_range(&schema, &["compatibility", key]);

    let (min, max) = range("gate_max_pending_events");
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_events = min as usize)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_events = (min - 1) as usize)
            .validate()
            .is_err()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_events = max as usize)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_events = (max + 1) as usize)
            .validate()
            .is_err()
    );

    let (min, max) = range("gate_max_pending_bytes");
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_bytes = min as usize)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_bytes = (min - 1) as usize)
            .validate()
            .is_err()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_bytes = max as usize)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_pending_bytes = (max + 1) as usize)
            .validate()
            .is_err()
    );

    let (min, max) = range("gate_max_auth_duration_ms");
    assert!(
        config_after(|c| c.compatibility.gate_max_auth_duration_ms = min)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_auth_duration_ms = min - 1)
            .validate()
            .is_err()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_auth_duration_ms = max)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.gate_max_auth_duration_ms = max + 1)
            .validate()
            .is_err()
    );

    let (_, max) = range("protocol_hack_delay_ms");
    assert!(
        config_after(|c| c.compatibility.protocol_hack_delay_ms = Some(max))
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.protocol_hack_delay_ms = Some(max + 1))
            .validate()
            .is_err()
    );
    assert!(
        config_after(|c| c.compatibility.protocol_hack_delay_ms = None)
            .validate()
            .is_ok()
    );

    let (latency_min, latency_max) = range("minimum_response_latency_ms");
    assert!(
        config_after(|c| c.compatibility.minimum_response_latency_ms = latency_min)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.minimum_response_latency_ms = latency_max)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.minimum_response_latency_ms = latency_max + 1)
            .validate()
            .is_err()
    );

    let (deadline_min, deadline_max) = range("session_command_deadline_ms");
    assert!(
        config_after(|c| c.compatibility.session_command_deadline_ms = deadline_max)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.session_command_deadline_ms = deadline_max + 1)
            .validate()
            .is_err()
    );
    assert!(
        config_after(|c| c.compatibility.session_command_deadline_ms = deadline_min - 1)
            .validate()
            .is_err()
    );

    let (reserve_min, reserve_max) = range("commit_response_reserve_ms");
    assert!(
        config_after(|c| c.compatibility.commit_response_reserve_ms = reserve_min)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.commit_response_reserve_ms = reserve_min - 1)
            .validate()
            .is_err()
    );
    assert!(
        config_after(|c| c.compatibility.commit_response_reserve_ms = reserve_max)
            .validate()
            .is_ok()
    );
    assert!(
        config_after(|c| c.compatibility.commit_response_reserve_ms = reserve_max + 1)
            .validate()
            .is_err()
    );

    let (auth_min, auth_max) = range("auth_deadline_ms");
    let auth_config = |auth_deadline_ms: u64| {
        config_after(|c| {
            c.compatibility.minimum_response_latency_ms = latency_min;
            c.compatibility.commit_response_reserve_ms = reserve_min;
            c.compatibility.auth_deadline_ms = auth_deadline_ms;
        })
    };
    assert!(
        auth_config(auth_min).validate().is_ok(),
        "auth_deadline_ms min boundary must be accepted"
    );
    assert!(
        auth_config(auth_min - 1).validate().is_err(),
        "auth_deadline_ms min - 1 must be rejected"
    );
    assert!(
        auth_config(auth_max).validate().is_ok(),
        "auth_deadline_ms max boundary must be accepted"
    );
    assert!(
        auth_config(auth_max + 1).validate().is_err(),
        "auth_deadline_ms max + 1 must be rejected"
    );
}
