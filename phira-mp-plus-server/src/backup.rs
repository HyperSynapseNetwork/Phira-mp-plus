//! Backup and restore utilities for `pmp-admin`.
//!
//! A backup is an explicit, self-verifying bundle:
//!
//! - `server_config.yml` (the file passed with `--config`) — required
//! - `data/persistence-worker.wal.jsonl` — absent defaults are recorded
//! - `data/persistence-dead-letter.jsonl` — absent defaults are recorded
//! - `data/extensions.json` — absent defaults are recorded
//! - `plugins/` (recursive) — an absent default directory is treated as empty
//! - `postgres.dump` (logical `pg_dump --format=custom --no-owner`) — required
//! - `BACKUP.json` metadata (including absent artifact records)
//! - `MANIFEST.sha256` covering every file that was copied
//!
//! Explicitly configured file/directory paths must exist; only the built-in
//! default layout (or the standard files inside an explicitly selected
//! `--data-dir`) may be empty on a fresh installation. An existing data
//! directory missing WAL or DLQ requires `--allow-empty` and is then recorded
//! as `absent` in `BACKUP.json`.
//!
//! Restore verifies the manifest first, runs `pg_restore --clean --if-exists`,
//! then copies the config/WAL/DLQ/extensions/plugins files. Existing target
//! files are refused unless the caller explicitly allows an overwrite.
//!
//! This module is NOT part of the server runtime. It is only used by the
//! standalone `pmp-admin` binary (`src/bin/pmp-admin.rs`).

use serde_yaml::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MANIFEST_FILE: &str = "MANIFEST.sha256";
pub const METADATA_FILE: &str = "BACKUP.json";
pub const POSTGRES_DUMP_FILE: &str = "postgres.dump";
pub const CONFIG_FILE: &str = "server_config.yml";
pub const DATA_SUBDIR: &str = "data";
pub const PLUGINS_SUBDIR: &str = "plugins";
pub const WAL_FILE_NAME: &str = "persistence-worker.wal.jsonl";
pub const DEAD_LETTER_FILE_NAME: &str = "persistence-dead-letter.jsonl";
pub const EXTENSIONS_FILE_NAME: &str = "extensions.json";
pub const DEFAULT_WAL_PATH: &str = "data/persistence-worker.wal.jsonl";
pub const DEFAULT_DEAD_LETTER_PATH: &str = "data/persistence-dead-letter.jsonl";
pub const DEFAULT_EXTENSIONS_PATH: &str = "data/extensions.json";
pub const DEFAULT_PLUGINS_DIR: &str = "plugins";

/// Result of a backup verification.
#[derive(Debug)]
pub struct VerifyReport {
    /// Number of files listed in (and verified against) the manifest.
    pub file_count: usize,
    pub total_size: u64,
    pub manifest_entries: usize,
}

/// Result of a successful backup creation.
#[derive(Debug)]
pub struct BackupReport {
    pub backup_dir: PathBuf,
    pub file_count: usize,
    pub total_size: u64,
}

/// One backup input path plus whether a missing default-layout artifact is
/// acceptable. Explicitly configured paths set `allow_absent = false`.
#[derive(Debug, Clone)]
pub struct ArtifactPath {
    pub path: PathBuf,
    pub allow_absent: bool,
}

impl ArtifactPath {
    /// A path explicitly configured by the operator: missing is an error.
    pub fn required(path: PathBuf) -> Self {
        Self {
            path,
            allow_absent: false,
        }
    }

    /// A path from the built-in installation layout: missing is recorded as
    /// absent instead of failing the backup.
    pub fn default_layout(path: PathBuf) -> Self {
        Self {
            path,
            allow_absent: true,
        }
    }
}

/// Fully resolved backup inputs. The CLI turns flags and config values into
/// this structure; tests can construct it directly.
#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub config_path: PathBuf,
    pub wal: ArtifactPath,
    pub dead_letter: ArtifactPath,
    pub extensions: ArtifactPath,
    pub plugins: ArtifactPath,
    pub output_dir: PathBuf,
    pub database_url: String,
    /// Explicit opt-in for an existing data directory that is missing the WAL
    /// or dead-letter journal. Fresh installations are detected automatically.
    pub allow_empty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactStatus {
    Included,
    Absent,
    Empty,
}

impl ArtifactStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Included => "included",
            Self::Absent => "absent",
            Self::Empty => "empty",
        }
    }
}

struct ArtifactStatuses {
    wal: ArtifactStatus,
    dead_letter: ArtifactStatus,
    extensions: ArtifactStatus,
    plugins: ArtifactStatus,
    plugins_files: usize,
}

/// Configuration values `pmp-admin` needs from `server_config.yml`.
///
/// Only intentional path/database overrides are returned; everything else is
/// resolved to the server defaults by the caller so a backup of a default
/// installation needs no extra flags.
#[derive(Debug, Default, Clone)]
pub struct ConfigPaths {
    pub database_url: Option<String>,
    pub wal_path: Option<String>,
    pub dead_letter_path: Option<String>,
    pub extensions_path: Option<String>,
    pub plugins_dir: Option<String>,
}

