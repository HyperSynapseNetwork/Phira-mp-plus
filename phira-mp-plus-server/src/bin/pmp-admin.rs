//! Standalone admin tool for Phira-mp+ server operations.
//!
//! Provides backup and restore planning that was previously embedded in the
//! server runtime's interactive CLI. Keeping it in a separate binary removes
//! backup code from the server hot path.
//!
//! Usage:
//!   pmp-admin backup create [OUTPUT_DIR] [--config PATH] [--data-dir DIR] [--plugins-dir DIR] [--allow-empty]
//!   pmp-admin backup verify <BACKUP_DIR>
//!   pmp-admin backup restore <BACKUP_DIR> [--dry-run] [--yes] [--overwrite] [--allow-running] [--config PATH] [--data-dir DIR] [--plugins-dir DIR]
//!   pmp-admin restore <BACKUP_DIR> ...   (alias of `backup restore`)
//!
//! Config discovery: --config, $PMP_CONFIG, ./server_config.yml, then
//! ${PMP_ETC_DIR:-/etc/phira-mp-plus}/server_config.yml.
//! A real restore is refused while the phira-mp-plus systemd unit is active or
//! a live $PMP_PID_FILE exists unless --allow-running is passed.

use std::path::{Path, PathBuf};

/// Include the shared backup module from src/backup.rs.
///
/// This module is NOT compiled as part of the server library (lib.rs does
/// not declare `pub mod backup`). It is only compiled when building this
/// binary or running its tests.
#[path = "../backup.rs"]
mod backup;

const DEFAULT_ETC_DIR: &str = "/etc/phira-mp-plus";
const DEFAULT_SERVICE_NAME: &str = "phira-mp-plus";
const CONFIG_ENV_VAR: &str = "PMP_CONFIG";
const ETC_DIR_ENV_VAR: &str = "PMP_ETC_DIR";
const PID_FILE_ENV_VAR: &str = "PMP_PID_FILE";
const SERVICE_NAME_ENV_VAR: &str = "PMP_SERVICE_NAME";

const USAGE: &str = "\
Usage:
  pmp-admin backup create [OUTPUT_DIR] [--config PATH] [--data-dir DIR] [--plugins-dir DIR] [--allow-empty]
  pmp-admin backup verify <BACKUP_DIR>
  pmp-admin backup restore <BACKUP_DIR> [--dry-run] [--yes] [--overwrite] [--allow-running] [--config PATH] [--data-dir DIR] [--plugins-dir DIR]
  pmp-admin restore <BACKUP_DIR> ...   (alias of `backup restore`)

Backup:
  create copies the config, WAL, dead-letter journal, extension data, plugins
  and a PostgreSQL logical dump into a timestamped directory and writes a
  SHA-256 manifest. Required artifacts must exist or the backup fails. A fresh
  installation (data directory missing or empty) may record WAL/DLQ/extensions/
  plugins as absent; an existing data directory missing WAL or DLQ fails unless
  --allow-empty is passed.

  verify checks every manifest entry, ensures no file is left unlisted, and
  requires a non-empty postgres.dump.

  restore verifies the manifest/SHA-256 checksums, runs
  `pg_restore --clean --if-exists` against the database, then restores config,
  WAL, DLQ, extensions and plugins. A real restore requires --yes. Existing
  target files are refused unless --overwrite is passed; stop the server first
  (see --allow-running). Create a safety backup with `backup create` first.

Config discovery (create/restore):
  --config PATH, then $PMP_CONFIG, then ./server_config.yml, then
  ${PMP_ETC_DIR:-/etc/phira-mp-plus}/server_config.yml.

Options:
  --config PATH       server_config.yml to back up / restore target
  --data-dir DIR      directory containing WAL/DLQ/extensions (default: data)
  --plugins-dir DIR   plugins directory (default: plugins)
  --allow-empty       backup create: record missing WAL/DLQ as absent even when
                      the data directory is not empty
  --dry-run           restore: print the plan without writing
  --yes, -y           restore: confirm a real restore
  --overwrite         restore: replace existing target files
  --allow-running     restore: proceed although the phira-mp-plus service or
                      $PMP_PID_FILE appears active; pg_restore --clean drops
                      and recreates live tables
  -h, --help          show this help";

