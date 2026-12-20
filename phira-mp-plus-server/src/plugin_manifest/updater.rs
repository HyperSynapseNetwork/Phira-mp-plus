//! On-disk layout for plugin updates, pending approvals and version rollback.
//!
//! The module owns the file conventions used by the plugin manager so update,
//! approval and rollback paths share one implementation:
//!
//! ```text
//! plugins/
//!   <id>.wasm                   (may embed a `pmp-manifest` custom section)
//!   <id>.manifest.json          (optional sibling manifest v2)
//!   <id>.capabilities.json      (optional legacy capability sidecar)
//!   <id>.pending.json           (pending approval state)
//!   .pending/<id>/              (staged files of the version awaiting approval)
//!   .versions/<id>/index.json   (backup history, oldest first, at most 3)
//!   .versions/<id>/<snapshot>/  (files of one previous version)
//! ```
//!
//! Declarations resolve in one order everywhere: the embedded `pmp-manifest`
//! section in the wasm binary, then `<id>.manifest.json`, then the legacy
//! sidecar, then the default grant. Active files are replaced through a
//! temporary file and rename, and backups and pending state are restricted to
//! the owner on Unix (0600 files, 0700 directories). The staging and backup
//! directories sit below the plugin directory so the `*.wasm` scan never
//! treats their files as plugins.

use super::embedded;
use super::{parse_legacy_capabilities, PluginManifestV2, CAPABILITIES_FILE_SUFFIX};
use crate::capabilities;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Suffix of the pending approval state file next to the plugin wasm file.
pub const PENDING_STATE_SUFFIX: &str = ".pending.json";
/// Directory holding staged files for pending updates.
pub const PENDING_DIR_NAME: &str = ".pending";
/// Directory holding version backups.
pub const VERSIONS_DIR_NAME: &str = ".versions";
/// File name of the version history index inside `.versions/<id>/`.
pub const VERSION_INDEX_FILE: &str = "index.json";
/// File name of the wasm payload inside a snapshot or staging directory.
pub const SNAPSHOT_WASM_FILE: &str = "plugin.wasm";
/// File name of the manifest inside a snapshot or staging directory.
pub const SNAPSHOT_MANIFEST_FILE: &str = "manifest.json";
/// File name of the legacy capability sidecar inside a snapshot or staging directory.
pub const SNAPSHOT_CAPABILITIES_FILE: &str = "capabilities.json";
/// Number of previous versions kept for `plugin rollback`.
pub const MAX_RETAINED_VERSIONS: usize = 3;

/// Raw files that describe one installed or staged plugin version.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginFiles {
    pub wasm: Vec<u8>,
    /// `None` when the version has no manifest v2 and relies on the legacy sidecar.
    pub manifest: Option<Vec<u8>>,
    /// `None` when the version has no legacy capability sidecar.
    pub capabilities: Option<Vec<u8>>,
}

/// A version waiting for operator approval before it may be activated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    /// Plugin file stem, used to derive every path in the layout.
    pub stable_id: String,
    /// Plugin identity shown to operators (manifest name when available).
    pub name: String,
    pub old_version: String,
    pub new_version: String,
    /// Added capabilities that required approval.
    pub sensitive_added: Vec<String>,
    /// Every capability added by the pending version.
    pub added: Vec<String>,
    /// Every capability removed by the pending version.
    pub removed: Vec<String>,
    /// Capability set of the installed version at staging time.
    pub old_capabilities: Vec<String>,
    /// Capability set of the staged version.
    pub new_capabilities: Vec<String>,
    /// SHA256 of the staged wasm payload; verified again before activation.
    pub sha256: String,
    /// Unix timestamp in milliseconds when the update was staged.
    pub created_at_ms: u64,
}

/// One previous version kept for rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRecord {
    pub version: String,
    pub snapshot: String,
    pub sha256: String,
    pub saved_at_ms: u64,
}

/// Ordered backup history of one plugin (oldest first).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionIndex {
    #[serde(default)]
    pub versions: Vec<VersionRecord>,
}

/// Validated update asset read from a local file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAsset {
    /// Files ready to be installed as the new active version.
    pub files: PluginFiles,
    /// Parsed manifest v2 when the asset carries one.
    pub manifest: Option<PluginManifestV2>,
    /// Declared capability set, sorted.
    pub capabilities: Vec<String>,
    pub version: String,
    pub sha256: String,
}

/// Current Unix time in milliseconds.
pub fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Lowercase hex SHA256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Validate and normalize an expected SHA256 digest.
pub fn normalize_sha256(expected: &str) -> Result<String, String> {
    let normalized = expected.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid SHA256 digest '{expected}': expected 64 hexadecimal characters"
        ));
    }
    Ok(normalized)
}

/// Whether the capability catalog marks `capability` as sensitive.
pub fn is_capability_sensitive(capability: &str) -> bool {
    capabilities::lookup(capability)
        .map(|spec| spec.sensitive)
        .unwrap_or(false)
}

/// Active wasm path of a plugin.
pub fn active_wasm_path(plugins_dir: &Path, stable_id: &str) -> PathBuf {
    plugins_dir.join(format!("{stable_id}.wasm"))
}

/// Active manifest v2 path of a plugin.
pub fn active_manifest_path(plugins_dir: &Path, stable_id: &str) -> PathBuf {
    plugins_dir.join(format!("{stable_id}.manifest.json"))
}

/// Active legacy capability sidecar path of a plugin.
pub fn active_capabilities_path(plugins_dir: &Path, stable_id: &str) -> PathBuf {
    plugins_dir.join(format!("{stable_id}{CAPABILITIES_FILE_SUFFIX}"))
}

/// Pending approval state file of a plugin.
pub fn pending_state_path(plugins_dir: &Path, stable_id: &str) -> PathBuf {
    plugins_dir.join(format!("{stable_id}{PENDING_STATE_SUFFIX}"))
}

/// Staging directory of a pending update.
pub fn pending_stage_dir(plugins_dir: &Path, stable_id: &str) -> PathBuf {
    plugins_dir.join(PENDING_DIR_NAME).join(stable_id)
}