/// Read the backup-relevant subset of the server configuration.
pub fn read_config_file(path: &Path) -> Result<ConfigPaths, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("cannot read config '{}': {e}", path.display()))?;
    let value: Value = serde_yaml::from_str(&content)
        .map_err(|e| format!("cannot parse config '{}': {e}", path.display()))?;
    let root = value
        .as_mapping()
        .ok_or_else(|| format!("config '{}' must be a YAML mapping", path.display()))?;
    let runtime = root
        .get(Value::String("runtime".to_string()))
        .and_then(Value::as_mapping);

    Ok(ConfigPaths {
        database_url: yaml_string(root, "database_url"),
        wal_path: runtime.and_then(|m| yaml_string(m, "persistence_wal_path")),
        dead_letter_path: runtime.and_then(|m| yaml_string(m, "persistence_dead_letter_path")),
        extensions_path: yaml_string(root, "extensions_file"),
        plugins_dir: yaml_string(root, "plugins_dir"),
    })
}

fn yaml_string(map: &serde_yaml::Mapping, key: &str) -> Option<String> {
    map.get(Value::String(key.to_string()))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Create a complete backup in a new timestamped directory.
///
/// The backup directory is removed again if any step fails, so a path that
/// exists always represents a complete bundle.
pub fn create_backup(options: &BackupOptions) -> Result<BackupReport, String> {
    validate_backup_inputs(options)?;

    fs::create_dir_all(&options.output_dir).map_err(|e| {
        format!(
            "cannot create backup output directory '{}': {e}",
            options.output_dir.display()
        )
    })?;

    let backup_dir = allocate_backup_dir(&options.output_dir)?;
    match create_backup_inner(options, &backup_dir) {
        Ok(report) => Ok(report),
        Err(e) => {
            let _ = fs::remove_dir_all(&backup_dir);
            Err(e)
        }
    }
}

fn validate_backup_inputs(options: &BackupOptions) -> Result<(), String> {
    require_regular_file(&options.config_path, "config file")?;
    let wal_present = file_present(&options.wal, "persistence WAL")?;
    let dead_letter_present =
        file_present(&options.dead_letter, "persistence dead-letter journal")?;
    file_present(&options.extensions, "extensions data")?;
    directory_present(&options.plugins, "plugins directory")?;
    if options.database_url.trim().is_empty() {
        return Err("database URL is required for the PostgreSQL dump".to_string());
    }

    // OPS-11-05: a fresh installation may legitimately have no WAL/DLQ yet,
    // but a data directory that already contains files must not silently
    // produce an incomplete backup. `--allow-empty` is the explicit opt-in.
    let non_empty_parent = if !options.allow_empty && (!wal_present || !dead_letter_present) {
        first_non_empty_parent(&options.wal.path, &options.dead_letter.path)?
    } else {
        None
    };
    if let Some(dir) = non_empty_parent {
        return Err(format!(
            "data directory '{}' is not empty but required persistence artifact(s) \
             are missing (wal present: {wal_present}, dead-letter present: \
             {dead_letter_present}); pass --allow-empty to record the missing \
             artifact(s) as absent",
            dir.display()
        ));
    }
    Ok(())
}

/// Return the first existing, non-empty parent directory of the WAL or
/// dead-letter paths. Used to distinguish a fresh installation from an
/// existing data directory with missing persistence files.
fn first_non_empty_parent<'a>(
    wal: &'a Path,
    dead_letter: &'a Path,
) -> Result<Option<&'a Path>, String> {
    let mut seen = Vec::new();
    for path in [wal, dead_letter] {
        let Some(parent) = path.parent() else {
            continue;
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if seen.contains(&parent) {
            continue;
        }
        seen.push(parent);
        if directory_has_entries(parent)? {
            return Ok(Some(parent));
        }
    }
    Ok(None)
}

fn directory_has_entries(path: &Path) -> Result<bool, String> {
    match fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            Some(entry) => {
                entry.map_err(|e| {
                    format!(
                        "cannot read data directory '{}' while checking backup completeness: {e}",
                        path.display()
                    )
                })?;
                Ok(true)
            }
            None => Ok(false),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "cannot read data directory '{}' while checking backup completeness: {e}",
            path.display()
        )),
    }
}

fn require_regular_file(path: &Path, role: &str) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|e| {
        format!(
            "required {role} '{}' is missing or unreadable: {e}",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "required {role} '{}' is not a regular file",
            path.display()
        ));
    }
    Ok(())
}

