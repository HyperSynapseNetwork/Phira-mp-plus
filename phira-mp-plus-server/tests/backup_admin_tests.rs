#![cfg(unix)]
//! End-to-end tests for the `pmp-admin` binary.
//!
//! `pg_dump` is provided by a fake shell script injected through `PATH`; no
//! real PostgreSQL server or PostgreSQL client tools are required. The tests
//! deliberately run the compiled binary so argument parsing, process exit
//! codes and file-system effects are exercised together.

use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const CONFIG_DSN: &str = "postgres://pmp:secret@127.0.0.1:5432/phira";
const ENV_DSN: &str = "postgres://env:envsecret@127.0.0.1:5432/phira_env";
const CONFIG_WITH_DSN: &[u8] =
    b"port: 12346\ndatabase_url: \"postgres://pmp:secret@127.0.0.1:5432/phira\"\n";

const FAKE_PG_DUMP: &str = r#"#!/bin/sh
set -eu
if [ -n "${PMP_FAKE_PG_DUMP_LOG:-}" ]; then
  {
    printf '%s\n' "$@"
    printf 'PGDATABASE=%s\n' "${PGDATABASE:-}"
  } > "$PMP_FAKE_PG_DUMP_LOG"
fi
mode=${PMP_FAKE_PG_DUMP_MODE:-ok}
if [ "$mode" = "fail" ]; then
  echo "fake pg_dump failure" >&2
  exit 23
fi
out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--file" ]; then
    out="$arg"
  fi
  prev="$arg"
done
if [ -z "$out" ]; then
  echo "fake pg_dump: missing --file" >&2
  exit 24
fi
if [ "$mode" = "empty" ]; then
  : > "$out"
else
  printf 'fake custom-format dump' > "$out"
fi
"#;

const FAKE_PG_RESTORE: &str = r#"#!/bin/sh
set -eu
if [ -n "${PMP_FAKE_PG_RESTORE_LOG:-}" ]; then
  {
    printf '%s\n' "$@"
    printf 'PGDATABASE=%s\n' "${PGDATABASE:-}"
  } > "$PMP_FAKE_PG_RESTORE_LOG"
fi
mode=${PMP_FAKE_PG_RESTORE_MODE:-ok}
if [ "$mode" = "fail" ]; then
  echo "fake pg_restore failure" >&2
  exit 25
fi
"#;

const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
state=${PMP_FAKE_SYSTEMD_STATE:-inactive}
printf '%s\n' "$state"
if [ "$state" = "active" ]; then
  exit 0
fi
exit 3
"#;