/// Backup directory of one plugin.
pub fn versions_root(plugins_dir: &Path, stable_id: &str) -> PathBuf {
    plugins_dir.join(VERSIONS_DIR_NAME).join(stable_id)
}

/// Directory of one backup snapshot.
pub fn snapshot_dir(plugins_dir: &Path, stable_id: &str, snapshot: &str) -> PathBuf {
    versions_root(plugins_dir, stable_id).join(snapshot)
}

/// Manifest path that belongs to a wasm file (`<stem>.manifest.json`).
pub fn manifest_path_for_wasm(wasm_path: &Path) -> PathBuf {
    wasm_path.with_extension("manifest.json")
}

/// Read the effective manifest for a plugin wasm file.
///
/// An embedded `pmp-manifest` custom section wins over
/// `<stem>.manifest.json` next to the wasm file. Returns `None` when neither
/// exists (a legacy plugin); a present declaration must parse and validate.
pub fn read_manifest_for_wasm(wasm_path: &Path) -> Result<Option<PluginManifestV2>, String> {
    embedded::load_effective_manifest(wasm_path)
}

/// Read and validate the sibling `<stem>.manifest.json` of a wasm file.
///
/// Returns `None` when the file does not exist. A present manifest must parse
/// and validate; its optional `entry` must name the wasm file it sits next to.
pub(super) fn read_sibling_manifest_for_wasm(
    wasm_path: &Path,
) -> Result<Option<PluginManifestV2>, String> {
    let manifest_path = manifest_path_for_wasm(wasm_path);
    if !manifest_path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("read manifest '{}': {error}", manifest_path.display()))?;
    let manifest = PluginManifestV2::parse(&raw)
        .map_err(|error| format!("invalid manifest '{}': {error}", manifest_path.display()))?;
    if let Some(entry) = manifest.entry.as_deref() {
        let actual = wasm_path.file_name().and_then(|name| name.to_str());
        if actual != Some(entry) {
            return Err(format!(
                "manifest '{}' entry '{entry}' does not match plugin file '{}'",
                manifest_path.display(),
                actual.unwrap_or("<non-UTF-8>")
            ));
        }
    }
    Ok(Some(manifest))
}

fn legacy_or_default_capabilities(wasm_path: &Path) -> Result<Vec<String>, String> {
    let path = wasm_path
        .to_str()
        .ok_or_else(|| "plugin path is not UTF-8".to_string())?;
    let mut capabilities: Vec<String> = crate::wasm_host_helpers::load_manifest_capabilities(path)?
        .into_iter()
        .collect();
    capabilities.sort();
    Ok(capabilities)
}

/// Capability set declared by the files currently installed for a plugin.
///
/// Resolution order: embedded `pmp-manifest` → sibling `<stem>.manifest.json`
/// → legacy `<stem>.capabilities.json` sidecar → default grant.
pub fn installed_capabilities(plugins_dir: &Path, stable_id: &str) -> Result<Vec<String>, String> {
    let wasm_path = active_wasm_path(plugins_dir, stable_id);
    if !wasm_path.exists() {
        return Err(format!(
            "installed plugin '{stable_id}' was not found at '{}'",
            wasm_path.display()
        ));
    }
    if let Some(manifest) = read_manifest_for_wasm(&wasm_path)? {
        let mut capabilities = manifest.capabilities().to_vec();
        capabilities.sort();
        return Ok(capabilities);
    }
    legacy_or_default_capabilities(&wasm_path)
}

/// Manifest version declared by the installed files, if an embedded or sibling
/// manifest exists.
pub fn installed_manifest_version(
    plugins_dir: &Path,
    stable_id: &str,
) -> Result<Option<String>, String> {
    read_manifest_for_wasm(&active_wasm_path(plugins_dir, stable_id))
        .map(|manifest| manifest.map(|manifest| manifest.version))
}

/// Read the active files of a plugin. The wasm file must exist.
pub fn read_active_files(plugins_dir: &Path, stable_id: &str) -> Result<PluginFiles, String> {
    let wasm_path = active_wasm_path(plugins_dir, stable_id);
    if !wasm_path.exists() {
        return Err(format!(
            "installed plugin '{stable_id}' was not found at '{}'",
            wasm_path.display()
        ));
    }
    let wasm = std::fs::read(&wasm_path)
        .map_err(|error| format!("read plugin file '{}': {error}", wasm_path.display()))?;
    let manifest = read_optional_file(&active_manifest_path(plugins_dir, stable_id))?;
    let capabilities = read_optional_file(&active_capabilities_path(plugins_dir, stable_id))?;
    Ok(PluginFiles {
        wasm,
        manifest,
        capabilities,
    })
}

/// Atomically install `files` as the active version of a plugin.
///
/// Files absent from `files` are removed so a stale manifest or legacy sidecar
/// cannot keep declaring capabilities from the previous version.
pub fn write_active_files(
    plugins_dir: &Path,
    stable_id: &str,
    files: &PluginFiles,
) -> Result<(), String> {
    std::fs::create_dir_all(plugins_dir).map_err(|error| {
        format!(
            "create plugins directory '{}': {error}",
            plugins_dir.display()
        )
    })?;
    write_private_atomic(&active_wasm_path(plugins_dir, stable_id), &files.wasm)?;
    write_optional_file(
        &active_manifest_path(plugins_dir, stable_id),
        files.manifest.as_deref(),
    )?;
    write_optional_file(
        &active_capabilities_path(plugins_dir, stable_id),
        files.capabilities.as_deref(),
    )?;
    Ok(())
}