/// Return whether a file artifact exists. Missing default-layout artifacts are
/// allowed and reported as `false`; explicitly configured paths fail closed.
fn file_present(artifact: &ArtifactPath, role: &str) -> Result<bool, String> {
    match fs::metadata(&artifact.path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(format!(
            "{role} '{}' is not a regular file",
            artifact.path.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && artifact.allow_absent => Ok(false),
        Err(e) => Err(format!(
            "required {role} '{}' is missing or unreadable: {e}",
            artifact.path.display()
        )),
    }
}

/// Return whether a directory artifact exists. An absent default-layout
/// plugins directory is treated as empty.
fn directory_present(artifact: &ArtifactPath, role: &str) -> Result<bool, String> {
    match fs::metadata(&artifact.path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "{role} '{}' is not a directory",
            artifact.path.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && artifact.allow_absent => Ok(false),
        Err(e) => Err(format!(
            "required {role} '{}' is missing or unreadable: {e}",
            artifact.path.display()
        )),
    }
}

fn allocate_backup_dir(output_dir: &Path) -> Result<PathBuf, String> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for attempt in 0..1000u32 {
        let name = if attempt == 0 {
            format!("pmp-backup-{timestamp}")
        } else {
            format!("pmp-backup-{timestamp}-{attempt}")
        };
        let candidate = output_dir.join(name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create backup directory '{}': {e}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "cannot allocate a unique backup directory in '{}'",
        output_dir.display()
    ))
}

fn create_backup_inner(options: &BackupOptions, backup_dir: &Path) -> Result<BackupReport, String> {
    let mut entries: Vec<String> = Vec::new();

    // Required files are copied under stable names so restore tooling does not
    // need to understand the source layout.
    copy_required_file(
        &options.config_path,
        &backup_dir.join(CONFIG_FILE),
        "config file",
    )?;
    entries.push(CONFIG_FILE.to_string());

    let wal_relative = format!("{DATA_SUBDIR}/{WAL_FILE_NAME}");
    let wal_status =
        copy_file_artifact(&options.wal, "persistence WAL", &wal_relative, backup_dir)?;
    if wal_status == ArtifactStatus::Included {
        entries.push(wal_relative);
    }

    let dead_letter_relative = format!("{DATA_SUBDIR}/{DEAD_LETTER_FILE_NAME}");
    let dead_letter_status = copy_file_artifact(
        &options.dead_letter,
        "persistence dead-letter journal",
        &dead_letter_relative,
        backup_dir,
    )?;
    if dead_letter_status == ArtifactStatus::Included {
        entries.push(dead_letter_relative);
    }

    let extensions_relative = format!("{DATA_SUBDIR}/{EXTENSIONS_FILE_NAME}");
    let extensions_status = copy_file_artifact(
        &options.extensions,
        "extensions data",
        &extensions_relative,
        backup_dir,
    )?;
    if extensions_status == ArtifactStatus::Included {
        entries.push(extensions_relative);
    }

    // Create the plugins destination first: an empty plugins directory is part
    // of the bundle, and copy_plugins_dir writes files directly below it.
    fs::create_dir_all(backup_dir.join(PLUGINS_SUBDIR)).map_err(|e| {
        format!(
            "cannot create backup directory '{}': {e}",
            backup_dir.join(PLUGINS_SUBDIR).display()
        )
    })?;
    let (plugins_status, plugins_files) = copy_plugins_artifact(&options.plugins, backup_dir)?;
    let plugins_file_count = plugins_files.len();
    entries.extend(plugins_files);

    let dump_path = backup_dir.join(POSTGRES_DUMP_FILE);
    run_pg_dump(&options.database_url, &dump_path)?;
    entries.push(POSTGRES_DUMP_FILE.to_string());

    let statuses = ArtifactStatuses {
        wal: wal_status,
        dead_letter: dead_letter_status,
        extensions: extensions_status,
        plugins: plugins_status,
        plugins_files: plugins_file_count,
    };
    write_metadata(backup_dir, options, &statuses)?;
    entries.push(METADATA_FILE.to_string());

    let (file_count, total_size) = write_manifest(backup_dir, &entries)?;
    Ok(BackupReport {
        backup_dir: backup_dir.to_path_buf(),
        file_count,
        total_size,
    })
}

fn copy_file_artifact(
    artifact: &ArtifactPath,
    role: &str,
    destination_relative: &str,
    backup_dir: &Path,
) -> Result<ArtifactStatus, String> {
    if !file_present(artifact, role)? {
        return Ok(ArtifactStatus::Absent);
    }
    copy_required_file(&artifact.path, &backup_dir.join(destination_relative), role)?;
    Ok(ArtifactStatus::Included)
}

fn copy_plugins_artifact(
    artifact: &ArtifactPath,
    backup_dir: &Path,
) -> Result<(ArtifactStatus, Vec<String>), String> {
    if !directory_present(artifact, "plugins directory")? {
        return Ok((ArtifactStatus::Absent, Vec::new()));
    }
    let files = copy_plugins_dir(&artifact.path, backup_dir)?;
    let status = if files.is_empty() {
        ArtifactStatus::Empty
    } else {
        ArtifactStatus::Included
    };
    Ok((status, files))
}

fn copy_required_file(source: &Path, destination: &Path, role: &str) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create backup directory '{}': {e}", parent.display()))?;
    }
    fs::copy(source, destination).map_err(|e| {
        format!(
            "cannot copy required {role} '{}' to '{}': {e}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn copy_plugins_dir(plugins_dir: &Path, backup_dir: &Path) -> Result<Vec<String>, String> {
    let mut entries = Vec::new();
    let mut pending = vec![(plugins_dir.to_path_buf(), PLUGINS_SUBDIR.to_string())];
    while let Some((directory, relative_prefix)) = pending.pop() {
        let mut children = fs::read_dir(&directory)
            .map_err(|e| {
                format!(
                    "cannot read plugins directory '{}': {e}",
                    directory.display()
                )
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                format!(
                    "cannot read plugins directory '{}': {e}",
                    directory.display()
                )
            })?;
        children.sort_by_key(std::fs::DirEntry::file_name);
        for entry in children {
            let source = entry.path();
            let relative = format!("{relative_prefix}/{}", entry.file_name().to_string_lossy());
            let file_type = entry
                .file_type()
                .map_err(|e| format!("cannot stat plugin '{}': {e}", source.display()))?;
            if file_type.is_dir() {
                fs::create_dir_all(backup_dir.join(&relative)).map_err(|e| {
                    format!(
                        "cannot create backup directory '{}': {e}",
                        backup_dir.join(&relative).display()
                    )
                })?;
                pending.push((source, relative));
            } else if file_type.is_file() {
                let destination = backup_dir.join(&relative);
                fs::copy(&source, &destination).map_err(|e| {
                    format!(
                        "cannot copy plugin '{}' to '{}': {e}",
                        source.display(),
                        destination.display()
                    )
                })?;
                entries.push(relative);
            } else {
                return Err(format!(
                    "unsupported file type in plugins directory: '{}' (only regular files and directories are backed up)",
                    source.display()
                ));
            }
        }
    }
    Ok(entries)
}

fn run_pg_dump(database_url: &str, destination: &Path) -> Result<(), String> {
    let output = Command::new("pg_dump")
        .arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-password")
        .arg("--file")
        .arg(destination)
        // Keep the DSN out of argv: local users can read process command
        // lines, while the environment is only visible to the same user.
        .env("PGDATABASE", database_url)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "pg_dump not found in PATH; install the PostgreSQL client tools to back up the database"
                    .to_string()
            } else {
                format!("cannot run pg_dump: {e}")
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        return Err(format!(
            "pg_dump failed with {}{detail}",
            describe_exit_status(&output.status)
        ));
    }

    let metadata = fs::metadata(destination).map_err(|e| {
        format!(
            "pg_dump reported success but '{}' is missing: {e}",
            destination.display()
        )
    })?;
    if metadata.len() == 0 {
        return Err(format!(
            "pg_dump reported success but '{}' is empty",
            destination.display()
        ));
    }
    Ok(())
}

fn describe_exit_status(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "termination by signal".to_string(),
    }
}