fn temp_dir(name: &str) -> PathBuf {
    let unique = format!(
        "pmp-admin-{name}-{}-{}-{}",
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

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    data: PathBuf,
    plugins: PathBuf,
    output: PathBuf,
    fake_bin: PathBuf,
    empty_bin: PathBuf,
    args_log: PathBuf,
    restore_log: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = temp_dir(name);
        let config = root.join("server_config.yml");
        let data = root.join("data");
        let plugins = root.join("plugins");
        let output = root.join("backups");
        let fake_bin = root.join("fake-bin");
        let empty_bin = root.join("empty-bin");
        let args_log = root.join("pg_dump_args.log");
        let restore_log = root.join("pg_restore_args.log");

        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();
        fs::create_dir_all(&empty_bin).unwrap();
        fs::create_dir_all(&output).unwrap();
        fs::write(
            &config,
            format!("port: 12346\ndatabase_url: \"{CONFIG_DSN}\"\n"),
        )
        .unwrap();
        fs::write(data.join("extensions.json"), b"{\"plugin\":true}").unwrap();
        fs::write(plugins.join("example.wasm"), b"\0asm").unwrap();

        let pg_dump = fake_bin.join("pg_dump");
        fs::write(&pg_dump, FAKE_PG_DUMP).unwrap();
        let mut permissions = fs::metadata(&pg_dump).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&pg_dump, permissions).unwrap();

        let pg_restore = fake_bin.join("pg_restore");
        fs::write(&pg_restore, FAKE_PG_RESTORE).unwrap();
        let mut permissions = fs::metadata(&pg_restore).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&pg_restore, permissions).unwrap();

        let systemctl = fake_bin.join("systemctl");
        fs::write(&systemctl, FAKE_SYSTEMCTL).unwrap();
        let mut permissions = fs::metadata(&systemctl).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&systemctl, permissions).unwrap();

        Self {
            root,
            config,
            data,
            plugins,
            output,
            fake_bin,
            empty_bin,
            args_log,
            restore_log,
        }
    }

    fn command(&self, path: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pmp-admin"));
        command
            .current_dir(&self.root)
            .env("PATH", path)
            .env("PMP_FAKE_PG_DUMP_LOG", &self.args_log)
            .env("PMP_FAKE_PG_RESTORE_LOG", &self.restore_log)
            .env_remove("PMP_FAKE_PG_DUMP_MODE")
            .env_remove("PMP_FAKE_PG_RESTORE_MODE")
            .env_remove("PM_DATABASE_URL")
            .env_remove("PM_DATABASE_URL_FILE");
        // Keep config/service discovery deterministic: no ambient PMP_* or
        // systemd state may leak into the test.
        command
            .env_remove("PMP_CONFIG")
            .env_remove("PMP_ETC_DIR")
            .env_remove("PMP_FAKE_SYSTEMD_STATE")
            .env("PMP_PID_FILE", self.root.join("no-such.pid"));
        command
    }

    fn backup_dir(&self) -> PathBuf {
        let entries = fs::read_dir(&self.output)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1, "expected exactly one backup directory");
        entries[0].path()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(mut command: Command) -> Output {
    command.output().unwrap()
}

fn assert_failure(output: &Output, needle: &str) {
    assert!(
        !output.status.success(),
        "command unexpectedly succeeded: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "stderr did not contain {needle:?}: {stderr}"
    );
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Create a minimal backup bundle with a correct manifest. `pg_dump` is not
/// needed because the dump is provided as a file.
fn handcrafted_backup(root: &Path, files: &[(&str, &[u8])]) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    let mut manifest = String::new();
    for (relative, contents) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        manifest.push_str(&format!("{}  {relative}\n", sha256_hex(contents)));
    }
    fs::write(root.join("MANIFEST.sha256"), manifest).unwrap();
    root.to_path_buf()
}

#[test]
fn backup_create_succeeds_with_fake_pg_dump_and_verify_counts_files() {
    let fixture = Fixture::new("success");
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Backup created:"));

    let backup_dir = fixture.backup_dir();
    for relative in [
        "server_config.yml",
        "data/extensions.json",
        "plugins/example.wasm",
        "postgres.dump",
        "BACKUP.json",
        "MANIFEST.sha256",
    ] {
        assert!(
            backup_dir.join(relative).is_file(),
            "missing backup file {relative}"
        );
    }
    assert!(
        fs::metadata(backup_dir.join("postgres.dump"))
            .unwrap()
            .len()
            > 0,
        "pg_dump output must not be empty"
    );
    let metadata = fs::read_to_string(backup_dir.join("BACKUP.json")).unwrap();
    assert!(
        !metadata.contains("secret"),
        "metadata must not persist the database URL"
    );

    let args = fs::read_to_string(&fixture.args_log).unwrap();
    assert!(args.contains("--format=custom"), "{args}");
    assert!(args.contains("--no-owner"), "{args}");
    assert!(
        !args.contains("--dbname"),
        "DSN must not be in argv: {args}"
    );
    assert!(
        args.contains(&format!("PGDATABASE={CONFIG_DSN}")),
        "DSN must be passed via PGDATABASE: {args}"
    );

    let verify = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "verify"])
            .arg(backup_dir.as_os_str());
        command
    });
    assert!(
        verify.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let stdout = String::from_utf8_lossy(&verify.stdout);
    assert!(
        stdout.contains("Backup valid: 5 files"),
        "unexpected verify output: {stdout}"
    );
}

