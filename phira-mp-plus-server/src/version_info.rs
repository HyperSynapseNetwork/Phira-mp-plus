//! Six product version axes exposed to operators and plugins.
//!
//! `versioning.json` at the repository root is the machine-readable manifest;
//! `scripts/check-versioning.py --check` keeps it aligned with Cargo.toml,
//! the WIT package, the wire protocol constant and the newest migration.

use serde_json::Value;

/// Raw manifest, embedded at compile time.
pub const VERSIONING_JSON: &str = include_str!("../../versioning.json");

/// Parsed manifest; falls back to an empty object if the file is malformed.
pub fn versioning() -> Value {
    serde_json::from_str(VERSIONING_JSON).unwrap_or_else(|_| serde_json::json!({}))
}

/// The `server` axis from `versioning.json`.
///
/// Falls back to the crate package version when the manifest is malformed so
/// diagnostics never report an empty release name.
pub fn server_version() -> String {
    versioning()
        .get("axes")
        .and_then(Value::as_object)
        .and_then(|axes| axes.get("server"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// The six axes as `key=value` pairs, server first.
pub fn axes() -> Vec<(&'static str, String)> {
    let manifest = versioning();
    let axes = manifest.get("axes").and_then(Value::as_object);
    [
        "server",
        "plugin_sdk",
        "server_api",
        "wit_abi",
        "wire_protocol",
        "db_schema",
    ]
    .into_iter()
    .map(|axis| {
        let value = axes
            .and_then(|value| value.get(axis))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        (axis, value)
    })
    .collect()
}