/// Load and validate a local update asset.
///
/// `asset_wasm_path` is the new wasm payload. The manifest is taken from an
/// embedded `pmp-manifest` custom section when present; otherwise from
/// `manifest_override` when given; otherwise from
/// `<asset-stem>.manifest.json` next to the payload. Without any manifest,
/// `<asset-stem>.capabilities.json` is used when present, and the default grant
/// applies otherwise.
pub fn load_update_asset(
    asset_wasm_path: &Path,
    target_stable_id: &str,
    manifest_override: Option<&Path>,
) -> Result<UpdateAsset, String> {
    if asset_wasm_path.extension().and_then(|ext| ext.to_str()) != Some("wasm") {
        return Err(format!(
            "update asset '{}' must be a .wasm file",
            asset_wasm_path.display()
        ));
    }
    let wasm = std::fs::read(asset_wasm_path)
        .map_err(|error| format!("read update asset '{}': {error}", asset_wasm_path.display()))?;
    if !wasm.starts_with(b"\0asm") {
        return Err(format!(
            "update asset '{}' is not a WebAssembly module",
            asset_wasm_path.display()
        ));
    }
    let sha256 = sha256_hex(&wasm);
    let target_file_name = format!("{target_stable_id}.wasm");

    let embedded_manifest = embedded::read_embedded_manifest(&wasm)
        .map_err(|error| format!("update asset '{}': {error}", asset_wasm_path.display()))?;
    if let Some(manifest) = embedded_manifest {
        // The declaration travels inside the hashed wasm bytes, so an
        // external manifest file (sibling or explicit override) must not
        // replace it. `entry` is schema-validated but not matched against the
        // installed file name: the binary itself is the entry.
        let mut capabilities = manifest.capabilities().to_vec();
        capabilities.sort();
        return Ok(UpdateAsset {
            files: PluginFiles {
                wasm,
                manifest: None,
                capabilities: None,
            },
            version: manifest.version.clone(),
            manifest: Some(manifest),
            capabilities,
            sha256,
        });
    }

    let manifest_path = match manifest_override {
        Some(path) => Some(path.to_path_buf()),
        None => {
            let sibling = manifest_path_for_wasm(asset_wasm_path);
            sibling.exists().then_some(sibling)
        }
    };

    if let Some(manifest_path) = manifest_path {
        let raw = std::fs::read_to_string(&manifest_path).map_err(|error| {
            format!(
                "read update manifest '{}': {error}",
                manifest_path.display()
            )
        })?;
        let mut manifest = PluginManifestV2::parse(&raw).map_err(|error| {
            format!(
                "invalid update manifest '{}': {error}",
                manifest_path.display()
            )
        })?;
        if let Some(entry) = manifest.entry.as_deref() {
            let asset_name = asset_wasm_path.file_name().and_then(|name| name.to_str());
            if entry != target_file_name && Some(entry) != asset_name {
                return Err(format!(
                    "update manifest entry '{entry}' must match '{target_file_name}'"
                ));
            }
        }
        // The installed manifest always names the file the loader will read.
        if manifest.entry.is_some() {
            manifest.entry = Some(target_file_name);
        }
        let manifest_bytes = format!(
            "{}\n",
            serde_json::to_string_pretty(&manifest)
                .map_err(|error| format!("serialize update manifest: {error}"))?
        );
        let mut capabilities = manifest.capabilities().to_vec();
        capabilities.sort();
        return Ok(UpdateAsset {
            files: PluginFiles {
                wasm,
                manifest: Some(manifest_bytes.into_bytes()),
                capabilities: None,
            },
            version: manifest.version.clone(),
            manifest: Some(manifest),
            capabilities,
            sha256,
        });
    }

    let sidecar_path = asset_wasm_path.with_extension("capabilities.json");
    let (capabilities, capabilities_bytes) = if sidecar_path.exists() {
        let raw = std::fs::read_to_string(&sidecar_path).map_err(|error| {
            format!(
                "read update capability sidecar '{}': {error}",
                sidecar_path.display()
            )
        })?;
        let mut capabilities = parse_legacy_capabilities(&raw).map_err(|error| {
            format!(
                "invalid update capability sidecar '{}': {error}",
                sidecar_path.display()
            )
        })?;
        capabilities.sort();
        let bytes = serde_json::to_vec(&capabilities)
            .map_err(|error| format!("serialize update capability sidecar: {error}"))?;
        (capabilities, Some(bytes))
    } else {
        let mut capabilities: Vec<String> = crate::wasm_host_helpers::default_capabilities()
            .into_iter()
            .collect();
        capabilities.sort();
        (capabilities, None)
    };

    Ok(UpdateAsset {
        files: PluginFiles {
            wasm,
            manifest: None,
            capabilities: capabilities_bytes,
        },
        version: "0.0.0".to_string(),
        manifest: None,
        capabilities,
        sha256,
    })
}

/// Read the backup history of a plugin (oldest first).
pub fn read_version_index(plugins_dir: &Path, stable_id: &str) -> Result<VersionIndex, String> {
    let path = versions_root(plugins_dir, stable_id).join(VERSION_INDEX_FILE);
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|error| format!("parse version index '{}': {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(VersionIndex::default()),
        Err(error) => Err(format!("read version index '{}': {error}", path.display())),
    }
}

/// Persist the backup history of a plugin.
pub fn write_version_index(
    plugins_dir: &Path,
    stable_id: &str,
    index: &VersionIndex,
) -> Result<(), String> {
    let root = versions_root(plugins_dir, stable_id);
    private_dir(&root)?;
    let bytes = serde_json::to_vec_pretty(index)
        .map_err(|error| format!("serialize version index: {error}"))?;
    write_private_atomic(&root.join(VERSION_INDEX_FILE), &bytes)
}

/// Save `files` as the newest backup of `version` and prune the oldest records
/// beyond [`MAX_RETAINED_VERSIONS`].
pub fn save_version_backup(
    plugins_dir: &Path,
    stable_id: &str,
    version: &str,
    files: &PluginFiles,
) -> Result<VersionRecord, String> {
    private_dir(&plugins_dir.join(VERSIONS_DIR_NAME))?;
    let root = versions_root(plugins_dir, stable_id);
    private_dir(&root)?;

    let mut index = read_version_index(plugins_dir, stable_id)?;
    let snapshot = next_snapshot_name(&root)?;
    let snapshot_path = root.join(&snapshot);
    if let Err(error) = write_snapshot(&snapshot_path, files) {
        let _ = std::fs::remove_dir_all(&snapshot_path);
        return Err(error);
    }

    let record = VersionRecord {
        version: version.to_string(),
        snapshot: snapshot.clone(),
        sha256: sha256_hex(&files.wasm),
        saved_at_ms: unix_time_ms(),
    };
    index.versions.push(record.clone());
    let mut removed = Vec::new();
    while index.versions.len() > MAX_RETAINED_VERSIONS {
        removed.push(index.versions.remove(0));
    }
    if let Err(error) = write_version_index(plugins_dir, stable_id, &index) {
        let _ = std::fs::remove_dir_all(&snapshot_path);
        return Err(error);
    }
    for old in removed {
        let _ = std::fs::remove_dir_all(root.join(&old.snapshot));
    }
    Ok(record)
}