#[test]
fn backup_create_succeeds_when_default_data_and_plugins_are_absent() {
    let fixture = Fixture::new("fresh-install");
    fs::remove_dir_all(&fixture.data).unwrap();
    fs::remove_dir_all(&fixture.plugins).unwrap();
    // The shipped config names the default plugins/extensions locations
    // explicitly; those defaults must still be fresh-install friendly.
    fs::write(
        &fixture.config,
        format!(
            "port: 12346\ndatabase_url: \"{CONFIG_DSN}\"\nplugins_dir: plugins\nextensions_file: data/extensions.json\n"
        ),
    )
    .unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let backup_dir = fixture.backup_dir();
    assert!(backup_dir.join("server_config.yml").is_file());
    assert!(backup_dir.join("postgres.dump").is_file());
    assert!(
        backup_dir.join("BACKUP.json").is_file(),
        "metadata is missing"
    );

    let metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(backup_dir.join("BACKUP.json")).unwrap()).unwrap();
    for artifact in ["extensions", "plugins"] {
        assert_eq!(
            metadata["artifacts"][artifact]["status"], "absent",
            "{artifact} must be recorded as absent"
        );
    }
    assert_eq!(metadata["artifacts"]["plugins"]["files"].as_u64(), Some(0));

    let verify = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "verify"])
            .arg(backup_dir.as_os_str());
        command
    });
    assert!(
        verify.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let stdout = String::from_utf8_lossy(&verify.stdout);
    assert!(
        stdout.contains("Backup valid: 3 files"),
        "unexpected verify output: {stdout}"
    );
}

#[test]
fn backup_create_fails_when_a_configured_artifact_is_missing() {
    let fixture = Fixture::new("configured-missing");
    fs::write(
        &fixture.config,
        format!(
            "port: 12346\ndatabase_url: \"{CONFIG_DSN}\"\nplugins_dir: configured-but-missing-plugins\n"
        ),
    )
    .unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config);
        command
    });
    assert_failure(&output, "plugins directory");
}

#[test]
fn backup_create_uses_environment_dsn_over_config() {
    let fixture = Fixture::new("env-dsn");
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PM_DATABASE_URL", ENV_DSN)
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(&fixture.args_log).unwrap();
    assert!(args.contains(&format!("PGDATABASE={ENV_DSN}")), "{args}");
    assert!(!args.contains(CONFIG_DSN), "{args}");
    assert!(
        !args.contains("--dbname"),
        "DSN must not be in argv: {args}"
    );
}

#[test]
fn backup_create_uses_embedded_postgres_loopback_url_by_default() {
    let fixture = Fixture::new("embedded-pg-url");
    // No embedded block and no external URL: embedded mode is the default.
    fs::write(&fixture.config, "port: 12346\ndatabase_url: \"\"\n").unwrap();
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(&fixture.args_log).unwrap();
    assert!(
        args.contains("PGDATABASE=postgres://pmp@127.0.0.1:54329/pmp?sslmode=disable"),
        "{args}"
    );
}

#[test]
fn backup_create_uses_configured_embedded_postgres_port_and_database() {
    let fixture = Fixture::new("embedded-pg-custom");
    fs::write(
        &fixture.config,
        "port: 12346\nembedded_postgres:\n  port: 55432\n  user: pmp\n  database: pmp_custom\n",
    )
    .unwrap();
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(&fixture.args_log).unwrap();
    assert!(
        args.contains("PGDATABASE=postgres://pmp@127.0.0.1:55432/pmp_custom?sslmode=disable"),
        "{args}"
    );
}

