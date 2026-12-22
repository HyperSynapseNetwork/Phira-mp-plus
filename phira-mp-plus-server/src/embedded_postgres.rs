//! Managed local PostgreSQL subprocess ("embedded" mode).
//!
//! Embedded mode is the default database mode: when no explicit external
//! `database_url` (or `PM_DATABASE_URL` / `PM_DATABASE_URL_FILE`) is configured,
//! `pmpd` runs PostgreSQL as a child cluster managed through the system
//! PostgreSQL server binaries (`initdb`, `pg_ctl`, `postgres`, `createdb`)
//! instead of vendoring a PostgreSQL build. No extra crate or `Cargo.lock`
//! change is required: operators either install the distribution's PostgreSQL
//! server package or point `embedded_postgres.binaries_dir` at its `bin`
//! directory (and leave `binaries_dir` unset to resolve from `PATH`). An
//! explicit external `database_url` always takes precedence and leaves the
//! embedded cluster unused; set `embedded_postgres.enabled: false` to require
//! external PostgreSQL explicitly.
//!
//! Safety properties:
//!
//! - The cluster listens on `127.0.0.1` only, with `trust` authentication
//!   scoped to that loopback listener; `database_url` uses `sslmode=disable`
//!   because the local connection does not cross a network boundary.
//! - On Unix the data directory is tightened to `0700`.
//! - `data_dir` must not contain whitespace or quotes because `pg_ctl -o`
//!   forwards the start options as a single argument string.
//! - Startup initializes the cluster on first use, waits for readiness, and
//!   creates the application database; shutdown stops the cluster with
//!   `pg_ctl stop -m fast`. A cluster left running by a crashed process is
//!   reused on the next start.
//! - `Drop` makes a best-effort synchronous stop so early startup failures do
//!   not leave an orphaned postmaster behind.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

/// Default data directory for the managed cluster (relative to the working
/// directory, like other data paths).
pub const DEFAULT_DATA_DIR: &str = "data/postgres";
/// Default loopback port for the managed cluster.
pub const DEFAULT_PORT: u16 = 54329;
/// Default role created by `initdb` and used for the application connection.
pub const DEFAULT_USER: &str = "pmp";
/// Default application database created inside the managed cluster.
pub const DEFAULT_DATABASE: &str = "pmp";
/// Default timeout (seconds) for `initdb` / `pg_ctl` readiness waits.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Configuration for the managed local PostgreSQL subprocess.
///
/// Enabled by default: when `database_url` (and `PM_DATABASE_URL` /
/// `PM_DATABASE_URL_FILE`) is empty, the effective URL is derived from `user`,
/// `port` and `database` on `127.0.0.1`. An explicit external database URL
/// takes precedence over this default; set `enabled: false` together with an
/// external URL to state that preference explicitly, or alone to fail closed
/// when no external URL is configured.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddedPostgresConfig {
    /// Use the managed local PostgreSQL cluster unless an external
    /// `database_url` is configured (default: `true`).
    pub enabled: bool,
    /// Data directory for the managed cluster (created/initialized on first
    /// start). Must not contain whitespace or quotes.
    pub data_dir: String,
    /// Loopback TCP port (`1024..=65535`).
    pub port: u16,
    /// Role created by `initdb` and used by the server connection.
    pub user: String,
    /// Application database created in the managed cluster.
    pub database: String,
    /// Optional directory containing `initdb`/`pg_ctl`/`createdb`; when unset
    /// the binaries are resolved from `PATH`.
    pub binaries_dir: Option<String>,
    /// Timeout (seconds) for `initdb` and `pg_ctl` start/stop waits.
    pub timeout_secs: u64,
}