fn write_metadata(
    backup_dir: &Path,
    options: &BackupOptions,
    statuses: &ArtifactStatuses,
) -> Result<(), String> {
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Never persist the database URL (it can contain a password).
    let artifacts = serde_json::json!({
        "config": {
            "source": options.config_path.display().to_string(),
            "status": ArtifactStatus::Included.as_str(),
        },
        "wal": {
            "source": options.wal.path.display().to_string(),
            "status": statuses.wal.as_str(),
        },
        "dead_letter": {
            "source": options.dead_letter.path.display().to_string(),
            "status": statuses.dead_letter.as_str(),
        },
        "extensions": {
            "source": options.extensions.path.display().to_string(),
            "status": statuses.extensions.as_str(),
        },
        "plugins": {
            "source": options.plugins.path.display().to_string(),
            "status": statuses.plugins.as_str(),
            "files": statuses.plugins_files,
        },
        "postgres_dump": {
            "path": POSTGRES_DUMP_FILE,
            "status": ArtifactStatus::Included.as_str(),
        },
    });
    let metadata = serde_json::json!({
        "format_version": 1,
        "tool": "pmp-admin",
        "created_at_unix": created_at,
        "config_source": options.config_path.display().to_string(),
        "wal_source": options.wal.path.display().to_string(),
        "dead_letter_source": options.dead_letter.path.display().to_string(),
        "extensions_source": options.extensions.path.display().to_string(),
        "plugins_source": options.plugins.path.display().to_string(),
        "postgres_dump": POSTGRES_DUMP_FILE,
        "manifest": MANIFEST_FILE,
        "artifacts": artifacts,
    });
    let metadata_path = backup_dir.join(METADATA_FILE);
    let mut file = File::create(&metadata_path)
        .map_err(|e| format!("cannot create '{}': {e}", metadata_path.display()))?;
    serde_json::to_writer_pretty(&mut file, &metadata)
        .map_err(|e| format!("cannot write '{}': {e}", metadata_path.display()))?;
    writeln!(file).map_err(|e| format!("cannot write '{}': {e}", metadata_path.display()))?;
    Ok(())
}

fn write_manifest(backup_dir: &Path, entries: &[String]) -> Result<(usize, u64), String> {
    let mut sorted = entries.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.len() != entries.len() {
        return Err("internal error: duplicate backup manifest entries".to_string());
    }

    let manifest_path = backup_dir.join(MANIFEST_FILE);
    let mut manifest = File::create(&manifest_path)
        .map_err(|e| format!("cannot create '{}': {e}", manifest_path.display()))?;
    let mut total_size = 0u64;
    for relative in &sorted {
        validate_relative_path(relative)?;
        let full_path = backup_dir.join(relative);
        let (hash, size) = sha256_file(&full_path)?;
        writeln!(manifest, "{hash}  {relative}")
            .map_err(|e| format!("cannot write '{}': {e}", manifest_path.display()))?;
        total_size += size;
    }
    Ok((sorted.len(), total_size))
}