/// Remove one backup record and its snapshot; used when an apply transaction
/// fails after the backup was written.
pub fn remove_version_backup(
    plugins_dir: &Path,
    stable_id: &str,
    record: &VersionRecord,
) -> Result<(), String> {
    let mut index = read_version_index(plugins_dir, stable_id)?;
    let before = index.versions.len();
    index
        .versions
        .retain(|entry| entry.snapshot != record.snapshot);
    if index.versions.len() != before {
        write_version_index(plugins_dir, stable_id, &index)?;
    }
    let dir = snapshot_dir(plugins_dir, stable_id, &record.snapshot);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|error| format!("remove version backup '{}': {error}", dir.display()))?;
    }
    Ok(())
}

/// Read one backup snapshot and verify its wasm payload against the recorded
/// SHA256.
///
/// The snapshot's effective declaration (embedded `pmp-manifest` → snapshot
/// manifest → snapshot sidecar → default grant) must be valid before the
/// snapshot is allowed to replace the active version.
pub fn read_version_snapshot(
    plugins_dir: &Path,
    stable_id: &str,
    record: &VersionRecord,
) -> Result<PluginFiles, String> {
    let dir = snapshot_dir(plugins_dir, stable_id, &record.snapshot);
    let wasm = std::fs::read(dir.join(SNAPSHOT_WASM_FILE))
        .map_err(|error| format!("read version backup '{}': {error}", dir.display()))?;
    let actual = sha256_hex(&wasm);
    if actual != record.sha256 {
        return Err(format!(
            "version backup '{}' is corrupted: recorded SHA256 {}, found {}",
            dir.display(),
            record.sha256,
            actual
        ));
    }
    let manifest = read_optional_file(&dir.join(SNAPSHOT_MANIFEST_FILE))?;
    let capabilities = read_optional_file(&dir.join(SNAPSHOT_CAPABILITIES_FILE))?;
    declared_capabilities(
        &wasm,
        manifest.as_deref(),
        capabilities.as_deref(),
        "version backup",
    )?;
    Ok(PluginFiles {
        wasm,
        manifest,
        capabilities,
    })
}

/// Stage a pending update without touching the active files.
pub fn stage_pending_update(
    plugins_dir: &Path,
    pending: &PendingUpdate,
    files: &PluginFiles,
) -> Result<(), String> {
    let stage_dir = pending_stage_dir(plugins_dir, &pending.stable_id);
    let state_path = pending_state_path(plugins_dir, &pending.stable_id);
    let result = (|| -> Result<(), String> {
        private_dir(&plugins_dir.join(PENDING_DIR_NAME))?;
        if stage_dir.exists() {
            std::fs::remove_dir_all(&stage_dir).map_err(|error| {
                format!("clean pending staging '{}': {error}", stage_dir.display())
            })?;
        }
        write_snapshot(&stage_dir, files)?;
        let bytes = serde_json::to_vec_pretty(pending)
            .map_err(|error| format!("serialize pending update: {error}"))?;
        write_private_atomic(&state_path, &bytes)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&stage_dir);
        let _ = std::fs::remove_file(&state_path);
    }
    result
}

/// Read the pending approval state of a plugin, if any.
pub fn read_pending_update(
    plugins_dir: &Path,
    stable_id: &str,
) -> Result<Option<PendingUpdate>, String> {
    let path = pending_state_path(plugins_dir, stable_id);
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let pending: PendingUpdate = serde_json::from_str(&raw).map_err(|error| {
                format!("parse pending update state '{}': {error}", path.display())
            })?;
            if pending.stable_id != stable_id {
                return Err(format!(
                    "pending update state '{}' belongs to plugin '{}', not '{stable_id}'",
                    path.display(),
                    pending.stable_id
                ));
            }
            Ok(Some(pending))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "read pending update state '{}': {error}",
            path.display()
        )),
    }
}

/// List every readable pending update in a plugin directory.
pub fn list_pending_updates(plugins_dir: &Path) -> Vec<PendingUpdate> {
    let Ok(entries) = std::fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut pending = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.ends_with(PENDING_STATE_SUFFIX) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        match serde_json::from_str::<PendingUpdate>(&raw) {
            Ok(item) => pending.push(item),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "ignoring malformed pending update state"
                );
            }
        }
    }
    pending.sort_by(|left, right| left.stable_id.cmp(&right.stable_id));
    pending
}

/// Read and re-validate the staged files of a pending update.
pub fn read_pending_files(
    plugins_dir: &Path,
    pending: &PendingUpdate,
) -> Result<PluginFiles, String> {
    let stage_dir = pending_stage_dir(plugins_dir, &pending.stable_id);
    let wasm = std::fs::read(stage_dir.join(SNAPSHOT_WASM_FILE))
        .map_err(|error| format!("read staged update '{}': {error}", stage_dir.display()))?;
    let actual = sha256_hex(&wasm);
    if actual != pending.sha256 {
        return Err(format!(
            "staged update for '{}' changed after staging: expected SHA256 {}, found {}",
            pending.name, pending.sha256, actual
        ));
    }
    if !wasm.starts_with(b"\0asm") {
        return Err(format!(
            "staged update for '{}' is not a WebAssembly module",
            pending.name
        ));
    }
    let manifest = read_optional_file(&stage_dir.join(SNAPSHOT_MANIFEST_FILE))?;
    let capabilities = read_optional_file(&stage_dir.join(SNAPSHOT_CAPABILITIES_FILE))?;
    let declared = declared_capabilities(
        &wasm,
        manifest.as_deref(),
        capabilities.as_deref(),
        "staged update",
    )?;
    let mut recorded = pending.new_capabilities.clone();
    recorded.sort();
    if declared != recorded {
        return Err(format!(
            "staged update for '{}' declares capabilities {declared:?}, pending state recorded {recorded:?}",
            pending.name
        ));
    }
    Ok(PluginFiles {
        wasm,
        manifest,
        capabilities,
    })
}