fn main() {
    if let Err(error) = run(std::env::args().skip(1).collect()) {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let Some(command) = args.first() else {
        eprintln!("{USAGE}");
        return Err("missing command".to_string());
    };
    match command.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "backup" => run_backup(&args[1..]),
        "restore" => run_restore(&args[1..]),
        other => Err(format!("unknown command: {other}\n\n{USAGE}")),
    }
}

#[derive(Debug, Default)]
struct Options {
    config: Option<String>,
    data_dir: Option<String>,
    plugins_dir: Option<String>,
    dry_run: bool,
    yes: bool,
    overwrite: bool,
    allow_empty: bool,
    allow_running: bool,
    positionals: Vec<String>,
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                options.config = Some(option_value(args, index, "--config")?);
                index += 2;
            }
            "--data-dir" => {
                options.data_dir = Some(option_value(args, index, "--data-dir")?);
                index += 2;
            }
            "--plugins-dir" => {
                options.plugins_dir = Some(option_value(args, index, "--plugins-dir")?);
                index += 2;
            }
            "--dry-run" => {
                options.dry_run = true;
                index += 1;
            }
            "--yes" | "-y" => {
                options.yes = true;
                index += 1;
            }
            "--overwrite" => {
                options.overwrite = true;
                index += 1;
            }
            "--allow-empty" => {
                options.allow_empty = true;
                index += 1;
            }
            "--allow-running" => {
                options.allow_running = true;
                index += 1;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            value if value.starts_with('-') => {
                return Err(format!("unknown option: {value}\n\n{USAGE}"));
            }
            value => {
                options.positionals.push(value.to_string());
                index += 1;
            }
        }
    }
    Ok(options)
}

fn option_value(args: &[String], index: usize, option: &str) -> Result<String, String> {
    args.get(index + 1)
        .cloned()
        .ok_or_else(|| format!("missing value for {option}"))
}

fn run_backup(args: &[String]) -> Result<(), String> {
    let Some(subcommand) = args.first() else {
        return Err(format!("missing backup subcommand\n\n{USAGE}"));
    };
    match subcommand.as_str() {
        "create" => backup_create(&args[1..]),
        "verify" => backup_verify(&args[1..]),
        "restore" => run_restore(&args[1..]),
        other => Err(format!("unknown backup subcommand: {other}\n\n{USAGE}")),
    }
}

fn backup_create(args: &[String]) -> Result<(), String> {
    let options = parse_options(args)?;
    if options.positionals.len() > 1 {
        return Err(format!(
            "backup create accepts at most one output directory\n\n{USAGE}"
        ));
    }
    if options.dry_run || options.yes || options.overwrite || options.allow_running {
        return Err(format!(
            "backup create does not accept restore options (--dry-run/--yes/--overwrite/--allow-running)\n\n{USAGE}"
        ));
    }
    let output_dir = options
        .positionals
        .first()
        .cloned()
        .unwrap_or_else(|| ".".to_string());

    let config_path = resolve_config_path(options.config.as_deref())?;
    let config = backup::read_config_file(&config_path)?;
    let database_url = resolve_database_url(&config)?;

    if let Some(data_dir) = &options.data_dir {
        let data_dir = Path::new(data_dir);
        if !data_dir.is_dir() {
            return Err(format!(
                "--data-dir '{}' does not exist or is not a directory",
                data_dir.display()
            ));
        }
    }

    let (wal, dead_letter, extensions) = data_artifact_paths(&options, &config);
    let plugins = plugins_artifact(&options, &config);

    let report = backup::create_backup(&backup::BackupOptions {
        config_path,
        wal,
        dead_letter,
        extensions,
        plugins,
        output_dir: PathBuf::from(output_dir),
        database_url,
        allow_empty: options.allow_empty,
    })?;

    println!("Backup created: {}", report.backup_dir.display());
    println!(
        "  files: {} ({} bytes)",
        report.file_count, report.total_size
    );
    println!("  database dump: {}", backup::POSTGRES_DUMP_FILE);
    Ok(())
}