impl Default for EmbeddedPostgresConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            data_dir: DEFAULT_DATA_DIR.to_string(),
            port: DEFAULT_PORT,
            user: DEFAULT_USER.to_string(),
            database: DEFAULT_DATABASE.to_string(),
            binaries_dir: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl EmbeddedPostgresConfig {
    /// Effective loopback connection URL for the managed cluster.
    pub fn database_url(&self) -> String {
        format!(
            "postgres://{}@127.0.0.1:{}/{}?sslmode=disable",
            self.user, self.port, self.database
        )
    }

    /// Validate the embedded configuration (fail-closed before starting any
    /// process or creating directories).
    pub fn validate(&self) -> Result<(), String> {
        if self.data_dir.trim().is_empty() {
            return Err("embedded_postgres.data_dir 不能为空".to_string());
        }
        if self
            .data_dir
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '\'' || ch == '"')
        {
            return Err(
                "embedded_postgres.data_dir 不能包含空白、单引号或双引号（pg_ctl 选项以单个参数字符串传递）"
                    .to_string(),
            );
        }
        if self.port < 1024 {
            return Err("embedded_postgres.port 必须在 1024..=65535 范围内".to_string());
        }
        if !is_pg_identifier(&self.user) {
            return Err(
                "embedded_postgres.user 必须匹配 [A-Za-z_][A-Za-z0-9_]* 且不超过 63 个字符"
                    .to_string(),
            );
        }
        if !is_pg_identifier(&self.database) {
            return Err(
                "embedded_postgres.database 必须匹配 [A-Za-z_][A-Za-z0-9_]* 且不超过 63 个字符"
                    .to_string(),
            );
        }
        if !(1..=300).contains(&self.timeout_secs) {
            return Err("embedded_postgres.timeout_secs 必须在 1..=300 范围内".to_string());
        }
        if self
            .binaries_dir
            .as_deref()
            .is_some_and(|dir| dir.trim().is_empty())
        {
            return Err(
                "embedded_postgres.binaries_dir 不能是空字符串；不设置时从 PATH 查找".to_string(),
            );
        }
        Ok(())
    }
}

fn is_pg_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if value.len() > 63 || !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

#[derive(Debug, Clone)]
struct PgBinaries {
    initdb: PathBuf,
    pg_ctl: PathBuf,
    createdb: PathBuf,
}

impl PgBinaries {
    async fn resolve(config: &EmbeddedPostgresConfig) -> Result<Self, String> {
        let configured_dir = match config
            .binaries_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        {
            Some(dir) => Some(absolutize(Path::new(dir))?),
            None => None,
        };
        let binaries = Self {
            initdb: binary_path(configured_dir.as_deref(), "initdb"),
            pg_ctl: binary_path(configured_dir.as_deref(), "pg_ctl"),
            createdb: binary_path(configured_dir.as_deref(), "createdb"),
        };
        for (label, path) in [
            ("initdb", &binaries.initdb),
            ("pg_ctl", &binaries.pg_ctl),
            ("createdb", &binaries.createdb),
        ] {
            check_binary(path, label).await?;
        }
        Ok(binaries)
    }
}

fn binary_path(binaries_dir: Option<&Path>, name: &str) -> PathBuf {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    match binaries_dir {
        Some(dir) => dir.join(file),
        None => PathBuf::from(file),
    }
}

async fn check_binary(path: &Path, label: &str) -> Result<(), String> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "PostgreSQL {label} not found at {}; install PostgreSQL server binaries or set embedded_postgres.binaries_dir",
                    path.display()
                )
            } else {
                format!(
                    "failed to run PostgreSQL {label} ({}): {error}",
                    path.display()
                )
            }
        })?;
    if !output.status.success() {
        return Err(format!(
            "PostgreSQL {label} --version failed at {}: {}",
            path.display(),
            tail(String::from_utf8_lossy(&output.stderr).trim(), 400)
        ));
    }
    Ok(())
}

fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| format!("resolve path {}: {error}", path.display()))
    }
}

/// A running managed PostgreSQL cluster. Dropping the value performs a
/// best-effort synchronous stop.
#[derive(Debug)]
pub struct EmbeddedPostgres {
    config: EmbeddedPostgresConfig,
    data_dir: PathBuf,
    binaries: PgBinaries,
    log_path: PathBuf,
    stopped: AtomicBool,
}