#[test]
fn backup_create_fails_when_pg_dump_is_missing() {
    let fixture = Fixture::new("missing-pg-dump");
    let output = run({
        let mut command = fixture.command(&fixture.empty_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert_failure(&output, "pg_dump not found");
    let leftovers = fs::read_dir(&fixture.output)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(leftovers.is_empty(), "failed backup must be cleaned up");
}

#[test]
fn backup_create_fails_when_pg_dump_fails() {
    let fixture = Fixture::new("failing-pg-dump");
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_FAKE_PG_DUMP_MODE", "fail")
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert_failure(&output, "pg_dump failed with exit code 23");
    let leftovers = fs::read_dir(&fixture.output)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(leftovers.is_empty(), "failed backup must be cleaned up");
}

#[test]
fn backup_create_fails_when_pg_dump_writes_an_empty_dump() {
    let fixture = Fixture::new("empty-pg-dump");
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_FAKE_PG_DUMP_MODE", "empty")
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert_failure(&output, "empty");
}

#[test]
fn backup_create_fails_when_a_configured_extensions_path_is_missing() {
    let fixture = Fixture::new("configured-missing-extensions");
    fs::write(
        &fixture.config,
        format!(
            "port: 12346\ndatabase_url: \"{CONFIG_DSN}\"\nextensions_file: data/configured-but-missing.json\n"
        ),
    )
    .unwrap();
    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config);
        command
    });
    assert_failure(&output, "extensions data");
    let leftovers = fs::read_dir(&fixture.output)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(leftovers.is_empty(), "failed backup must be cleaned up");
}