/// Verify a backup by checking every manifest entry, the exact file set on
/// disk, and the presence of a non-empty PostgreSQL dump.
pub fn verify_backup(path: &str) -> Result<VerifyReport, String> {
    let backup_dir = Path::new(path);
    if !backup_dir.is_dir() {
        return Err(format!("backup directory not found: {path}"));
    }

    let entries = read_manifest(backup_dir)?;
    let mut total_size = 0u64;
    for (relative, expected_hash) in &entries {
        let full_path = backup_dir.join(relative);
        let metadata = fs::metadata(&full_path)
            .map_err(|e| format!("missing file in backup: {relative} ({e})"))?;
        if !metadata.is_file() {
            return Err(format!("manifest entry is not a regular file: {relative}"));
        }
        let (actual_hash, size) = sha256_file(&full_path)?;
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            return Err(format!(
                "checksum mismatch for {relative}: expected {expected_hash}, got {actual_hash}"
            ));
        }
        total_size += size;
    }

    let listed: std::collections::HashSet<&str> = entries
        .iter()
        .map(|(relative, _)| relative.as_str())
        .collect();

    // The manifest is authoritative: a file inside the bundle that is not
    // listed must not silently pass verification.
    let mut unlisted = Vec::new();
    collect_files(backup_dir, backup_dir, &mut unlisted)?;
    for relative in &unlisted {
        if relative.as_str() != MANIFEST_FILE && !listed.contains(relative.as_str()) {
            return Err(format!(
                "file in backup is not covered by the manifest: {relative}"
            ));
        }
    }

    if !listed.contains(POSTGRES_DUMP_FILE) {
        return Err(format!("manifest does not list {POSTGRES_DUMP_FILE}"));
    }
    let dump_path = backup_dir.join(POSTGRES_DUMP_FILE);
    let dump_metadata = fs::metadata(&dump_path)
        .map_err(|e| format!("missing PostgreSQL dump '{POSTGRES_DUMP_FILE}': {e}"))?;
    if dump_metadata.len() == 0 {
        return Err(format!("PostgreSQL dump '{POSTGRES_DUMP_FILE}' is empty"));
    }

    let file_count = entries.len();
    Ok(VerifyReport {
        file_count,
        total_size,
        manifest_entries: file_count,
    })
}

fn read_manifest(backup_dir: &Path) -> Result<Vec<(String, String)>, String> {
    let manifest_path = backup_dir.join(MANIFEST_FILE);
    let manifest = File::open(&manifest_path).map_err(|e| {
        format!(
            "cannot open '{}': {e} (is '{}' a backup directory?)",
            manifest_path.display(),
            backup_dir.display()
        )
    })?;
    let reader = BufReader::new(manifest);
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for (index, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| format!("cannot read '{}': {e}", manifest_path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        let Some((expected_hash, relative)) = line.split_once("  ") else {
            return Err(format!("malformed manifest line {}: {line}", index + 1));
        };
        let expected_hash = expected_hash.trim();
        let relative = relative.trim();
        if expected_hash.len() != 64 || !expected_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(format!(
                "malformed SHA-256 checksum on manifest line {}",
                index + 1
            ));
        }
        validate_relative_path(relative)?;
        if !seen.insert(relative.to_string()) {
            return Err(format!("duplicate manifest entry: {relative}"));
        }
        entries.push((relative.to_string(), expected_hash.to_ascii_lowercase()));
    }

    if entries.is_empty() {
        return Err("manifest is empty".to_string());
    }
    Ok(entries)
}

fn validate_relative_path(relative: &str) -> Result<(), String> {
    if relative.is_empty() || relative.contains('\\') {
        return Err(format!("invalid manifest path: {relative}"));
    }
    let path = Path::new(relative);
    let mut saw_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => saw_normal = true,
            _ => return Err(format!("invalid manifest path: {relative}")),
        }
    }
    if !saw_normal {
        return Err(format!("invalid manifest path: {relative}"));
    }
    Ok(())
}

/// Recursively collect regular files below `dir`, relative to `base`.
fn collect_files(dir: &Path, base: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let mut children = fs::read_dir(dir)
        .map_err(|e| format!("cannot read backup directory '{}': {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot read backup directory '{}': {e}", dir.display()))?;
    children.sort_by_key(std::fs::DirEntry::file_name);
    for entry in children {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("cannot stat '{}': {e}", path.display()))?;
        if file_type.is_dir() {
            collect_files(&path, base, out)?;
        } else if file_type.is_file() {
            let relative = path.strip_prefix(base).map_err(|e| {
                format!(
                    "cannot make '{}' relative to '{}': {e}",
                    path.display(),
                    base.display()
                )
            })?;
            out.push(manifest_path(relative)?);
        } else {
            return Err(format!(
                "unsupported file type in backup: '{}'",
                path.display()
            ));
        }
    }
    Ok(())
}

fn manifest_path(relative: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().ok_or_else(|| {
                    format!("backup path is not valid UTF-8: {}", relative.display())
                })?;
                if part.contains('\\') {
                    return Err(format!(
                        "backup path contains a backslash and is not portable: {}",
                        relative.display()
                    ));
                }
                parts.push(part);
            }
            _ => {
                return Err(format!(
                    "backup path is not relative: {}",
                    relative.display()
                ));
            }
        }
    }
    Ok(parts.join("/"))
}