fn backup_verify(args: &[String]) -> Result<(), String> {
    let options = parse_options(args)?;
    if options.config.is_some()
        || options.data_dir.is_some()
        || options.plugins_dir.is_some()
        || options.dry_run
        || options.yes
        || options.overwrite
        || options.allow_empty
        || options.allow_running
    {
        return Err(format!(
            "backup verify does not accept create/restore options\n\n{USAGE}"
        ));
    }
    let [path] = options.positionals.as_slice() else {
        return Err("usage: pmp-admin backup verify <BACKUP_DIR>".to_string());
    };
    let report = backup::verify_backup(path)?;
    println!(
        "Backup valid: {} files, {} bytes, {} manifest entries",
        report.file_count, report.total_size, report.manifest_entries,
    );
    Ok(())
}

fn run_restore(args: &[String]) -> Result<(), String> {
    let options = parse_options(args)?;
    if options.allow_empty {
        return Err("--allow-empty only applies to backup create".to_string());
    }
    let [path] = options.positionals.as_slice() else {
        return Err(format!(
            "usage: pmp-admin backup restore <BACKUP_DIR> [--dry-run] [--yes] [--overwrite] \
             [--allow-running] [--config PATH] [--data-dir DIR] [--plugins-dir DIR]\n\n{USAGE}"
        ));
    };
    let targets = backup::RestoreTargets {
        config_path: resolve_restore_config_target(options.config.as_deref()),
        data_dir: PathBuf::from(
            options
                .data_dir
                .clone()
                .unwrap_or_else(|| backup::DATA_SUBDIR.to_string()),
        ),
        plugins_dir: PathBuf::from(
            options
                .plugins_dir
                .clone()
                .unwrap_or_else(|| backup::PLUGINS_SUBDIR.to_string()),
        ),
    };

    if options.dry_run {
        let plan = backup::plan_restore(path, &targets)?;
        print_restore_plan(&plan);
        let running = if options.allow_running {
            None
        } else {
            running_server()
        };
        if let Some(reason) = running {
            println!(
                "warning: the server appears to be running ({reason}); a real restore is \
                 refused unless --allow-running is passed"
            );
        }
        return Ok(());
    }

    if !options.yes {
        return Err(format!(
            "restore requires --yes to confirm; use --dry-run to inspect the plan first. \
             No files were written.\n\n{USAGE}"
        ));
    }

    let running = if options.allow_running {
        None
    } else {
        running_server()
    };
    if let Some(reason) = running {
        return Err(format!(
            "refusing to restore while the server appears to be running: {reason}. Stop the \
             service first (`systemctl stop {}` for systemd, `docker compose stop` for \
             containers) and re-run, or pass --allow-running. pg_restore --clean drops and \
             recreates live tables.",
            service_name()
        ));
    }

    let database_url = resolve_restore_database_url(&targets.config_path, Path::new(path))?;
    let report = backup::restore_backup(
        path,
        &backup::RestoreOptions {
            targets,
            database_url,
            overwrite: options.overwrite,
        },
    )?;
    println!(
        "Restore complete: {} file(s) restored, PostgreSQL dump applied",
        report.files_restored
    );
    println!(
        "  database restored: {}",
        if report.database_restored {
            "yes"
        } else {
            "no"
        }
    );
    Ok(())
}

fn print_restore_plan(plan: &backup::RestorePlan) {
    println!("Restore plan (dry run) for {}", plan.backup_dir.display());
    println!(
        "  manifest: {} files verified, {} bytes",
        plan.report.file_count, plan.report.total_size
    );
    for entry in &plan.entries {
        match (entry.action, &entry.target) {
            (backup::RestoreAction::Create, Some(target)) => {
                println!("  [create] {} -> {}", entry.source, target.display());
            }
            (backup::RestoreAction::Overwrite, Some(target)) => {
                println!("  [overwrite] {} -> {}", entry.source, target.display());
            }
            (backup::RestoreAction::Manual, _) => {
                println!(
                    "  [manual] {} -> restore with pg_restore against the configured database",
                    entry.source
                );
            }
            (backup::RestoreAction::Metadata, _) => {
                println!(
                    "  [metadata] {} (informational, not restored)",
                    entry.source
                );
            }
            (_, None) => {
                println!("  [skip] {}", entry.source);
            }
        }
    }
    println!(
        "  conflicts: {} existing target(s) would be overwritten",
        plan.conflicts.len()
    );
    println!("dry run: no files written");
}

