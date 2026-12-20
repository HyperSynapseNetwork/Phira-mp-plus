//! Plugin manifest (schema version 2) parsing and validation.
//!
//! A plugin declares its manifest v2 either inside its wasm binary as a
//! `pmp-manifest` custom section ([`embedded`]) or as `<stem>.manifest.json`
//! next to `<stem>.wasm`. The manifest declares the plugin identity, the
//! plugin API version it was built against, the capabilities it requests, and
//! an optional update source.
//!
//! The effective declaration resolves in order: embedded `pmp-manifest`
//! section, sibling `<stem>.manifest.json`, legacy `<stem>.capabilities.json`
//! sidecar, then the default grant. [`parse_legacy_capabilities`] accepts the
//! sidecar format so a manifest can be compared with an existing installation.
//! The manifest types and parsers stay free of I/O; reading files and wiring
//! the manifest into the plugin loader lives in [`updater`] and [`embedded`].

pub mod embedded;
pub mod permissions;
pub mod updater;

pub use embedded::{load_effective_manifest, read_embedded_manifest, EMBEDDED_MANIFEST_SECTION};
pub use permissions::{classify_permission_change, PermissionChange, PermissionDiff};

use serde::{Deserialize, Serialize};

/// Highest plugin manifest schema version understood by this build.
pub const MANIFEST_SCHEMA_VERSION: u32 = 2;

/// Plugin API (WIT ABI) version supported by this build.
pub const SUPPORTED_API_VERSION: u32 = 3;

/// File suffix of a v2 manifest next to the plugin's `.wasm` file.
pub const MANIFEST_FILE_SUFFIX: &str = ".manifest.json";

/// File suffix of the legacy capability sidecar.
pub const CAPABILITIES_FILE_SUFFIX: &str = ".capabilities.json";

const MAX_NAME_LEN: usize = 128;
const MAX_VERSION_LEN: usize = 64;
const MAX_CAPABILITY_LEN: usize = 64;

/// A parsed plugin manifest (schema version 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifestV2 {
    /// Manifest schema version; must equal [`MANIFEST_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Stable plugin name used as the plugin identity, not the display name.
    pub name: String,
    /// Plugin version, `major.minor.patch` with an optional `-pre`/`+build` suffix.
    pub version: String,
    /// Plugin API (WIT ABI) version the plugin was built against.
    pub api_version: u32,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    /// Entry `.wasm` file name inside the plugin directory. When absent the
    /// loader derives the entry from the manifest stem.
    #[serde(default)]
    pub entry: Option<String>,
    /// Capabilities the plugin requests. An empty list requests none beyond the
    /// host defaults the loader applies to plugins without a manifest.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Optional update source used by the plugin updater.
    #[serde(default)]
    pub update: Option<PluginUpdateSource>,
}

/// Where plugin updates are downloaded from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginUpdateSource {
    /// GitHub repository in `owner/repo` form.
    pub repository: String,
}

/// Reasons a manifest or capability sidecar could not be used.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported manifest schema version {found}; this build supports version 2")]
    UnsupportedSchemaVersion { found: u32 },
    #[error("unsupported plugin API version {found}; this build supports version 3")]
    UnsupportedApiVersion { found: u32 },
    #[error("invalid field '{field}': {reason}")]
    InvalidField { field: &'static str, reason: String },
    #[error("duplicate capability '{0}'")]
    DuplicateCapability(String),
    #[error(
        "legacy capability sidecar must be a JSON array or an object with a 'capabilities' array"
    )]
    LegacyCapabilityShape,
}

impl PluginManifestV2 {
    /// Parse and validate a manifest document.
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let manifest: Self = serde_json::from_str(raw)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Capabilities requested by the manifest.
    pub fn capabilities(&self) -> &[String] {
        &self.capabilities
    }

    /// Validate schema/API versions and every declared field.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        if self.api_version != SUPPORTED_API_VERSION {
            return Err(ManifestError::UnsupportedApiVersion {
                found: self.api_version,
            });
        }
        validate_name(&self.name)?;
        validate_version(&self.version)?;
        if let Some(entry) = self.entry.as_deref() {
            validate_entry(entry)?;
        }
        if let Some(update) = &self.update {
            validate_repository(&update.repository)?;
        }
        validate_capabilities(&self.capabilities)
    }

    /// Build an in-memory manifest from a legacy capability sidecar so the
    /// permission diff can compare an installed plugin with an update.
    pub fn from_legacy(name: impl Into<String>, capabilities: Vec<String>) -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            name: name.into(),
            version: "0.0.0".to_string(),
            api_version: SUPPORTED_API_VERSION,
            author: String::new(),
            description: String::new(),
            entry: None,
            capabilities,
            update: None,
        }
    }
}