impl EmbeddedPostgres {
    /// Initialize (first run) and start the managed cluster, wait until it
    /// accepts loopback connections and ensure the application database exists.
    pub async fn start(config: &EmbeddedPostgresConfig) -> Result<Self, String> {
        config.validate()?;
        if running_as_root() {
            return Err(
                "embedded PostgreSQL cannot run as root (PostgreSQL server refuses to start as root); run pmpd as an unprivileged user or use an external database_url"
                    .to_string(),
            );
        }
        let binaries = PgBinaries::resolve(config).await?;
        let data_dir = absolutize(Path::new(&config.data_dir))?;
        tokio::fs::create_dir_all(&data_dir)
            .await
            .map_err(|error| {
                format!(
                    "create embedded PostgreSQL data dir {}: {error}",
                    data_dir.display()
                )
            })?;
        harden_data_dir(&data_dir)?;
        let log_path = data_dir.join("pmpd-postgres.log");
        let data_dir_arg = data_dir.to_string_lossy().to_string();
        let log_arg = log_path.to_string_lossy().to_string();

        if !data_dir.join("PG_VERSION").is_file() {
            info!(
                data_dir = %data_dir.display(),
                "initializing embedded PostgreSQL cluster"
            );
            run_step(
                "initdb",
                &binaries.initdb,
                &[
                    "-D",
                    data_dir_arg.as_str(),
                    "-U",
                    config.user.as_str(),
                    "--auth=trust",
                    "--encoding=UTF8",
                    "--no-locale",
                ],
                config.timeout_secs,
                None,
            )
            .await?;
            harden_data_dir(&data_dir)?;
        }

        if pg_ctl_status(&binaries, &data_dir).await? {
            info!(
                data_dir = %data_dir.display(),
                "embedded PostgreSQL is already running; reusing it"
            );
        } else {
            let timeout_arg = config.timeout_secs.to_string();
            #[cfg(unix)]
            let postgres_options = format!("-p {} -h 127.0.0.1 -k {data_dir_arg}", config.port);
            #[cfg(not(unix))]
            let postgres_options = format!("-p {} -h 127.0.0.1", config.port);
            run_step(
                "pg_ctl start",
                &binaries.pg_ctl,
                &[
                    "-D",
                    data_dir_arg.as_str(),
                    "-l",
                    log_arg.as_str(),
                    "-o",
                    postgres_options.as_str(),
                    "-w",
                    "-t",
                    timeout_arg.as_str(),
                    "start",
                ],
                config.timeout_secs + 15,
                Some(&log_path),
            )
            .await?;
        }

        if let Err(error) = wait_for_tcp(config.port, config.timeout_secs).await {
            let log_tail = read_log_tail(&log_path).await;
            return Err(if log_tail.is_empty() {
                error
            } else {
                format!("{error}; log tail: {log_tail}")
            });
        }
        ensure_database(&binaries, config, &log_path).await?;
        info!(
            port = config.port,
            database = %config.database,
            data_dir = %data_dir.display(),
            "embedded PostgreSQL is ready"
        );
        Ok(Self {
            config: config.clone(),
            data_dir,
            binaries,
            log_path,
            stopped: AtomicBool::new(false),
        })
    }

    /// Effective loopback connection URL for the managed cluster.
    pub fn database_url(&self) -> String {
        self.config.database_url()
    }

    /// Configured stop/start timeout in seconds.
    pub fn timeout_secs(&self) -> u64 {
        self.config.timeout_secs
    }