/// Declared capability set of a set of plugin files, in resolution order:
/// embedded `pmp-manifest` → manifest → legacy sidecar → default grant.
///
/// `context` prefixes validation errors so pending updates and backup snapshots
/// report which artifact was rejected.
fn declared_capabilities(
    wasm: &[u8],
    manifest: Option<&[u8]>,
    capabilities: Option<&[u8]>,
    context: &str,
) -> Result<Vec<String>, String> {
    let embedded_declaration = embedded::read_embedded_manifest(wasm)
        .map_err(|error| format!("{context} embedded manifest is invalid: {error}"))?;
    let mut declared = if let Some(embedded_manifest) = embedded_declaration {
        embedded_manifest.capabilities().to_vec()
    } else if let Some(bytes) = manifest {
        let raw = std::str::from_utf8(bytes)
            .map_err(|error| format!("{context} manifest is not UTF-8: {error}"))?;
        let parsed = PluginManifestV2::parse(raw)
            .map_err(|error| format!("{context} manifest is invalid: {error}"))?;
        parsed.capabilities().to_vec()
    } else if let Some(bytes) = capabilities {
        let raw = std::str::from_utf8(bytes)
            .map_err(|error| format!("{context} capability sidecar is not UTF-8: {error}"))?;
        parse_legacy_capabilities(raw)
            .map_err(|error| format!("{context} capability sidecar is invalid: {error}"))?
    } else {
        crate::wasm_host_helpers::default_capabilities()
            .into_iter()
            .collect::<Vec<_>>()
    };
    declared.sort();
    Ok(declared)
}

/// Discard a pending update, keeping the active version untouched.
///
/// Returns the discarded state, or `None` when the plugin had no pending
/// update (so callers can report a clear, idempotent response).
pub fn clear_pending_update(
    plugins_dir: &Path,
    stable_id: &str,
) -> Result<Option<PendingUpdate>, String> {
    let Some(pending) = read_pending_update(plugins_dir, stable_id)? else {
        return Ok(None);
    };
    let state_path = pending_state_path(plugins_dir, stable_id);
    match std::fs::remove_file(&state_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "remove pending state '{}': {error}",
                state_path.display()
            ))
        }
    }
    let stage_dir = pending_stage_dir(plugins_dir, stable_id);
    if stage_dir.exists() {
        std::fs::remove_dir_all(&stage_dir).map_err(|error| {
            format!("remove pending staging '{}': {error}", stage_dir.display())
        })?;
    }
    Ok(Some(pending))
}

fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read '{}': {error}", path.display())),
    }
}

fn write_optional_file(path: &Path, bytes: Option<&[u8]>) -> Result<(), String> {
    match bytes {
        Some(bytes) => write_private_atomic(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("remove stale '{}': {error}", path.display())),
        },
    }
}

fn write_snapshot(path: &Path, files: &PluginFiles) -> Result<(), String> {
    private_dir(path)?;
    write_private_atomic(&path.join(SNAPSHOT_WASM_FILE), &files.wasm)?;
    if let Some(manifest) = &files.manifest {
        write_private_atomic(&path.join(SNAPSHOT_MANIFEST_FILE), manifest)?;
    }
    if let Some(capabilities) = &files.capabilities {
        write_private_atomic(&path.join(SNAPSHOT_CAPABILITIES_FILE), capabilities)?;
    }
    Ok(())
}

fn next_snapshot_name(root: &Path) -> Result<String, String> {
    let mut next = 1u64;
    let entries = std::fs::read_dir(root)
        .map_err(|error| format!("read versions dir '{}': {error}", root.display()))?;
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(number) = name
            .strip_prefix('v')
            .and_then(|value| value.parse::<u64>().ok())
        {
            next = next.max(number.saturating_add(1));
        }
    }
    Ok(format!("v{next}"))
}

/// Atomic write followed by owner-only permissions on Unix.
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::wasm_host_helpers::atomic_write(path, bytes)?;
    restrict_file_permissions(path)
}

/// Create a directory and restrict it to the owner on Unix.
fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|error| format!("create directory '{}': {error}", path.display()))?;
    restrict_dir_permissions(path)
}

#[cfg(unix)]
fn restrict_file_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("set permissions on '{}': {error}", path.display()))
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn restrict_dir_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("set permissions on '{}': {error}", path.display()))
}