fn sha256_file(path: &Path) -> Result<(String, u64), String> {
    let mut file = File::open(path)
        .map_err(|e| format!("cannot read '{}' for checksum: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("cannot read '{}' for checksum: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((hex, size))
}

/// Target locations used by `restore --dry-run`.
#[derive(Debug, Clone)]
pub struct RestoreTargets {
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub plugins_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreAction {
    Create,
    Overwrite,
    Manual,
    Metadata,
}

#[derive(Debug)]
pub struct RestoreEntry {
    pub source: String,
    pub target: Option<PathBuf>,
    pub action: RestoreAction,
}

#[derive(Debug)]
pub struct RestorePlan {
    pub backup_dir: PathBuf,
    pub report: VerifyReport,
    pub entries: Vec<RestoreEntry>,
    pub conflicts: Vec<PathBuf>,
}

/// Build a restore plan without writing anything.
///
/// The backup is fully verified first. Configuration data and plugins map to
/// the supplied targets; the PostgreSQL dump and the metadata file are
/// reported as manual/informational because restoring them needs an operator
/// decision (`pg_restore` target database) or is not file restoration at all.
pub fn plan_restore(path: &str, targets: &RestoreTargets) -> Result<RestorePlan, String> {
    let report = verify_backup(path)?;
    let backup_dir = Path::new(path).to_path_buf();
    let manifest = read_manifest(&backup_dir)?;
    let mut entries = Vec::with_capacity(manifest.len());
    let mut conflicts = Vec::new();

    for (relative, _hash) in manifest {
        let (target, action) = if relative == CONFIG_FILE {
            let target = targets.config_path.clone();
            let action = target_action(&target);
            (Some(target), action)
        } else if relative == POSTGRES_DUMP_FILE {
            (None, RestoreAction::Manual)
        } else if relative == METADATA_FILE {
            (None, RestoreAction::Metadata)
        } else if let Some(rest) = relative.strip_prefix("data/") {
            let target = targets.data_dir.join(rest);
            let action = target_action(&target);
            (Some(target), action)
        } else if let Some(rest) = relative.strip_prefix("plugins/") {
            let target = targets.plugins_dir.join(rest);
            let action = target_action(&target);
            (Some(target), action)
        } else {
            return Err(format!(
                "unknown backup entry cannot be restored: {relative}"
            ));
        };

        if action == RestoreAction::Overwrite {
            conflicts.extend(target.iter().cloned());
        }
        entries.push(RestoreEntry {
            source: relative,
            target,
            action,
        });
    }

    Ok(RestorePlan {
        backup_dir,
        report,
        entries,
        conflicts,
    })
}

fn target_action(target: &Path) -> RestoreAction {
    if target.exists() {
        RestoreAction::Overwrite
    } else {
        RestoreAction::Create
    }
}

/// Options for a real (non-dry-run) restore.
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub targets: RestoreTargets,
    pub database_url: String,
    /// Explicit opt-in to replace existing target files. Callers must back up
    /// the current state first; the default is to refuse an overwrite.
    pub overwrite: bool,
}

#[derive(Debug)]
pub struct RestoreReport {
    pub files_restored: usize,
    pub database_restored: bool,
}

const MANUAL_ROLLBACK_HINT: &str = "restore the pre-restore backup's postgres.dump with \
     `pg_restore --clean --if-exists --no-owner -d <database> <backup>/postgres.dump`, \
     or restore an older complete bundle with `pmp-admin backup restore <dir> --yes --overwrite`";

/// Restore a verified backup bundle.
///
/// The PostgreSQL dump is restored first (`pg_restore --clean --if-exists`);
/// only after it succeeds are the config/WAL/DLQ/extensions/plugins files
/// copied. A failure before file restoration leaves the file tree untouched so
/// the operator can retry or roll back the database.
pub fn restore_backup(path: &str, options: &RestoreOptions) -> Result<RestoreReport, String> {
    if options.database_url.trim().is_empty() {
        return Err("database URL is required for pg_restore".to_string());
    }
    let plan = plan_restore(path, &options.targets)?;
    if !options.overwrite && !plan.conflicts.is_empty() {
        let mut message = String::from(
            "refusing to overwrite existing files; create a backup of the current state \
             (`pmp-admin backup create ...`) and re-run with --overwrite. Existing targets:\n",
        );
        for conflict in &plan.conflicts {
            message.push_str(&format!("  - {}\n", conflict.display()));
        }
        return Err(message);
    }

    run_pg_restore(
        &options.database_url,
        &plan.backup_dir.join(POSTGRES_DUMP_FILE),
    )?;

    let mut files_restored = 0usize;
    for entry in &plan.entries {
        let Some(target) = &entry.target else {
            continue;
        };
        let source = plan.backup_dir.join(&entry.source);
        replace_with_file(&source, target).map_err(|e| {
            format!(
                "{e}; the database restore already completed and {files_restored} file(s) \
                 were restored. Fix the target path and re-run, or recover manually from '{}'. \
                 {MANUAL_ROLLBACK_HINT}",
                plan.backup_dir.display()
            )
        })?;
        files_restored += 1;
    }

    Ok(RestoreReport {
        files_restored,
        database_restored: true,
    })
}

fn run_pg_restore(database_url: &str, dump_path: &Path) -> Result<(), String> {
    let output = Command::new("pg_restore")
        .arg("--clean")
        .arg("--if-exists")
        .arg("--no-owner")
        .arg("--no-password")
        .arg(dump_path)
        // Keep the DSN out of argv, matching backup create.
        .env("PGDATABASE", database_url)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "pg_restore not found in PATH; install the PostgreSQL client tools. \
                     Nothing was restored. {MANUAL_ROLLBACK_HINT}"
                )
            } else {
                format!("cannot run pg_restore: {e}. Nothing was restored. {MANUAL_ROLLBACK_HINT}")
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        return Err(format!(
            "pg_restore failed with {}{detail}; the database may be partially modified, \
             file restoration was skipped. {MANUAL_ROLLBACK_HINT}",
            describe_exit_status(&output.status)
        ));
    }
    Ok(())
}

