//! Detection of legacy local WAL/dead-letter artifacts.
//!
//! Releases before PostgreSQL became the single persistence authority wrote
//! uncommitted events to `data/persistence-worker.wal.jsonl` and failed writes
//! to `data/persistence-dead-letter.jsonl`. New releases never write or replay
//! those files. To avoid silently losing undrained data on upgrade, startup
//! refuses to proceed when non-empty legacy artifacts are present unless the
//! operator explicitly passes `--ignore-legacy-wal`.
//!
//! Both the default `data/` layout and any custom `runtime.persistence_wal_path`
//! / `runtime.persistence_dead_letter_path` values still present in an old
//! configuration file are inspected. Detection is fail-closed: unreadable
//! directories, unreadable markers and orphan dead-letter replay files are
//! reported as errors instead of being treated as absent.

use std::path::{Path, PathBuf};

/// Default WAL file written by releases before PostgreSQL-only persistence.
pub const LEGACY_WAL_FILE_NAME: &str = "persistence-worker.wal.jsonl";
/// Default dead-letter journal written by releases before PostgreSQL-only
/// persistence.
pub const LEGACY_DEAD_LETTER_FILE_NAME: &str = "persistence-dead-letter.jsonl";
/// Default data directory relative to the server working directory.
pub const DEFAULT_DATA_DIR: &str = "data";
/// Explicit operator opt-in to start despite undrained legacy artifacts.
pub const IGNORE_LEGACY_WAL_FLAG: &str = "--ignore-legacy-wal";

/// One legacy artifact that blocks an unforced upgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyArtifact {
    pub path: PathBuf,
    pub reason: String,
}

impl LegacyArtifact {
    pub fn describe(&self) -> String {
        format!("{}: {}", self.path.display(), self.reason)
    }
}

/// Legacy WAL/dead-letter paths configured by a pre-authority release.
///
/// New releases ignore the removed `runtime` keys, so the old configuration
/// file is read once at startup solely to keep upgrade detection fail-closed
/// for deployments that customized the old paths.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyConfiguredPaths {
    pub wal: Vec<PathBuf>,
    pub dead_letter: Vec<PathBuf>,
}

impl LegacyConfiguredPaths {
    /// Extract old `runtime.persistence_wal_path` and
    /// `runtime.persistence_dead_letter_path` values from a YAML config file.
    ///
    /// A missing or unparsable config yields empty lists: the default `data/`
    /// layout is always scanned separately, and config loading itself already
    /// reports parse errors.
    pub fn from_config_file(path: &Path) -> Self {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(&content) else {
            return Self::default();
        };
        let Some(runtime) = value
            .as_mapping()
            .and_then(|root| root.get(serde_yaml::Value::String("runtime".to_string())))
            .and_then(serde_yaml::Value::as_mapping)
        else {
            return Self::default();
        };
        let mut paths = Self::default();
        if let Some(wal) = yaml_string(runtime, "persistence_wal_path") {
            paths.wal.push(PathBuf::from(wal));
        }
        if let Some(dead_letter) = yaml_string(runtime, "persistence_dead_letter_path") {
            paths.dead_letter.push(PathBuf::from(dead_letter));
        }
        paths
    }
}