fn resolve_config_path(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        if !path.is_file() {
            return Err(format!(
                "config file not found: {} (pass an existing --config PATH)",
                path.display()
            ));
        }
        return Ok(path);
    }
    if let Some(path) = env_path(CONFIG_ENV_VAR) {
        if !path.is_file() {
            return Err(format!(
                "config file from {CONFIG_ENV_VAR} not found: {} (pass --config PATH or fix {CONFIG_ENV_VAR})",
                path.display()
            ));
        }
        return Ok(path);
    }
    let local = PathBuf::from(backup::CONFIG_FILE);
    if local.is_file() {
        return Ok(local);
    }
    let system = etc_dir().join(backup::CONFIG_FILE);
    if system.is_file() {
        return Ok(system);
    }
    Err(format!(
        "server config not found: checked ./{} and {}; pass --config PATH or set {}",
        backup::CONFIG_FILE,
        system.display(),
        CONFIG_ENV_VAR
    ))
}

/// Restore targets may not exist yet (disaster recovery on a fresh host), so
/// the same search order picks the first existing config or falls back to the
/// standard system path instead of failing.
fn resolve_restore_config_target(explicit: Option<&str>) -> PathBuf {
    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    if let Some(path) = env_path(CONFIG_ENV_VAR) {
        return path;
    }
    let local = PathBuf::from(backup::CONFIG_FILE);
    if local.is_file() {
        return local;
    }
    etc_dir().join(backup::CONFIG_FILE)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn etc_dir() -> PathBuf {
    env_path(ETC_DIR_ENV_VAR).unwrap_or_else(|| PathBuf::from(DEFAULT_ETC_DIR))
}

fn service_name() -> String {
    std::env::var(SERVICE_NAME_ENV_VAR)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string())
}

/// Best-effort detection of a running server. An active systemd unit or a
/// live user-mode PID file blocks a real restore unless --allow-running is
/// passed; pg_restore --clean would otherwise drop live tables.
fn running_server() -> Option<String> {
    for candidate in pid_file_candidates() {
        if let Some(reason) = pid_file_running(&candidate) {
            return Some(reason);
        }
    }
    let state = systemd_service_state()?;
    match state.as_str() {
        "active" | "activating" | "reloading" => {
            Some(format!("systemd service {} is {}", service_name(), state))
        }
        _ => None,
    }
}

fn pid_file_candidates() -> Vec<PathBuf> {
    if let Some(path) = env_path(PID_FILE_ENV_VAR) {
        return vec![path];
    }
    let mut candidates = Vec::new();
    if let Some(runtime_dir) = env_path("XDG_RUNTIME_DIR") {
        candidates.push(runtime_dir.join("phira-mp-plus.pid"));
    }
    if let Some(home) = env_path("HOME") {
        candidates.push(home.join(".local/state/phira-mp-plus/phira-mp-plus.pid"));
    }
    candidates
}

fn pid_file_running(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let pid = std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| contents.trim().parse::<u32>().ok());
    match pid {
        Some(pid) if process_alive(pid) => Some(format!("PID file {} (pid {pid})", path.display())),
        // A stale PID file must not block recovery forever.
        Some(_) => None,
        None => Some(format!(
            "PID file {} exists but its PID cannot be read",
            path.display()
        )),
    }
}

#[cfg(target_os = "linux")]
fn process_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .map(|status| status.success())
        .unwrap_or(true)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    true
}

fn systemd_service_state() -> Option<String> {
    let service = service_name();
    let output = std::process::Command::new("systemctl")
        .args(["is-active", service.as_str()])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let state = stdout.lines().next().unwrap_or("").trim();
    if state.is_empty() {
        None
    } else {
        Some(state.to_string())
    }
}