fn replace_with_file(source: &Path, target: &Path) -> Result<(), String> {
    let parent = target.parent().ok_or_else(|| {
        format!(
            "restore target '{}' has no parent directory",
            target.display()
        )
    })?;
    fs::create_dir_all(parent).map_err(|e| {
        format!(
            "cannot create restore directory '{}': {e}",
            parent.display()
        )
    })?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "restore target '{}' has no usable file name",
                target.display()
            )
        })?;
    let temp = parent.join(format!(
        ".{file_name}.pmp-restore-{}.tmp",
        std::process::id()
    ));

    if let Err(e) = fs::copy(source, &temp) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot copy '{}' to '{}': {e}",
            source.display(),
            temp.display()
        ));
    }
    #[cfg(windows)]
    if target.exists() {
        if let Err(e) = fs::remove_file(target) {
            let _ = fs::remove_file(&temp);
            return Err(format!("cannot replace '{}': {e}", target.display()));
        }
    }
    if let Err(e) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot move '{}' to '{}': {e}",
            temp.display(),
            target.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let unique = format!(
            "pmp-{name}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_handcrafted_backup(dir: &Path, files: &[(&str, &[u8])]) {
        let mut manifest = String::new();
        for (relative, contents) in files {
            let full = dir.join(relative);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, contents).unwrap();
            let (hash, _) = sha256_file(&full).unwrap();
            manifest.push_str(&format!("{hash}  {relative}\n"));
        }
        fs::write(dir.join(MANIFEST_FILE), manifest).unwrap();
    }

    #[test]
    fn verify_nonexistent_fails() {
        let dir = temp_dir("verify-nonexistent");
        let missing = dir.join("does-not-exist");
        let result = verify_backup(missing.to_str().unwrap());
        assert!(result.is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_counts_each_manifest_entry_exactly() {
        let dir = temp_dir("verify-count");
        write_handcrafted_backup(
            &dir,
            &[
                (CONFIG_FILE, b"port: 12346"),
                ("data/persistence-worker.wal.jsonl", b"wal"),
                (POSTGRES_DUMP_FILE, b"dump"),
            ],
        );

        let report = verify_backup(dir.to_str().unwrap()).unwrap();
        assert_eq!(report.file_count, 3);
        assert_eq!(report.manifest_entries, 3);
        assert_eq!(report.total_size, 11 + 3 + 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_fails_when_manifest_file_is_missing() {
        let dir = temp_dir("verify-missing");
        write_handcrafted_backup(
            &dir,
            &[
                (CONFIG_FILE, b"port: 12346"),
                ("data/persistence-worker.wal.jsonl", b"wal"),
                (POSTGRES_DUMP_FILE, b"dump"),
            ],
        );
        fs::remove_file(dir.join("data/persistence-worker.wal.jsonl")).unwrap();

        let err = verify_backup(dir.to_str().unwrap()).unwrap_err();
        assert!(err.contains("persistence-worker.wal.jsonl"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_fails_when_dump_is_empty() {
        let dir = temp_dir("verify-empty-dump");
        write_handcrafted_backup(
            &dir,
            &[
                (CONFIG_FILE, b"port: 12346"),
                ("data/persistence-worker.wal.jsonl", b"wal"),
                (POSTGRES_DUMP_FILE, b""),
            ],
        );

        let err = verify_backup(dir.to_str().unwrap()).unwrap_err();
        assert!(err.contains("empty"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_rejects_parent_traversal_entries() {
        let dir = temp_dir("verify-traversal");
        let manifest = format!("{}  ../outside\n", "0".repeat(64));
        fs::write(dir.join(MANIFEST_FILE), manifest).unwrap();

        let err = verify_backup(dir.to_str().unwrap()).unwrap_err();
        assert!(err.contains("invalid manifest path"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_plan_reports_targets_and_conflicts_without_writing() {
        let dir = temp_dir("restore-plan");
        write_handcrafted_backup(
            &dir,
            &[
                (CONFIG_FILE, b"port: 12346"),
                ("data/persistence-worker.wal.jsonl", b"wal"),
                (POSTGRES_DUMP_FILE, b"dump"),
            ],
        );
        let target_root = temp_dir("restore-target");
        let config_target = target_root.join("server_config.yml");
        fs::write(&config_target, b"existing").unwrap();

        let plan = plan_restore(
            dir.to_str().unwrap(),
            &RestoreTargets {
                config_path: config_target.clone(),
                data_dir: target_root.join("data"),
                plugins_dir: target_root.join("plugins"),
            },
        )
        .unwrap();

        assert_eq!(plan.report.file_count, 3);
        assert_eq!(plan.conflicts, vec![config_target]);
        let config_entry = plan
            .entries
            .iter()
            .find(|e| e.source == CONFIG_FILE)
            .unwrap();
        assert_eq!(config_entry.action, RestoreAction::Overwrite);
        let data_entry = plan
            .entries
            .iter()
            .find(|e| e.source.ends_with(WAL_FILE_NAME))
            .unwrap();
        assert_eq!(data_entry.action, RestoreAction::Create);
        assert!(!target_root.join("data").exists());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&target_root);
    }

    #[test]
    fn create_backup_rejects_missing_required_inputs_before_writing() {
        let root = temp_dir("create-missing");
        let options = BackupOptions {
            config_path: root.join("missing-config.yml"),
            wal: ArtifactPath::required(root.join("missing.wal")),
            dead_letter: ArtifactPath::required(root.join("missing-dlq")),
            extensions: ArtifactPath::required(root.join("missing-extensions.json")),
            plugins: ArtifactPath::required(root.join("missing-plugins")),
            output_dir: root.join("backups"),
            database_url: "postgres://localhost/test".to_string(),
            allow_empty: false,
        };

        let err = create_backup(&options).unwrap_err();
        assert!(err.contains("config file"), "{err}");
        assert!(!root.join("backups").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validation_allows_absent_default_layout_artifacts() {
        let root = temp_dir("absent-defaults");
        let config_path = root.join("server_config.yml");
        fs::write(
            &config_path,
            b"port: 12346\ndatabase_url: postgres://localhost/pmp\n",
        )
        .unwrap();
        let options = BackupOptions {
            config_path,
            wal: ArtifactPath::default_layout(root.join("data/persistence-worker.wal.jsonl")),
            dead_letter: ArtifactPath::default_layout(
                root.join("data/persistence-dead-letter.jsonl"),
            ),
            extensions: ArtifactPath::default_layout(root.join("data/extensions.json")),
            plugins: ArtifactPath::default_layout(root.join("plugins")),
            output_dir: root.join("backups"),
            database_url: "postgres://localhost/pmp".to_string(),
            allow_empty: false,
        };

        validate_backup_inputs(&options).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validation_rejects_absent_explicit_artifact() {
        let root = temp_dir("absent-explicit");
        let config_path = root.join("server_config.yml");
        fs::write(
            &config_path,
            b"port: 12346\ndatabase_url: postgres://localhost/pmp\n",
        )
        .unwrap();
        let options = BackupOptions {
            config_path,
            wal: ArtifactPath::required(root.join("data/configured-but-missing.wal")),
            dead_letter: ArtifactPath::default_layout(
                root.join("data/persistence-dead-letter.jsonl"),
            ),
            extensions: ArtifactPath::default_layout(root.join("data/extensions.json")),
            plugins: ArtifactPath::default_layout(root.join("plugins")),
            output_dir: root.join("backups"),
            database_url: "postgres://localhost/pmp".to_string(),
            allow_empty: false,
        };

        let err = validate_backup_inputs(&options).unwrap_err();
        assert!(err.contains("persistence WAL"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validation_rejects_missing_wal_in_non_empty_data_dir() {
        let root = temp_dir("nonempty-missing-wal");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("extensions.json"), b"{}").unwrap();
        fs::write(
            root.join("server_config.yml"),
            b"port: 12346\ndatabase_url: postgres://localhost/pmp\n",
        )
        .unwrap();
        let options = BackupOptions {
            config_path: root.join("server_config.yml"),
            wal: ArtifactPath::default_layout(data.join(WAL_FILE_NAME)),
            dead_letter: ArtifactPath::default_layout(data.join(DEAD_LETTER_FILE_NAME)),
            extensions: ArtifactPath::default_layout(data.join(EXTENSIONS_FILE_NAME)),
            plugins: ArtifactPath::default_layout(root.join("plugins")),
            output_dir: root.join("backups"),
            database_url: "postgres://localhost/pmp".to_string(),
            allow_empty: false,
        };

        let err = validate_backup_inputs(&options).unwrap_err();
        assert!(err.contains("--allow-empty"), "{err}");
        assert!(err.contains("not empty"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validation_allow_empty_accepts_missing_wal_in_non_empty_data_dir() {
        let root = temp_dir("nonempty-allow-empty");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("extensions.json"), b"{}").unwrap();
        fs::write(
            root.join("server_config.yml"),
            b"port: 12346\ndatabase_url: postgres://localhost/pmp\n",
        )
        .unwrap();
        let options = BackupOptions {
            config_path: root.join("server_config.yml"),
            wal: ArtifactPath::default_layout(data.join(WAL_FILE_NAME)),
            dead_letter: ArtifactPath::default_layout(data.join(DEAD_LETTER_FILE_NAME)),
            extensions: ArtifactPath::default_layout(data.join(EXTENSIONS_FILE_NAME)),
            plugins: ArtifactPath::default_layout(root.join("plugins")),
            output_dir: root.join("backups"),
            database_url: "postgres://localhost/pmp".to_string(),
            allow_empty: true,
        };

        validate_backup_inputs(&options).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