#[cfg(not(unix))]
fn restrict_dir_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_dir(tag: &str) -> PathBuf {
        let nonce = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "plugin_updater_{tag}_{}_{}",
            std::process::id(),
            nonce
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest_json(name: &str, version: &str, capabilities: &[&str]) -> String {
        serde_json::json!({
            "schema_version": 2,
            "name": name,
            "version": version,
            "api_version": 3,
            "capabilities": capabilities,
        })
        .to_string()
    }

    fn encode_leb128(mut value: u32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                return out;
            }
        }
    }

    fn wasm_with_custom_section(name: &str, payload: &[u8]) -> Vec<u8> {
        let mut body = encode_leb128(name.len() as u32);
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(payload);
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        bytes.push(0);
        bytes.extend_from_slice(&encode_leb128(body.len() as u32));
        bytes.extend_from_slice(&body);
        bytes
    }

    fn wasm_with_embedded_manifest(manifest: &str) -> Vec<u8> {
        wasm_with_custom_section("pmp-manifest", manifest.as_bytes())
    }

    /// Valid minimal core module carrying `tag` in an ignored custom section.
    fn tagged_wasm(tag: &str) -> Vec<u8> {
        wasm_with_custom_section("test-tag", tag.as_bytes())
    }

    fn files(wasm: &[u8], manifest: Option<String>) -> PluginFiles {
        PluginFiles {
            wasm: wasm.to_vec(),
            manifest: manifest.map(String::into_bytes),
            capabilities: None,
        }
    }

    #[test]
    fn sha256_matches_known_digest_and_rejects_malformed_expectations() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            normalize_sha256(" BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD ")
                .unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        for invalid in ["", "abc", &"z".repeat(64), &"a".repeat(63)] {
            assert!(
                normalize_sha256(invalid).is_err(),
                "digest '{invalid}' must be rejected"
            );
        }
    }

    #[test]
    fn manifest_reader_prefers_v2_and_rejects_invalid_or_mismatched_entry() {
        let dir = test_dir("manifest");
        let wasm = dir.join("demo.wasm");
        std::fs::write(&wasm, b"\0asm\x01\0\0\0").unwrap();
        assert!(
            read_manifest_for_wasm(&wasm).unwrap().is_none(),
            "missing manifest is a legacy plugin"
        );

        let manifest = dir.join("demo.manifest.json");
        std::fs::write(&manifest, manifest_json("demo", "1.2.3", &["send"])).unwrap();
        let parsed = read_manifest_for_wasm(&wasm)
            .unwrap()
            .expect("manifest must be read");
        assert_eq!(parsed.version, "1.2.3");
        assert_eq!(parsed.capabilities(), &["send".to_string()]);

        // Unknown capability and mismatched entry are both rejected.
        std::fs::write(
            &manifest,
            manifest_json("demo", "1.2.3", &["root.everything"]),
        )
        .unwrap();
        let error = read_manifest_for_wasm(&wasm).expect_err("unknown capability");
        assert!(error.contains("unknown capability"), "{error}");

        let mut value: serde_json::Value =
            serde_json::from_str(&manifest_json("demo", "1.2.3", &["send"])).unwrap();
        value["entry"] = serde_json::json!("other.wasm");
        std::fs::write(&manifest, value.to_string()).unwrap();
        let error = read_manifest_for_wasm(&wasm).expect_err("entry mismatch");
        assert!(error.contains("does not match"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_resolution_prefers_embedded_then_sibling_then_sidecar() {
        let dir = test_dir("resolution");
        let wasm = dir.join("demo.wasm");
        let embedded = manifest_json("demo", "3.0.0", &["state.read"]);
        let sibling = manifest_json("demo", "2.0.0", &["send"]);
        std::fs::write(dir.join("demo.manifest.json"), &sibling).unwrap();
        std::fs::write(dir.join("demo.capabilities.json"), r#"["http"]"#).unwrap();

        // Embedded section wins over both the sibling manifest and the sidecar.
        std::fs::write(&wasm, wasm_with_embedded_manifest(&embedded)).unwrap();
        let parsed = read_manifest_for_wasm(&wasm).unwrap().expect("embedded");
        assert_eq!(parsed.version, "3.0.0");
        assert_eq!(
            installed_capabilities(&dir, "demo").unwrap(),
            vec!["state.read".to_string()]
        );
        assert_eq!(
            installed_manifest_version(&dir, "demo").unwrap().as_deref(),
            Some("3.0.0")
        );

        // Without the embedded section the sibling manifest wins over the sidecar.
        std::fs::write(&wasm, b"\0asm\x01\0\0\0").unwrap();
        let parsed = read_manifest_for_wasm(&wasm).unwrap().expect("sibling");
        assert_eq!(parsed.version, "2.0.0");
        assert_eq!(
            installed_capabilities(&dir, "demo").unwrap(),
            vec!["send".to_string()]
        );

        // Without a manifest the legacy sidecar is used.
        std::fs::remove_file(dir.join("demo.manifest.json")).unwrap();
        assert!(read_manifest_for_wasm(&wasm).unwrap().is_none());
        assert_eq!(
            installed_capabilities(&dir, "demo").unwrap(),
            vec!["http".to_string()]
        );

        // Without either declaration the default grant applies.
        std::fs::remove_file(dir.join("demo.capabilities.json")).unwrap();
        let mut defaults: Vec<String> = crate::wasm_host_helpers::default_capabilities()
            .into_iter()
            .collect();
        defaults.sort();
        assert_eq!(installed_capabilities(&dir, "demo").unwrap(), defaults);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_asset_prefers_embedded_manifest_over_external_declarations() {
        let dir = test_dir("asset_embedded");
        let asset = dir.join("next.wasm");
        let mut value: serde_json::Value =
            serde_json::from_str(&manifest_json("demo", "2.0.0", &["send"])).unwrap();
        value["entry"] = serde_json::json!("release-plugin.wasm");
        let embedded = value.to_string();
        std::fs::write(&asset, wasm_with_embedded_manifest(&embedded)).unwrap();
        // Conflicting sibling manifest, sidecar and explicit override.
        std::fs::write(
            dir.join("next.manifest.json"),
            manifest_json("demo", "9.0.0", &["admin"]),
        )
        .unwrap();
        std::fs::write(dir.join("next.capabilities.json"), r#"["http"]"#).unwrap();
        let override_path = dir.join("override.json");
        std::fs::write(&override_path, manifest_json("demo", "8.0.0", &["timer"])).unwrap();

        let loaded = load_update_asset(&asset, "demo", Some(&override_path)).unwrap();
        assert_eq!(loaded.version, "2.0.0");
        assert_eq!(loaded.capabilities, vec!["send"]);
        let parsed = loaded.manifest.as_ref().expect("embedded manifest parsed");
        assert_eq!(parsed.version, "2.0.0");
        assert_eq!(parsed.entry.as_deref(), Some("release-plugin.wasm"));
        assert!(
            loaded.files.manifest.is_none(),
            "embedded manifest must not be copied to a sibling file"
        );
        assert!(
            loaded.files.capabilities.is_none(),
            "embedded manifest must not fall back to a legacy sidecar"
        );
        assert_eq!(loaded.files.wasm, wasm_with_embedded_manifest(&embedded));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_asset_rejects_malformed_embedded_manifest() {
        let dir = test_dir("asset_embedded_bad");
        let asset = dir.join("next.wasm");
        std::fs::write(
            &asset,
            wasm_with_custom_section("pmp-manifest", b"{not json"),
        )
        .unwrap();
        std::fs::write(
            dir.join("next.manifest.json"),
            manifest_json("demo", "2.0.0", &["send"]),
        )
        .unwrap();
        let error = load_update_asset(&asset, "demo", None).expect_err("malformed embedded");
        assert!(error.contains("not a valid manifest"), "{error}");

        // A malformed section table is rejected before any sibling fallback.
        std::fs::write(&asset, b"\0asm\x01\0\0\0\x00\x7f").unwrap();
        let error = load_update_asset(&asset, "demo", None).expect_err("truncated section");
        assert!(error.contains("truncated"), "{error}");

        // Unknown capability in the embedded manifest is also rejected.
        let unknown = manifest_json("demo", "2.0.0", &["root.everything"]);
        std::fs::write(&asset, wasm_with_embedded_manifest(&unknown)).unwrap();
        let error = load_update_asset(&asset, "demo", None).expect_err("unknown capability");
        assert!(error.contains("unknown capability"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_asset_requires_manifest_or_legacy_declaration() {
        let dir = test_dir("asset");
        let asset = dir.join("demo.wasm");
        std::fs::write(&asset, b"\0asm\x01\0\0\0").unwrap();

        // No manifest and no sidecar: default grant.
        let loaded = load_update_asset(&asset, "demo", None).unwrap();
        let mut defaults: Vec<String> = crate::wasm_host_helpers::default_capabilities()
            .into_iter()
            .collect();
        defaults.sort();
        assert_eq!(loaded.capabilities, defaults);
        assert!(loaded.files.manifest.is_none());
        assert_eq!(loaded.version, "0.0.0");

        // Sibling manifest wins; entry is normalized to the installed file name.
        let mut value: serde_json::Value =
            serde_json::from_str(&manifest_json("demo", "2.0.0", &["send", "http"])).unwrap();
        value["entry"] = serde_json::json!("demo.wasm");
        std::fs::write(dir.join("demo.manifest.json"), value.to_string()).unwrap();
        let loaded = load_update_asset(&asset, "demo", None).unwrap();
        assert_eq!(loaded.version, "2.0.0");
        assert_eq!(loaded.capabilities, vec!["http", "send"]);
        let installed_manifest = loaded.manifest.expect("manifest parsed");
        assert_eq!(installed_manifest.entry.as_deref(), Some("demo.wasm"));
        let installed_bytes = loaded.files.manifest.expect("manifest bytes");
        let installed: PluginManifestV2 =
            serde_json::from_slice(&installed_bytes).expect("installed manifest parses");
        assert_eq!(installed.entry.as_deref(), Some("demo.wasm"));
        assert_eq!(
            installed.capabilities(),
            &["send".to_string(), "http".to_string()]
        );

        // An explicit manifest overrides the sibling; unknown capability fails.
        std::fs::write(
            dir.join("custom-manifest.json"),
            manifest_json("demo", "3.0.0", &["admin"]),
        )
        .unwrap();
        let loaded =
            load_update_asset(&asset, "demo", Some(&dir.join("custom-manifest.json"))).unwrap();
        assert_eq!(loaded.version, "3.0.0");
        assert_eq!(loaded.capabilities, vec!["admin"]);

        std::fs::write(
            dir.join("bad-manifest.json"),
            manifest_json("demo", "4.0.0", &["root.everything"]),
        )
        .unwrap();
        let error = load_update_asset(&asset, "demo", Some(&dir.join("bad-manifest.json")))
            .expect_err("invalid manifest must reject the asset");
        assert!(error.contains("unknown capability"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_asset_rejects_non_wasm_payloads_and_bad_sha() {
        let dir = test_dir("asset_bad");
        let not_wasm = dir.join("evil.wasm");
        std::fs::write(&not_wasm, b"not wasm").unwrap();
        let error = load_update_asset(&not_wasm, "demo", None).expect_err("must reject");
        assert!(error.contains("not a WebAssembly module"), "{error}");

        let txt = dir.join("evil.txt");
        std::fs::write(&txt, b"\0asm").unwrap();
        let error = load_update_asset(&txt, "demo", None).expect_err("must reject");
        assert!(error.contains(".wasm"), "{error}");

        let missing = dir.join("missing.wasm");
        assert!(load_update_asset(&missing, "demo", None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backups_keep_the_three_most_recent_versions_and_rollback_snapshots_verify() {
        let dir = test_dir("versions");
        let mut made = Vec::new();
        for number in 1..=5u8 {
            let payload = tagged_wasm(&format!("version-{number}"));
            let record = save_version_backup(
                &dir,
                "demo",
                &format!("1.0.{number}"),
                &files(&payload, None),
            )
            .unwrap();
            made.push(record);
        }
        let index = read_version_index(&dir, "demo").unwrap();
        assert_eq!(index.versions.len(), MAX_RETAINED_VERSIONS);
        let versions = index
            .versions
            .iter()
            .map(|record| record.version.as_str())
            .collect::<Vec<_>>();
        assert_eq!(versions, vec!["1.0.3", "1.0.4", "1.0.5"]);
        for pruned in &made[..2] {
            assert!(
                !snapshot_dir(&dir, "demo", &pruned.snapshot).exists(),
                "oldest backup {} must be pruned",
                pruned.snapshot
            );
        }
        let newest = index.versions.last().unwrap().clone();
        let restored = read_version_snapshot(&dir, "demo", &newest).unwrap();
        assert_eq!(restored.wasm, tagged_wasm("version-5"));

        // Corruption is detected through the recorded SHA256.
        std::fs::write(
            snapshot_dir(&dir, "demo", &newest.snapshot).join(SNAPSHOT_WASM_FILE),
            b"\0asm corrupted",
        )
        .unwrap();
        let error = read_version_snapshot(&dir, "demo", &newest).expect_err("corruption");
        assert!(error.contains("corrupted"), "{error}");

        // Removing a record also removes its snapshot.
        remove_version_backup(&dir, "demo", &newest).unwrap();
        assert!(!snapshot_dir(&dir, "demo", &newest.snapshot).exists());
        assert_eq!(read_version_index(&dir, "demo").unwrap().versions.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_stage_roundtrip_and_clear_keep_active_files_untouched() {
        let dir = test_dir("pending");
        let active = dir.join("demo.wasm");
        let active_bytes = tagged_wasm("active");
        std::fs::write(&active, &active_bytes).unwrap();
        let staged = files(
            &tagged_wasm("staged"),
            Some(manifest_json("demo", "2.0.0", &["admin"])),
        );
        let pending = PendingUpdate {
            stable_id: "demo".to_string(),
            name: "demo".to_string(),
            old_version: "1.0.0".to_string(),
            new_version: "2.0.0".to_string(),
            sensitive_added: vec!["admin".to_string()],
            added: vec!["admin".to_string()],
            removed: Vec::new(),
            old_capabilities: vec!["send".to_string()],
            new_capabilities: vec!["admin".to_string()],
            sha256: sha256_hex(&staged.wasm),
            created_at_ms: unix_time_ms(),
        };
        stage_pending_update(&dir, &pending, &staged).unwrap();
        assert_eq!(
            std::fs::read(&active).unwrap(),
            active_bytes,
            "staging must not touch the active plugin"
        );
        let loaded = read_pending_update(&dir, "demo").unwrap().unwrap();
        assert_eq!(loaded, pending);
        assert_eq!(list_pending_updates(&dir), vec![pending.clone()]);
        let staged_files = read_pending_files(&dir, &pending).unwrap();
        assert_eq!(staged_files.wasm, staged.wasm);

        // Tampered staged bytes are rejected before activation.
        std::fs::write(
            pending_stage_dir(&dir, "demo").join(SNAPSHOT_WASM_FILE),
            b"\0asm tampered",
        )
        .unwrap();
        let error = read_pending_files(&dir, &pending).expect_err("tampering");
        assert!(error.contains("changed after staging"), "{error}");

        // Clearing removes state and staging but keeps the active file.
        let cleared = clear_pending_update(&dir, "demo").unwrap().unwrap();
        assert_eq!(cleared.stable_id, "demo");
        assert!(read_pending_update(&dir, "demo").unwrap().is_none());
        assert!(!pending_stage_dir(&dir, "demo").exists());
        assert_eq!(std::fs::read(&active).unwrap(), active_bytes);
        assert!(
            clear_pending_update(&dir, "demo").unwrap().is_none(),
            "clearing an absent pending update is idempotent"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_read_prefers_embedded_manifest_over_staged_files() {
        let dir = test_dir("pending_embedded");
        let embedded = manifest_json("demo", "2.0.0", &["state.read"]);
        let staged = PluginFiles {
            wasm: wasm_with_embedded_manifest(&embedded),
            manifest: Some(manifest_json("demo", "9.0.0", &["admin"]).into_bytes()),
            capabilities: Some(br#"["http"]"#.to_vec()),
        };
        let pending = PendingUpdate {
            stable_id: "demo".to_string(),
            name: "demo".to_string(),
            old_version: "1.0.0".to_string(),
            new_version: "2.0.0".to_string(),
            sensitive_added: Vec::new(),
            added: Vec::new(),
            removed: Vec::new(),
            old_capabilities: Vec::new(),
            new_capabilities: vec!["state.read".to_string()],
            sha256: sha256_hex(&staged.wasm),
            created_at_ms: unix_time_ms(),
        };
        stage_pending_update(&dir, &pending, &staged).unwrap();
        let loaded = read_pending_files(&dir, &pending).unwrap();
        assert_eq!(loaded.wasm, staged.wasm);
        assert_eq!(loaded.manifest, staged.manifest);
        assert_eq!(loaded.capabilities, staged.capabilities);

        // The declared set is still enforced against the pending state.
        let mut wrong = pending.clone();
        wrong.new_capabilities = vec!["admin".to_string()];
        let error = read_pending_files(&dir, &wrong).expect_err("capability mismatch");
        assert!(error.contains("declares capabilities"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_read_rejects_malformed_embedded_manifest() {
        let dir = test_dir("snapshot_embedded_bad");
        let wasm = wasm_with_custom_section("pmp-manifest", b"{");
        let record = save_version_backup(&dir, "demo", "1.0.0", &files(&wasm, None)).unwrap();
        let error = read_version_snapshot(&dir, "demo", &record).expect_err("malformed embedded");
        assert!(error.contains("embedded manifest"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn backups_and_pending_state_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_dir("perms");
        let record = save_version_backup(
            &dir,
            "demo",
            "1.0.0",
            &files(b"\0asm", Some(manifest_json("demo", "1.0.0", &["send"]))),
        )
        .unwrap();
        let saved = snapshot_dir(&dir, "demo", &record.snapshot);
        assert_eq!(
            std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(saved.join(SNAPSHOT_WASM_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(saved.join(SNAPSHOT_MANIFEST_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(versions_root(&dir, "demo").join(VERSION_INDEX_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_files_roundtrip_removes_stale_manifests_and_sidecars() {
        let dir = test_dir("active");
        let first = PluginFiles {
            wasm: b"\0asm one".to_vec(),
            manifest: Some(manifest_json("demo", "1.0.0", &["send"]).into_bytes()),
            capabilities: None,
        };
        write_active_files(&dir, "demo", &first).unwrap();
        assert_eq!(read_active_files(&dir, "demo").unwrap(), first);
        assert!(active_manifest_path(&dir, "demo").exists());

        let second = PluginFiles {
            wasm: b"\0asm two".to_vec(),
            manifest: None,
            capabilities: Some(b"[\"send\"]".to_vec()),
        };
        write_active_files(&dir, "demo", &second).unwrap();
        assert_eq!(read_active_files(&dir, "demo").unwrap(), second);
        assert!(
            !active_manifest_path(&dir, "demo").exists(),
            "a stale manifest must not survive a legacy update"
        );
        assert!(active_capabilities_path(&dir, "demo").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