#[test]
fn verify_reports_exact_file_count_for_three_files() {
    let root = temp_dir("verify-three");
    let backup = handcrafted_backup(
        &root,
        &[
            ("server_config.yml", b"port: 12346"),
            ("data/extensions.json", b"{}"),
            ("postgres.dump", b"dump-data"),
        ],
    );

    let mut command = Command::new(env!("CARGO_BIN_EXE_pmp-admin"));
    let output = command
        .args(["backup", "verify"])
        .arg(backup.as_os_str())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Backup valid: 3 files"),
        "expected an exact count of 3, got: {stdout}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn verify_fails_when_a_manifest_file_is_missing() {
    let root = temp_dir("verify-missing-file");
    let backup = handcrafted_backup(
        &root,
        &[
            ("server_config.yml", b"port: 12346"),
            ("data/extensions.json", b"{}"),
            ("postgres.dump", b"dump-data"),
        ],
    );
    fs::remove_file(backup.join("data/extensions.json")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_pmp-admin"))
        .args(["backup", "verify"])
        .arg(backup.as_os_str())
        .output()
        .unwrap();
    assert_failure(&output, "missing file in backup");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn verify_fails_when_the_dump_is_empty() {
    let root = temp_dir("verify-empty-dump");
    let backup = handcrafted_backup(
        &root,
        &[
            ("server_config.yml", b"port: 12346"),
            ("data/extensions.json", b"{}"),
            ("postgres.dump", b""),
        ],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_pmp-admin"))
        .args(["backup", "verify"])
        .arg(backup.as_os_str())
        .output()
        .unwrap();
    assert_failure(&output, "is empty");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn restore_dry_run_lists_targets_without_writing() {
    let root = temp_dir("restore-dry-run");
    let backup = handcrafted_backup(
        &root.join("backup"),
        &[
            ("server_config.yml", b"port: 12346"),
            ("data/extensions.json", b"{}"),
            ("postgres.dump", b"dump-data"),
        ],
    );
    let target_root = root.join("target");
    fs::create_dir_all(&target_root).unwrap();
    let target_config = target_root.join("server_config.yml");
    fs::write(&target_config, b"existing-config").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_pmp-admin"))
        .args(["restore", "--dry-run"])
        .arg(backup.as_os_str())
        .arg("--config")
        .arg(&target_config)
        .arg("--data-dir")
        .arg(target_root.join("data"))
        .arg("--plugins-dir")
        .arg(target_root.join("plugins"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "[overwrite]",
        "[create]",
        "[manual]",
        "conflicts: 1 existing target(s)",
        "dry run: no files written",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?} in: {stdout}");
    }
    assert_eq!(fs::read(&target_config).unwrap(), b"existing-config");
    assert!(!target_root.join("data").exists());
    assert!(!target_root.join("plugins").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn restore_without_dry_run_requires_yes() {
    let root = temp_dir("restore-refuse");
    let backup = handcrafted_backup(
        &root.join("backup"),
        &[
            ("server_config.yml", b"port: 12346"),
            ("postgres.dump", b"dump-data"),
        ],
    );
    let target_config = root.join("target-config.yml");
    let output = Command::new(env!("CARGO_BIN_EXE_pmp-admin"))
        .args(["restore"])
        .arg(backup.as_os_str())
        .arg("--config")
        .arg(&target_config)
        .output()
        .unwrap();
    assert_failure(&output, "--yes");
    assert!(!target_config.exists());
    let _ = fs::remove_dir_all(&root);
}

fn restore_targets(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let target = root.join("restore-target");
    (
        target.join("server_config.yml"),
        target.join("data"),
        target.join("plugins"),
    )
}

fn handcrafted_restore_backup(root: &Path) -> PathBuf {
    handcrafted_backup(
        root,
        &[
            ("server_config.yml", CONFIG_WITH_DSN),
            ("data/extensions.json", b"{\"plugin\":true}"),
            ("plugins/example.wasm", b"\0asm"),
            ("postgres.dump", b"dump-data"),
            ("BACKUP.json", b"{\"format_version\":1}"),
        ],
    )
}

#[test]
fn backup_restore_round_trip_with_fake_pg_restore() {
    let fixture = Fixture::new("restore-roundtrip");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Restore complete: 3 file(s) restored"),
        "unexpected restore output: {stdout}"
    );

    assert_eq!(fs::read(&config).unwrap(), CONFIG_WITH_DSN);
    assert_eq!(
        fs::read(data.join("extensions.json")).unwrap(),
        b"{\"plugin\":true}"
    );
    assert_eq!(fs::read(plugins.join("example.wasm")).unwrap(), b"\0asm");

    let log = fs::read_to_string(&fixture.restore_log).unwrap();
    assert!(log.contains("--clean"), "{log}");
    assert!(log.contains("--if-exists"), "{log}");
    assert!(log.contains("--no-owner"), "{log}");
    assert!(log.contains("postgres.dump"), "{log}");
    assert!(
        log.contains(&format!("PGDATABASE={CONFIG_DSN}")),
        "DSN must be passed via PGDATABASE, not argv: {log}"
    );
    let argv_lines: Vec<&str> = log
        .lines()
        .take_while(|line| !line.starts_with("PGDATABASE="))
        .collect();
    assert!(
        argv_lines.iter().all(|line| !line.contains("secret@")),
        "DSN must not appear in pg_restore argv: {log}"
    );
}

#[test]
fn backup_restore_refuses_existing_targets_without_overwrite() {
    let fixture = Fixture::new("restore-conflict");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, b"port: 12346\n").unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "refusing to overwrite existing files");
    assert_eq!(fs::read(&config).unwrap(), b"port: 12346\n");
    assert!(!data.exists());
    assert!(
        !fixture.restore_log.exists(),
        "pg_restore must not run when overwrite is refused"
    );
}

#[test]
fn backup_restore_overwrite_replaces_existing_targets() {
    let fixture = Fixture::new("restore-overwrite");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, b"port: 9999\n").unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--overwrite")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&config).unwrap(), CONFIG_WITH_DSN);
    assert_eq!(fs::read(plugins.join("example.wasm")).unwrap(), b"\0asm");
}

#[test]
fn backup_restore_rejects_tampered_backup() {
    let fixture = Fixture::new("restore-tampered");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    fs::write(backup.join("data/extensions.json"), b"tampered").unwrap();
    let (config, data, plugins) = restore_targets(&fixture.root);

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "checksum mismatch");
    assert!(!config.exists());
    assert!(!data.exists());
    assert!(
        !fixture.restore_log.exists(),
        "pg_restore must not run for a tampered backup"
    );
}

#[test]
fn backup_restore_rejects_missing_backup_file() {
    let fixture = Fixture::new("restore-missing-file");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    fs::remove_file(backup.join("data/extensions.json")).unwrap();
    let (config, data, plugins) = restore_targets(&fixture.root);

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "missing file in backup");
    assert!(!config.exists());
    assert!(!fixture.restore_log.exists());
}

#[test]
fn backup_restore_fails_closed_when_pg_restore_is_missing() {
    let fixture = Fixture::new("restore-missing-pg-restore");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);

    let output = run({
        let mut command = fixture.command(&fixture.empty_bin);
        command
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "pg_restore not found");
    assert_failure(&output, "pg_restore --clean --if-exists");
    assert!(
        !config.exists(),
        "no file may be restored without pg_restore"
    );
    assert!(!data.exists());
}