fn yaml_string(map: &serde_yaml::Mapping, key: &str) -> Option<String> {
    map.get(serde_yaml::Value::String(key.to_string()))
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Inspect the default data layout plus any configured legacy paths for
/// artifacts that were not drained before upgrading.
///
/// Returns `Ok(empty)` for a fresh installation, a cleanly drained layout, or
/// missing files. Any non-empty WAL/dead-letter file, orphan replay file, WAL
/// compaction temp file, or non-clean/unreadable instance marker is reported.
/// Files are never modified or deleted here.
pub async fn detect_legacy_artifacts(
    data_dir: &Path,
    configured: &LegacyConfiguredPaths,
) -> Result<Vec<LegacyArtifact>, String> {
    let mut wal_candidates = vec![data_dir.join(LEGACY_WAL_FILE_NAME)];
    wal_candidates.extend(configured.wal.iter().cloned());
    dedup_paths(&mut wal_candidates);

    let mut dead_letter_candidates = vec![data_dir.join(LEGACY_DEAD_LETTER_FILE_NAME)];
    dead_letter_candidates.extend(configured.dead_letter.iter().cloned());
    dedup_paths(&mut dead_letter_candidates);

    let mut artifacts = Vec::new();
    for wal_path in &wal_candidates {
        inspect_wal_path(wal_path, &mut artifacts).await?;
    }
    for dead_letter_path in &dead_letter_candidates {
        inspect_dead_letter_path(dead_letter_path, &mut artifacts).await?;
    }

    artifacts.sort_by(|left, right| left.path.cmp(&right.path));
    artifacts.dedup_by(|later, earlier| later.path == earlier.path);
    Ok(artifacts)
}

fn dedup_paths(paths: &mut Vec<PathBuf>) {
    let mut seen = Vec::new();
    paths.retain(|path| {
        if seen.contains(path) {
            false
        } else {
            seen.push(path.clone());
            true
        }
    });
}

async fn inspect_wal_path(
    wal_path: &Path,
    artifacts: &mut Vec<LegacyArtifact>,
) -> Result<(), String> {
    inspect_non_empty_file(wal_path, "legacy WAL", artifacts).await?;
    inspect_marker(&wal_path.with_extension("wal.instance"), artifacts).await?;
    inspect_non_empty_file(
        &wal_path.with_extension("wal.tmp"),
        "legacy WAL compaction temp file",
        artifacts,
    )
    .await
}

async fn inspect_dead_letter_path(
    dead_letter_path: &Path,
    artifacts: &mut Vec<LegacyArtifact>,
) -> Result<(), String> {
    inspect_non_empty_file(
        dead_letter_path,
        "legacy dead-letter journal",
        artifacts,
    )
    .await?;
    let directory = match dead_letter_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Some(file_name) = dead_letter_path.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let orphan_prefix = format!("{file_name}.replaying-");
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "read legacy persistence directory {}: {error}",
                directory.display()
            ));
        }
    };
    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        format!(
            "read legacy persistence directory {}: {error}",
            directory.display()
        )
    })? {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(orphan_prefix.as_str()) {
            inspect_non_empty_file(
                &entry.path(),
                "legacy dead-letter replay file",
                artifacts,
            )
            .await?;
        }
    }
    Ok(())
}

async fn inspect_non_empty_file(
    path: &Path,
    label: &str,
    artifacts: &mut Vec<LegacyArtifact>,
) -> Result<(), String> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => {
            let size = metadata.len();
            if size > 0 {
                artifacts.push(LegacyArtifact {
                    path: path.to_path_buf(),
                    reason: format!("{label} contains {size} byte(s) of un-drained events"),
                });
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "stat legacy persistence artifact {}: {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

async fn inspect_marker(
    marker_path: &Path,
    artifacts: &mut Vec<LegacyArtifact>,
) -> Result<(), String> {
    let content = match tokio::fs::read_to_string(marker_path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "read legacy WAL instance marker {}: {error}",
                marker_path.display()
            ));
        }
    };
    match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(marker) => {
            let clean = marker.get("clean").and_then(serde_json::Value::as_bool);
            if clean != Some(true) {
                artifacts.push(LegacyArtifact {
                    path: marker_path.to_path_buf(),
                    reason: "legacy WAL instance marker is not clean (unclean shutdown or missing WAL)"
                        .to_string(),
                });
            }
        }
        Err(error) => {
            artifacts.push(LegacyArtifact {
                path: marker_path.to_path_buf(),
                reason: format!("legacy WAL instance marker is unreadable: {error}"),
            });
        }
    }
    Ok(())
}