    /// Stop the managed cluster (`pg_ctl stop -m fast`). Idempotent.
    pub async fn stop(&mut self) -> Result<(), String> {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let data_dir_arg = self.data_dir.to_string_lossy().to_string();
        match pg_ctl_status(&self.binaries, &self.data_dir).await {
            Ok(false) => {
                info!("embedded PostgreSQL is already stopped");
                return Ok(());
            }
            Ok(true) => {}
            Err(error) => {
                return Err(format!(
                    "cannot determine embedded PostgreSQL status before stop: {error}"
                ));
            }
        }
        let timeout_arg = self.config.timeout_secs.to_string();
        let result = run_step(
            "pg_ctl stop",
            &self.binaries.pg_ctl,
            &[
                "-D",
                data_dir_arg.as_str(),
                "-m",
                "fast",
                "-w",
                "-t",
                timeout_arg.as_str(),
                "stop",
            ],
            self.config.timeout_secs + 15,
            Some(&self.log_path),
        )
        .await;
        match result {
            Ok(()) => {
                info!(port = self.config.port, "embedded PostgreSQL stopped");
                Ok(())
            }
            Err(error) => match pg_ctl_status(&self.binaries, &self.data_dir).await {
                Ok(false) => {
                    info!("embedded PostgreSQL stopped despite pg_ctl error");
                    Ok(())
                }
                Ok(true) => Err(error),
                Err(status_error) => {
                    Err(format!("{error}; status re-check failed: {status_error}"))
                }
            },
        }
    }
}

impl Drop for EmbeddedPostgres {
    fn drop(&mut self) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        warn!("embedded PostgreSQL still running during drop; stopping it");
        let _ = std::process::Command::new(&self.binaries.pg_ctl)
            .arg("-D")
            .arg(&self.data_dir)
            .args(["-m", "fast", "-w", "-t", "15", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        self.stopped.store(true, Ordering::Release);
    }
}

async fn pg_ctl_status(binaries: &PgBinaries, data_dir: &Path) -> Result<bool, String> {
    let output = Command::new(&binaries.pg_ctl)
        .arg("-D")
        .arg(data_dir)
        .arg("status")
        .output()
        .await
        .map_err(|error| format!("failed to run pg_ctl status: {error}"))?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(3) => Ok(false),
        _ => Err(format!(
            "pg_ctl status failed with {}: {}",
            describe_status(&output.status),
            tail(String::from_utf8_lossy(&output.stderr).trim(), 600)
        )),
    }
}

async fn wait_for_tcp(port: u16, timeout_secs: u64) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        let connected = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await;
        if matches!(connected, Ok(Ok(_))) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "embedded PostgreSQL did not accept TCP connections on 127.0.0.1:{port} within {timeout_secs}s"
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn ensure_database(
    binaries: &PgBinaries,
    config: &EmbeddedPostgresConfig,
    log_path: &Path,
) -> Result<(), String> {
    if config.database == "postgres" {
        return Ok(());
    }
    let port_arg = config.port.to_string();
    let timeout = Duration::from_secs(config.timeout_secs.clamp(1, 60));
    let output = match tokio::time::timeout(
        timeout,
        Command::new(&binaries.createdb)
            .args([
                "-h",
                "127.0.0.1",
                "-p",
                port_arg.as_str(),
                "-U",
                config.user.as_str(),
                "-w",
                config.database.as_str(),
            ])
            .output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("createdb failed to start: {error}")),
        Err(_) => {
            return Err(format!("createdb timed out after {}s", config.timeout_secs));
        }
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.to_ascii_lowercase().contains("already exists") {
        return Ok(());
    }
    let mut detail = format!("createdb failed with {}", describe_status(&output.status));
    if !stderr.trim().is_empty() {
        detail.push_str(&format!(": {}", tail(stderr.trim(), 800)));
    }
    let log_tail = read_log_tail(log_path).await;
    if !log_tail.is_empty() {
        detail.push_str(&format!("; log tail: {log_tail}"));
    }
    Err(detail)
}