#[test]
fn backup_restore_fails_closed_when_pg_restore_fails() {
    let fixture = Fixture::new("restore-pg-restore-fails");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_FAKE_PG_RESTORE_MODE", "fail")
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "pg_restore failed with exit code 25");
    assert_failure(&output, "pre-restore backup");
    assert!(
        !config.exists(),
        "file restoration must be skipped after pg_restore fails"
    );
    assert!(!data.exists());
}

#[test]
fn backup_create_does_not_bundle_legacy_wal_or_dead_letter() {
    let fixture = Fixture::new("legacy-wal-ignored");
    fs::write(
        fixture.data.join("persistence-worker.wal.jsonl"),
        b"wal-data",
    )
    .unwrap();
    fs::write(
        fixture.data.join("persistence-dead-letter.jsonl"),
        b"dead-letter-data",
    )
    .unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .args(["backup", "create"])
            .arg(&fixture.output)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let backup_dir = fixture.backup_dir();
    assert!(backup_dir.join("data/extensions.json").is_file());
    assert!(!backup_dir
        .join("data/persistence-worker.wal.jsonl")
        .exists());
    assert!(!backup_dir
        .join("data/persistence-dead-letter.jsonl")
        .exists());
    let metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(backup_dir.join("BACKUP.json")).unwrap()).unwrap();
    assert_eq!(metadata["artifacts"]["extensions"]["status"], "included");
    assert!(metadata["artifacts"].get("wal").is_none());
    assert!(metadata["artifacts"].get("dead_letter").is_none());
}

fn only_backup_dir(output: &Path) -> PathBuf {
    let entries = fs::read_dir(output)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(entries.len(), 1, "expected exactly one backup directory");
    entries[0].path()
}

#[test]
fn backup_create_discovers_etc_config_from_any_directory() {
    let fixture = Fixture::new("etc-discovery");
    let etc = fixture.root.join("etc");
    fs::create_dir_all(&etc).unwrap();
    fs::rename(&fixture.config, etc.join("server_config.yml")).unwrap();
    let work = fixture.root.join("work");
    fs::create_dir_all(&work).unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .current_dir(&work)
            .env("PMP_ETC_DIR", &etc)
            .args(["backup", "create"])
            .arg(&fixture.output);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let backup_dir = fixture.backup_dir();
    let copied = fs::read_to_string(backup_dir.join("server_config.yml")).unwrap();
    assert!(copied.contains(CONFIG_DSN), "unexpected config: {copied}");

    // verify needs only the backup directory and works from any CWD.
    let verify = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .current_dir(&work)
            .args(["backup", "verify"])
            .arg(backup_dir.as_os_str());
        command
    });
    assert!(
        verify.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn backup_create_prefers_pmp_config_then_explicit_config() {
    let fixture = Fixture::new("config-precedence");
    let work = fixture.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let env_config = fixture.root.join("env-config.yml");
    fs::write(
        &env_config,
        format!("port: 23456\ndatabase_url: \"{CONFIG_DSN}\"\n"),
    )
    .unwrap();
    let env_out = fixture.root.join("env-out");
    let flag_out = fixture.root.join("flag-out");
    fs::create_dir_all(&env_out).unwrap();
    fs::create_dir_all(&flag_out).unwrap();

    let env_run = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .current_dir(&work)
            .env("PMP_CONFIG", &env_config)
            .env("PMP_ETC_DIR", fixture.root.join("empty-etc"))
            .args(["backup", "create"])
            .arg(&env_out)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        env_run.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&env_run.stderr)
    );
    let env_copy = fs::read_to_string(only_backup_dir(&env_out).join("server_config.yml")).unwrap();
    assert!(
        env_copy.contains("port: 23456"),
        "unexpected config: {env_copy}"
    );

    // Explicit --config wins over PMP_CONFIG and ./server_config.yml.
    let flag_run = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .current_dir(&fixture.root)
            .env("PMP_CONFIG", &env_config)
            .args(["backup", "create"])
            .arg(&flag_out)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--plugins-dir")
            .arg(&fixture.plugins);
        command
    });
    assert!(
        flag_run.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&flag_run.stderr)
    );
    let flag_copy =
        fs::read_to_string(only_backup_dir(&flag_out).join("server_config.yml")).unwrap();
    assert!(
        flag_copy.contains("port: 12346") && !flag_copy.contains("port: 23456"),
        "explicit --config did not win: {flag_copy}"
    );
}