/// Build the operator-facing fail-closed startup error for legacy artifacts.
pub fn legacy_artifacts_error(artifacts: &[LegacyArtifact]) -> String {
    let mut message = String::from(
        "legacy WAL/dead-letter persistence artifacts from a pre-PostgreSQL-authority \
         release were found and were not drained before upgrading:",
    );
    for artifact in artifacts {
        message.push_str("\n  - ");
        message.push_str(&artifact.describe());
    }
    message.push_str(
        "\nStart the previous release until `pmp wal inspect` reports pending=0 and the \
         dead-letter journal is empty, stop it gracefully, then upgrade again. The files \
         were left untouched. To start anyway and ignore the undrained events, pass --ignore-legacy-wal.",
    );
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    async fn write_file(dir: &Path, name: &str, contents: &[u8]) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .expect("create parent");
        }
        let mut file = tokio::fs::File::create(&path).await.expect("create file");
        file.write_all(contents).await.expect("write file");
        file.flush().await.expect("flush file");
    }

    #[tokio::test]
    async fn missing_data_directory_is_clean() {
        let dir = TempDir::new("pmp-legacy-missing");
        let missing = dir.path.join("absent");
        let artifacts = detect_legacy_artifacts(&missing, &LegacyConfiguredPaths::default())
            .await
            .expect("missing data dir is a fresh installation");
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn clean_layout_without_legacy_files_is_clean() {
        let dir = TempDir::new("pmp-legacy-clean");
        write_file(&dir.path, "extensions.json", b"{}").await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("clean layout");
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn non_empty_legacy_wal_fails_closed() {
        let dir = TempDir::new("pmp-legacy-wal");
        write_file(&dir.path, LEGACY_WAL_FILE_NAME, b"{\"frame\":1}\n").await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("scan legacy WAL");
        assert_eq!(artifacts.len(), 1);
        assert!(artifacts[0].path.ends_with(LEGACY_WAL_FILE_NAME));
        assert!(artifacts[0].reason.contains("un-drained"));
        let message = legacy_artifacts_error(&artifacts);
        assert!(message.contains("--ignore-legacy-wal"));
    }

    #[tokio::test]
    async fn non_empty_legacy_dead_letter_fails_closed() {
        let dir = TempDir::new("pmp-legacy-dlq");
        write_file(
            &dir.path,
            LEGACY_DEAD_LETTER_FILE_NAME,
            b"{\"dead_letter_id\":\"1\"}\n",
        )
        .await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("scan legacy dead-letter");
        assert_eq!(artifacts.len(), 1);
        assert!(artifacts[0].path.ends_with(LEGACY_DEAD_LETTER_FILE_NAME));
        assert!(artifacts[0].reason.contains("dead-letter"));
    }

    #[tokio::test]
    async fn orphan_dead_letter_replay_file_fails_closed() {
        let dir = TempDir::new("pmp-legacy-orphan");
        write_file(
            &dir.path,
            "persistence-dead-letter.jsonl.replaying-1700000000000",
            b"{\"kind\":\"user_offline\"}\n",
        )
        .await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("scan orphan replay file");
        assert_eq!(artifacts.len(), 1);
        assert!(artifacts[0].reason.contains("replay file"));
    }

    #[tokio::test]
    async fn empty_legacy_files_do_not_block_upgrade() {
        let dir = TempDir::new("pmp-legacy-empty");
        write_file(&dir.path, LEGACY_WAL_FILE_NAME, b"").await;
        write_file(&dir.path, LEGACY_DEAD_LETTER_FILE_NAME, b"").await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("empty legacy files are harmless");
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn clean_marker_without_wal_is_clean_but_active_or_corrupt_marker_blocks() {
        let dir = TempDir::new("pmp-legacy-marker");
        let marker = dir
            .path
            .join(LEGACY_WAL_FILE_NAME)
            .with_extension("wal.instance");
        write_file(
            &dir.path,
            marker.file_name().unwrap().to_str().unwrap(),
            br#"{"version":1,"clean":true,"max_sequence":42}"#,
        )
        .await;
        assert!(detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("clean marker")
            .is_empty());

        write_file(
            &dir.path,
            marker.file_name().unwrap().to_str().unwrap(),
            br#"{"version":1,"clean":false,"max_sequence":42}"#,
        )
        .await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("active marker");
        assert_eq!(artifacts.len(), 1);
        assert!(artifacts[0].reason.contains("not clean"));

        write_file(
            &dir.path,
            marker.file_name().unwrap().to_str().unwrap(),
            b"{not valid json",
        )
        .await;
        let artifacts = detect_legacy_artifacts(&dir.path, &LegacyConfiguredPaths::default())
            .await
            .expect("corrupt marker");
        assert_eq!(artifacts.len(), 1);
        assert!(artifacts[0].reason.contains("unreadable"));
    }

    #[tokio::test]
    async fn custom_legacy_paths_from_old_config_are_detected() {
        let dir = TempDir::new("pmp-legacy-custom");
        let custom_wal = dir.path.join("var/custom.wal.jsonl");
        let custom_dlq = dir.path.join("var/custom-dead-letter.jsonl");
        std::fs::create_dir_all(custom_wal.parent().unwrap()).unwrap();
        std::fs::write(&custom_wal, b"{\"frame\":1}\n").unwrap();
        std::fs::write(&custom_dlq, b"{\"kind\":\"user_offline\"}\n").unwrap();
        let config_path = dir.path.join("old-config.yml");
        std::fs::write(
            &config_path,
            format!(
                "port: 12346\nruntime:\n  persistence_wal_path: \"{}\"\n  persistence_dead_letter_path: \"{}\"\n",
                custom_wal.display(),
                custom_dlq.display(),
            ),
        )
        .unwrap();

        let configured = LegacyConfiguredPaths::from_config_file(&config_path);
        assert_eq!(configured.wal, vec![custom_wal.clone()]);
        assert_eq!(configured.dead_letter, vec![custom_dlq.clone()]);

        let artifacts = detect_legacy_artifacts(&dir.path, &configured)
            .await
            .expect("scan configured legacy paths");
        let paths: Vec<&PathBuf> = artifacts.iter().map(|artifact| &artifact.path).collect();
        assert!(paths.contains(&&custom_wal), "{artifacts:?}");
        assert!(paths.contains(&&custom_dlq), "{artifacts:?}");
    }
}