fn data_artifact_paths(
    options: &Options,
    config: &backup::ConfigPaths,
) -> (
    backup::ArtifactPath,
    backup::ArtifactPath,
    backup::ArtifactPath,
) {
    if let Some(data_dir) = &options.data_dir {
        // The selected data directory must exist (catch a typo), but its
        // standard files may legitimately be absent on a fresh installation.
        let data_dir = PathBuf::from(data_dir);
        return (
            backup::ArtifactPath::default_layout(data_dir.join(backup::WAL_FILE_NAME)),
            backup::ArtifactPath::default_layout(data_dir.join(backup::DEAD_LETTER_FILE_NAME)),
            backup::ArtifactPath::default_layout(data_dir.join(backup::EXTENSIONS_FILE_NAME)),
        );
    }
    (
        config_artifact(config.wal_path.as_deref(), backup::DEFAULT_WAL_PATH),
        config_artifact(
            config.dead_letter_path.as_deref(),
            backup::DEFAULT_DEAD_LETTER_PATH,
        ),
        config_artifact(
            config.extensions_path.as_deref(),
            backup::DEFAULT_EXTENSIONS_PATH,
        ),
    )
}

/// A path present in server_config.yml is an explicit operator decision and
/// must exist, unless it is exactly the built-in default (the shipped config
/// contains `plugins_dir: plugins`, which must stay fresh-install friendly).
fn config_artifact(configured: Option<&str>, default: &str) -> backup::ArtifactPath {
    match configured {
        Some(path) if path == default => {
            backup::ArtifactPath::default_layout(PathBuf::from(default))
        }
        Some(path) => backup::ArtifactPath::required(PathBuf::from(path)),
        None => backup::ArtifactPath::default_layout(PathBuf::from(default)),
    }
}

fn plugins_artifact(options: &Options, config: &backup::ConfigPaths) -> backup::ArtifactPath {
    let configured = options
        .plugins_dir
        .as_deref()
        .or(config.plugins_dir.as_deref());
    match configured {
        Some(path) if path == backup::DEFAULT_PLUGINS_DIR => {
            backup::ArtifactPath::default_layout(PathBuf::from(path))
        }
        Some(path) => backup::ArtifactPath::required(PathBuf::from(path)),
        None => backup::ArtifactPath::default_layout(PathBuf::from(backup::DEFAULT_PLUGINS_DIR)),
    }
}

fn resolve_database_url(config: &backup::ConfigPaths) -> Result<String, String> {
    let candidate = database_url_from_env()?.or_else(|| {
        config
            .database_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    });
    let Some(database_url) = candidate else {
        return Err(
            "database URL is required for the PostgreSQL dump; set database_url in the config, PM_DATABASE_URL, or PM_DATABASE_URL_FILE"
                .to_string(),
        );
    };
    validate_database_url(&database_url)
}

/// Resolve the database to restore into: environment first, then the current
/// target config (if it exists), then the config inside the backup bundle.
fn resolve_restore_database_url(target_config: &Path, backup_dir: &Path) -> Result<String, String> {
    if let Some(database_url) = database_url_from_env()? {
        return validate_database_url(&database_url);
    }
    let backup_config = backup_dir.join(backup::CONFIG_FILE);
    for candidate in [target_config, backup_config.as_path()] {
        if !candidate.is_file() {
            continue;
        }
        let config = backup::read_config_file(candidate)?;
        if let Some(database_url) = config
            .database_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return validate_database_url(database_url);
        }
    }
    Err(
        "database URL is required for pg_restore; set database_url in the target or backup config, PM_DATABASE_URL, or PM_DATABASE_URL_FILE"
            .to_string(),
    )
}

fn validate_database_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if !value.starts_with("postgres://") && !value.starts_with("postgresql://") {
        return Err("database URL must start with postgres:// or postgresql://".to_string());
    }
    Ok(value.to_string())
}

fn database_url_from_env() -> Result<Option<String>, String> {
    if let Ok(value) = std::env::var("PM_DATABASE_URL") {
        let value = value.trim();
        if !value.is_empty() {
            return Ok(Some(value.to_string()));
        }
    }
    if let Ok(path) = std::env::var("PM_DATABASE_URL_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            let contents = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read PM_DATABASE_URL_FILE '{path}': {e}"))?;
            let contents = contents.trim();
            if !contents.is_empty() {
                return Ok(Some(contents.to_string()));
            }
        }
    }
    Ok(None)
}