async fn run_step(
    label: &str,
    program: &Path,
    args: &[&str],
    timeout_secs: u64,
    log_path: Option<&Path>,
) -> Result<(), String> {
    let output = match tokio::time::timeout(
        Duration::from_secs(timeout_secs.max(1)),
        Command::new(program).args(args).output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return Err(format!(
                "{label} failed to start ({}): {error}",
                program.display()
            ));
        }
        Err(_) => return Err(format!("{label} timed out after {timeout_secs}s")),
    };
    if output.status.success() {
        return Ok(());
    }
    let mut detail = format!("{label} failed with {}", describe_status(&output.status));
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        detail.push_str(&format!(": {}", tail(stderr.trim(), 1200)));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.trim().is_empty() {
        detail.push_str(&format!("; stdout: {}", tail(stdout.trim(), 600)));
    }
    if let Some(log_path) = log_path {
        let log_tail = read_log_tail(log_path).await;
        if !log_tail.is_empty() {
            detail.push_str(&format!("; log tail: {log_tail}"));
        }
    }
    Err(detail)
}

async fn read_log_tail(log_path: &Path) -> String {
    match tokio::fs::read_to_string(log_path).await {
        Ok(content) => tail(content.trim(), 1200),
        Err(_) => String::new(),
    }
}

fn describe_status(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "termination by signal".to_string(),
    }
}

fn tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_string()
    } else {
        chars[chars.len() - max_chars..].iter().collect()
    }
}

#[cfg(unix)]
fn running_as_root() -> bool {
    // SAFETY: `geteuid` has no preconditions and does not touch memory.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn running_as_root() -> bool {
    false
}

#[cfg(unix)]
fn harden_data_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|error| {
        format!(
            "set permissions 0700 on embedded PostgreSQL data dir {}: {error}",
            path.display()
        )
    })
}

#[cfg(not(unix))]
fn harden_data_dir(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_enabled_and_build_loopback_url() {
        let config = EmbeddedPostgresConfig::default();
        assert!(config.enabled);
        assert_eq!(config.data_dir, "data/postgres");
        assert_eq!(config.port, 54329);
        assert_eq!(config.user, "pmp");
        assert_eq!(config.database, "pmp");
        assert!(config.validate().is_ok());
        assert_eq!(
            config.database_url(),
            "postgres://pmp@127.0.0.1:54329/pmp?sslmode=disable"
        );
    }

    #[test]
    fn validation_rejects_unsafe_embedded_settings() {
        let mut config = EmbeddedPostgresConfig::default();
        config.data_dir = "data with space".to_string();
        assert!(config.validate().is_err());
        config.data_dir = "data/postgres'".to_string();
        assert!(config.validate().is_err());

        let mut config = EmbeddedPostgresConfig::default();
        config.port = 543;
        assert!(config.validate().is_err());

        let mut config = EmbeddedPostgresConfig::default();
        config.user = "pmp;drop".to_string();
        assert!(config.validate().is_err());

        let mut config = EmbeddedPostgresConfig::default();
        config.database = "pmp-db".to_string();
        assert!(config.validate().is_err());

        let mut config = EmbeddedPostgresConfig::default();
        config.timeout_secs = 0;
        assert!(config.validate().is_err());

        let mut config = EmbeddedPostgresConfig::default();
        config.binaries_dir = Some("   ".to_string());
        assert!(config.validate().is_err());
    }

    #[test]
    fn binary_paths_use_configured_dir_or_path_lookup() {
        let from_path = binary_path(None, "pg_ctl");
        assert_eq!(
            from_path,
            PathBuf::from(if cfg!(windows) {
                "pg_ctl.exe"
            } else {
                "pg_ctl"
            })
        );
        let from_dir = binary_path(Some(Path::new("/opt/pg/bin")), "initdb");
        assert_eq!(
            from_dir,
            Path::new("/opt/pg/bin").join(if cfg!(windows) {
                "initdb.exe"
            } else {
                "initdb"
            })
        );
    }

    #[test]
    fn tail_keeps_the_end_of_long_output() {
        assert_eq!(tail("short", 10), "short");
        assert_eq!(tail("0123456789", 4), "6789");
        assert_eq!(tail("", 4), "");
    }
}