#[test]
fn backup_create_reports_missing_config_discovery() {
    let fixture = Fixture::new("config-missing");
    let work = fixture.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let empty_etc = fixture.root.join("empty-etc");
    fs::create_dir_all(&empty_etc).unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .current_dir(&work)
            .env("PMP_ETC_DIR", &empty_etc)
            .args(["backup", "create"])
            .arg(&fixture.output);
        command
    });
    assert_failure(&output, "--config");
}

#[test]
fn restore_uses_etc_config_target_from_any_directory() {
    let fixture = Fixture::new("restore-etc-target");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let work = fixture.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let etc = fixture.root.join("etc");
    fs::create_dir_all(&etc).unwrap();
    let data = fixture.root.join("target-data");
    let plugins = fixture.root.join("target-plugins");

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .current_dir(&work)
            .env("PMP_ETC_DIR", &etc)
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(etc.join("server_config.yml")).unwrap(),
        CONFIG_WITH_DSN
    );
    assert_eq!(
        fs::read(data.join("extensions.json")).unwrap(),
        b"{\"plugin\":true}"
    );
}

#[test]
fn restore_refuses_while_pid_file_is_live() {
    let fixture = Fixture::new("restore-running-pid");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);
    let pid_file = fixture.root.join("pmp.pid");
    fs::write(&pid_file, std::process::id().to_string()).unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_PID_FILE", &pid_file)
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "--allow-running");
    assert_failure(&output, "Stop the service first");
    assert!(!config.exists(), "restore must not write files");
    assert!(!data.exists(), "restore must not write files");
    assert!(
        !fixture.restore_log.exists(),
        "pg_restore must not run while the server is running"
    );
}

#[test]
fn restore_allow_running_overrides_pid_file() {
    let fixture = Fixture::new("restore-allow-running");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);
    let pid_file = fixture.root.join("pmp.pid");
    fs::write(&pid_file, std::process::id().to_string()).unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_PID_FILE", &pid_file)
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--allow-running")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&config).unwrap(), CONFIG_WITH_DSN);
    assert!(fixture.restore_log.exists(), "pg_restore must run");
}

#[test]
fn restore_refuses_when_systemd_service_is_active() {
    let fixture = Fixture::new("restore-running-systemd");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_FAKE_SYSTEMD_STATE", "active")
            .args(["backup", "restore"])
            .arg(&backup)
            .arg("--yes")
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert_failure(&output, "--allow-running");
    assert_failure(&output, "systemd service pmpd is active");
    assert!(!config.exists(), "restore must not write files");
    assert!(!fixture.restore_log.exists());
}

#[test]
fn restore_dry_run_warns_instead_of_refusing_while_running() {
    let fixture = Fixture::new("restore-dry-run-running");
    let backup = handcrafted_restore_backup(&fixture.root.join("bundle"));
    let (config, data, plugins) = restore_targets(&fixture.root);
    let pid_file = fixture.root.join("pmp.pid");
    fs::write(&pid_file, std::process::id().to_string()).unwrap();

    let output = run({
        let mut command = fixture.command(&fixture.fake_bin);
        command
            .env("PMP_PID_FILE", &pid_file)
            .args(["backup", "restore", "--dry-run"])
            .arg(&backup)
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data)
            .arg("--plugins-dir")
            .arg(&plugins);
        command
    });
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("warning:"), "missing warning: {stdout}");
    assert!(
        stdout.contains("--allow-running"),
        "missing override hint: {stdout}"
    );
    assert!(!config.exists(), "dry run must not write files");
}