/// Parse the legacy `<stem>.capabilities.json` sidecar.
///
/// The sidecar is either a JSON array of capability names or an object with a
/// `capabilities` array; both forms are accepted.
pub fn parse_legacy_capabilities(raw: &str) -> Result<Vec<String>, ManifestError> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    let entries = match value {
        serde_json::Value::Array(entries) => entries,
        serde_json::Value::Object(mut object) => object
            .remove("capabilities")
            .and_then(|capabilities| capabilities.as_array().cloned())
            .ok_or(ManifestError::LegacyCapabilityShape)?,
        _ => return Err(ManifestError::LegacyCapabilityShape),
    };
    let mut capabilities = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry.as_str().ok_or_else(|| ManifestError::InvalidField {
            field: "capabilities",
            reason: "entries must be strings".to_string(),
        })?;
        capabilities.push(name.to_string());
    }
    validate_capabilities(&capabilities)?;
    Ok(capabilities)
}

fn validate_name(name: &str) -> Result<(), ManifestError> {
    let invalid = |reason: &str| ManifestError::InvalidField {
        field: "name",
        reason: reason.to_string(),
    };
    if name.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(invalid("must be at most 128 bytes"));
    }
    if name == "." || name == ".." {
        return Err(invalid("must not be a path component"));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(invalid(
            "only ASCII letters, digits, '_', '-' and '.' are allowed",
        ));
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<(), ManifestError> {
    let invalid = |reason: &str| ManifestError::InvalidField {
        field: "version",
        reason: reason.to_string(),
    };
    if version.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if version.len() > MAX_VERSION_LEN {
        return Err(invalid("must be at most 64 bytes"));
    }
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or_default();
    let minor = parts.next().unwrap_or_default();
    let patch = parts.next().unwrap_or_default();
    if !(is_numeric(major) && is_numeric(minor) && is_numeric(patch)) {
        return Err(invalid("must be major.minor.patch with numeric components"));
    }
    if parts.next().is_some() {
        return Err(invalid("must not have more than three numeric components"));
    }
    if let Some(index) = version.find(['-', '+']) {
        if index + 1 == version.len() {
            return Err(invalid("suffix after '-' or '+' must not be empty"));
        }
    }
    Ok(())
}

fn is_numeric(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn validate_entry(entry: &str) -> Result<(), ManifestError> {
    let invalid = |reason: &str| ManifestError::InvalidField {
        field: "entry",
        reason: reason.to_string(),
    };
    if entry.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if entry.contains(['/', '\\']) {
        return Err(invalid(
            "must be a file name inside the plugin directory, not a path",
        ));
    }
    if entry == "." || entry == ".." {
        return Err(invalid("must not be a path component"));
    }
    if !entry.ends_with(".wasm") {
        return Err(invalid("must end with '.wasm'"));
    }
    Ok(())
}

fn validate_repository(repository: &str) -> Result<(), ManifestError> {
    let invalid = |reason: &str| ManifestError::InvalidField {
        field: "update.repository",
        reason: reason.to_string(),
    };
    let mut parts = repository.split('/');
    let owner = parts.next().unwrap_or_default();
    let repo = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Err(invalid("must be in 'owner/repo' form"));
    }
    if !is_repository_segment(owner) || !is_repository_segment(repo) {
        return Err(invalid(
            "owner and repo must use ASCII letters, digits, '_', '-' and '.'",
        ));
    }
    Ok(())
}

fn is_repository_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn validate_capabilities(capabilities: &[String]) -> Result<(), ManifestError> {
    let mut seen = std::collections::HashSet::with_capacity(capabilities.len());
    for capability in capabilities {
        if capability.is_empty() {
            return Err(ManifestError::InvalidField {
                field: "capabilities",
                reason: "entries must not be empty".to_string(),
            });
        }
        if capability.len() > MAX_CAPABILITY_LEN {
            return Err(ManifestError::InvalidField {
                field: "capabilities",
                reason: "capability names must be at most 64 bytes".to_string(),
            });
        }
        if !capability
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(ManifestError::InvalidField {
                field: "capabilities",
                reason: format!("invalid capability name '{capability}'"),
            });
        }
        if !seen.insert(capability.as_str()) {
            return Err(ManifestError::DuplicateCapability(capability.clone()));
        }
        // The capability catalog is the single source of truth: a manifest
        // must not request a grant the host cannot evaluate.
        if crate::capabilities::lookup(capability).is_none() {
            return Err(ManifestError::InvalidField {
                field: "capabilities",
                reason: format!("unknown capability '{capability}'"),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn valid_manifest_json() -> String {
        serde_json::json!({
            "schema_version": 2,
            "name": "example-plugin",
            "version": "1.2.3",
            "api_version": 3,
            "author": "example",
            "description": "example plugin",
            "entry": "example-plugin.wasm",
            "capabilities": ["state.read", "send", "http"],
            "update": { "repository": "owner/repo" }
        })
        .to_string()
    }

    #[test]
    fn parses_a_valid_manifest() {
        let manifest = PluginManifestV2::parse(&valid_manifest_json()).expect("parse");
        assert_eq!(manifest.schema_version, MANIFEST_SCHEMA_VERSION);
        assert_eq!(manifest.name, "example-plugin");
        assert_eq!(manifest.version, "1.2.3");
        assert_eq!(manifest.entry.as_deref(), Some("example-plugin.wasm"));
        assert_eq!(
            manifest.capabilities().to_vec(),
            capabilities(&["state.read", "send", "http"])
        );
        assert_eq!(
            manifest.update,
            Some(PluginUpdateSource {
                repository: "owner/repo".to_string()
            })
        );
    }

    #[test]
    fn accepts_pre_release_versions() {
        for version in ["1.2.3", "0.0.1-beta.2", "10.20.30+build.7"] {
            let mut manifest = PluginManifestV2::parse(&valid_manifest_json()).expect("parse");
            manifest.version = version.to_string();
            manifest
                .validate()
                .unwrap_or_else(|error| panic!("version '{version}' must be accepted: {error}"));
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_manifest_json()).expect("json");
        value["unexpected"] = serde_json::json!(true);
        let error = PluginManifestV2::parse(&value.to_string()).expect_err("unknown field");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn rejects_unsupported_schema_version() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_manifest_json()).expect("json");
        value["schema_version"] = serde_json::json!(3);
        let error = PluginManifestV2::parse(&value.to_string()).expect_err("schema version");
        let unsupported = matches!(error, ManifestError::UnsupportedSchemaVersion { found: 3 });
        assert!(unsupported, "{error}");
    }

    #[test]
    fn rejects_unsupported_api_version() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_manifest_json()).expect("json");
        value["api_version"] = serde_json::json!(2);
        let error = PluginManifestV2::parse(&value.to_string()).expect_err("api version");
        let unsupported = matches!(error, ManifestError::UnsupportedApiVersion { found: 2 });
        assert!(unsupported, "{error}");
    }

    #[test]
    fn rejects_missing_required_fields() {
        for field in ["schema_version", "name", "version", "api_version"] {
            let mut value: serde_json::Value =
                serde_json::from_str(&valid_manifest_json()).expect("json");
            value.as_object_mut().expect("object").remove(field);
            assert!(
                PluginManifestV2::parse(&value.to_string()).is_err(),
                "missing '{field}' must be rejected"
            );
        }
    }

    #[test]
    fn rejects_invalid_names() {
        for name in ["", "..", "plugins/evil", "bad name", "名字"] {
            let manifest = PluginManifestV2::from_legacy(name.to_string(), Vec::new());
            assert!(
                manifest.validate().is_err(),
                "name '{name}' must be rejected"
            );
        }
    }

    #[test]
    fn rejects_invalid_versions() {
        for version in ["", "1.2", "1.2.3.4", "v1.2.3", "1.2.3-", "abc"] {
            let mut manifest = PluginManifestV2::from_legacy("example", Vec::new());
            manifest.version = version.to_string();
            assert!(
                manifest.validate().is_err(),
                "version '{version}' must be rejected"
            );
        }
    }

    #[test]
    fn rejects_duplicate_and_invalid_capabilities() {
        let mut manifest = PluginManifestV2::from_legacy("example", Vec::new());
        manifest.capabilities = vec!["send".to_string(), "send".to_string()];
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::DuplicateCapability(_))
        ));

        for capability in ["", "bad capability", "state/read"] {
            manifest.capabilities = vec![capability.to_string()];
            assert!(
                manifest.validate().is_err(),
                "capability '{capability}' must be rejected"
            );
        }
    }

    #[test]
    fn accepts_every_capability_from_the_catalog() {
        let all = crate::capabilities::CAPABILITIES
            .iter()
            .map(|spec| spec.name.to_string())
            .collect::<Vec<_>>();
        let manifest = PluginManifestV2::from_legacy("example", all);
        manifest
            .validate()
            .expect("every catalog capability must be a valid manifest grant");
    }

    #[test]
    fn rejects_unknown_capability() {
        for unknown in ["root.everything", "__unsupported", "admin.all"] {
            let mut manifest = PluginManifestV2::from_legacy("example", Vec::new());
            manifest.capabilities = vec!["send".to_string(), unknown.to_string()];
            let error = manifest
                .validate()
                .expect_err("unknown capability must be rejected");
            assert!(
                error.to_string().contains("unknown capability"),
                "'{unknown}' must be reported as unknown: {error}"
            );
        }
        let raw = serde_json::json!({
            "schema_version": 2,
            "name": "example",
            "version": "1.0.0",
            "api_version": 3,
            "capabilities": ["root.everything"]
        })
        .to_string();
        assert!(
            PluginManifestV2::parse(&raw).is_err(),
            "unknown capability in a parsed manifest must be rejected"
        );
        assert!(
            parse_legacy_capabilities(r#"["root.everything"]"#).is_err(),
            "unknown capability in a legacy sidecar must be rejected"
        );
    }

    #[test]
    fn rejects_invalid_entry_files() {
        let mut manifest = PluginManifestV2::from_legacy("example", Vec::new());
        for entry in ["", "../evil.wasm", "sub/dir/plugin.wasm", "plugin.txt"] {
            manifest.entry = Some(entry.to_string());
            assert!(
                manifest.validate().is_err(),
                "entry '{entry}' must be rejected"
            );
        }
        manifest.entry = Some("example.wasm".to_string());
        manifest.validate().expect("valid entry");
    }

    #[test]
    fn rejects_invalid_update_repository() {
        let mut manifest = PluginManifestV2::from_legacy("example", Vec::new());
        for repository in [
            "",
            "owner",
            "owner/",
            "/repo",
            "owner/repo/extra",
            "own er/repo",
        ] {
            manifest.update = Some(PluginUpdateSource {
                repository: repository.to_string(),
            });
            assert!(
                manifest.validate().is_err(),
                "repository '{repository}' must be rejected"
            );
        }
        manifest.update = Some(PluginUpdateSource {
            repository: "owner/repo".to_string(),
        });
        manifest.validate().expect("valid repository");
    }

    #[test]
    fn parses_legacy_capabilities_array_and_object() {
        let array = r#"["state.read", "send"]"#;
        assert_eq!(
            parse_legacy_capabilities(array).expect("array"),
            capabilities(&["state.read", "send"])
        );
        let object = r#"{"capabilities": ["state.read", "http"]}"#;
        assert_eq!(
            parse_legacy_capabilities(object).expect("object"),
            capabilities(&["state.read", "http"])
        );
    }

    #[test]
    fn rejects_malformed_legacy_capabilities() {
        for raw in [
            r#"{"other": []}"#,
            r#""state.read""#,
            r#"[1, 2]"#,
            r#"["send", "send"]"#,
            "not json",
        ] {
            assert!(
                parse_legacy_capabilities(raw).is_err(),
                "legacy sidecar '{raw}' must be rejected"
            );
        }
    }

    #[test]
    fn legacy_conversion_keeps_capabilities() {
        let manifest = PluginManifestV2::from_legacy(
            "example",
            ["state.read".to_string(), "send".to_string()].to_vec(),
        );
        assert_eq!(manifest.name, "example");
        assert_eq!(
            manifest.capabilities().to_vec(),
            capabilities(&["state.read", "send"])
        );
        manifest.validate().expect("legacy conversion is valid");
    }
}
