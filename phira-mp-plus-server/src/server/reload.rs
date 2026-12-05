//! Hot-reload pipeline shared by the CLI `config reload` command and the
//! OpenUDS `server.config_reload` action.
//!
//! Both entry points used to carry their own copy of the reload logic, with
//! different failure semantics (the CLI failed with "busy" on `try_write`, the
//! OpenUDS action blocked on `write().await`) and different admin-list
//! handling. Keeping one implementation makes the two surfaces behave the
//! same: parse + normalize + validate first, then apply atomically under the
//! async write locks.
//!
//! Only fields that are actually consumed from [`LiveConfig`] are hot-applied:
//!
//! - `chat_enabled` / `phira_api_endpoint`
//! - `monitors` (including the monitor join whitelist in `session_room`)
//! - `connection_rate_limit` / `connection_rate_window`
//! - `auto_update.*` (the checker re-reads `LiveConfig` every cycle; the
//!   `auto_update_enabled` AtomicBool mirror is kept in sync for the CLI
//!   status view)
//! - `admin_phira_ids` (falls back to the persisted JSON mirror when the YAML
//!   list is empty, so a reload does not wipe dynamically managed admins)
//!
//! Everything else (ports, directories, database, persistence/runtime policy)
//! still requires a restart.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::RwLock;

use super::config::{LiveConfig, PlusConfig};
use super::state::PlusServerState;
use crate::rate_limiter::ConnectionRateLimiter;

/// Persisted admin-id mirror managed by `server_query`.
const ADMIN_IDS_PATH: &str = "data/admin-phira-ids.json";

/// Values derived from the on-disk YAML that can be applied without a restart.
#[derive(Debug)]
pub struct ReloadCandidate {
    /// Hot-reloadable subset extracted from the validated YAML.
    pub live: LiveConfig,
    /// Replacement admin set, or `None` to keep the current runtime set.
    pub admin_ids: Option<HashSet<i32>>,
}

/// Where an applied candidate lands. Borrowed so tests can drive the same
/// pipeline with standalone locks instead of a full server.
pub struct ReloadTarget<'a> {
    pub live_config: &'a RwLock<LiveConfig>,
    pub admin_ids: &'a RwLock<HashSet<i32>>,
    pub auto_update_enabled: &'a AtomicBool,
    pub connection_limiter: &'a ConnectionRateLimiter,
}

/// Human-readable result of a successful reload.
#[derive(Debug, Clone)]
pub struct ReloadSummary {
    pub path: String,
    pub monitors_count: usize,
    pub chat_enabled: bool,
    pub auto_update_enabled: bool,
    pub admin_ids_updated: bool,
    pub connection_rate_limit: u32,
    pub connection_rate_window: u32,
}

/// Read, parse, normalize and validate the YAML referenced by `current`.
///
/// Nothing is mutated here: any failure returns before the runtime state is
/// touched, so the previous configuration stays active (fail-closed).
pub fn load_candidate(current: &PlusConfig) -> Result<ReloadCandidate, String> {
    let path = Path::new(&current.config_path);
    let content = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "读取配置文件失败 {}: {e}（请检查路径与运行用户读权限）",
            path.display()
        )
    })?;
    let mut config: PlusConfig = serde_yaml::from_str(&content)
        .map_err(|e| format!("解析配置文件失败 {}: {e}", path.display()))?;
    config.config_path = current.config_path.clone();
    // Explicit `--monitor` always outranks YAML (same priority as startup).
    if let Some(monitors) = current.cli_monitors_override.clone() {
        config.monitors = monitors.clone();
        config.cli_monitors_override = Some(monitors);
    }
    config
        .normalize()
        .map_err(|e| format!("配置规范化失败: {e}"))?;
    config
        .validate()
        .map_err(|e| format!("配置校验失败: {e}"))?;

    let admin_ids = if config.admin_phira_ids.is_empty() {
        read_persisted_admin_ids()?
    } else {
        Some(
            config
                .admin_phira_ids
                .iter()
                .copied()
                .filter(|id| *id > 0)
                .collect(),
        )
    };

    Ok(ReloadCandidate {
        live: LiveConfig::from_full(&config),
        admin_ids,
    })
}

fn read_persisted_admin_ids() -> Result<Option<HashSet<i32>>, String> {
    let path = Path::new(ADMIN_IDS_PATH);
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取持久化管理员列表失败 {}: {e}", path.display()))?;
    let ids = serde_json::from_str::<Vec<i32>>(&raw)
        .map_err(|e| format!("解析持久化管理员列表失败 {}: {e}", path.display()))?;
    Ok(Some(ids.into_iter().filter(|id| *id > 0).collect()))
}

/// Apply a validated candidate to the live holders.
///
/// The `live_config` write lock is taken first and released before touching
/// `admin_ids`, so the lock order is always `live_config` -> `admin_ids`.
/// Callers must use this same order when they hold both.
pub async fn apply(target: ReloadTarget<'_>, candidate: ReloadCandidate) -> ReloadSummary {
    let ReloadCandidate { live, admin_ids } = candidate;
    target
        .connection_limiter
        .update(live.connection_rate_limit, live.connection_rate_window);
    let summary = ReloadSummary {
        path: String::new(),
        monitors_count: live.monitors.len(),
        chat_enabled: live.chat_enabled,
        auto_update_enabled: live.auto_update.enabled,
        admin_ids_updated: admin_ids.is_some(),
        connection_rate_limit: live.connection_rate_limit,
        connection_rate_window: live.connection_rate_window,
    };
    // Mirror the YAML switch for readers that only see the AtomicBool.
    target
        .auto_update_enabled
        .store(live.auto_update.enabled, Ordering::Release);
    {
        let mut live_guard = target.live_config.write().await;
        *live_guard = live;
    }
    if let Some(ids) = admin_ids {
        *target.admin_ids.write().await = ids;
    }
    summary
}

/// Reload `state` from the YAML path recorded at startup.
///
/// This is the single implementation behind both `config reload` (CLI) and
/// `server.config_reload` (OpenUDS).
pub async fn reload_from_disk(state: &PlusServerState) -> Result<ReloadSummary, String> {
    let candidate = load_candidate(&state.config)?;
    let target = ReloadTarget {
        live_config: &state.live_config,
        admin_ids: &state.admin_ids,
        auto_update_enabled: &state.auto_update_enabled,
        connection_limiter: &state.connection_limiter,
    };
    let mut summary = apply(target, candidate).await;
    summary.path = state.config.config_path.clone();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::AutoUpdateConfig;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pmp-reload-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn base_config(path: &Path) -> PlusConfig {
        PlusConfig {
            config_path: path.to_string_lossy().to_string(),
            database_url: "postgres://pmp:pmp@localhost/pmp_test".to_string(),
            ..PlusConfig::default()
        }
    }

    fn write_yaml(dir: &Path, monitors: &[i32], auto_update: bool, rate_limit: u32) -> PathBuf {
        let path = dir.join("server_config.yml");
        let content = format!(
            r#"database_url: "postgres://pmp:pmp@localhost/pmp_test"
monitors: {monitors:?}
connection_rate_limit: {rate_limit}
connection_rate_window: 7
auto_update:
  enabled: {auto_update}
  check_interval_secs: 120
"#
        );
        std::fs::write(&path, content).expect("write yaml");
        path
    }

    fn holders() -> (
        RwLock<LiveConfig>,
        RwLock<HashSet<i32>>,
        AtomicBool,
        ConnectionRateLimiter,
    ) {
        (
            RwLock::new(LiveConfig::default()),
            RwLock::new(HashSet::new()),
            AtomicBool::new(false),
            ConnectionRateLimiter::new(30, 10),
        )
    }

    #[tokio::test]
    async fn reload_applies_monitors_auto_update_and_rate_limit() {
        let dir = temp_dir("apply");
        let path = write_yaml(&dir, &[7, 9], true, 42);
        let current = base_config(&path);
        let candidate = load_candidate(&current).expect("candidate");
        assert_eq!(candidate.live.monitors, vec![7, 9]);

        let (live, admins, auto, limiter) = holders();
        let summary = apply(
            ReloadTarget {
                live_config: &live,
                admin_ids: &admins,
                auto_update_enabled: &auto,
                connection_limiter: &limiter,
            },
            candidate,
        )
        .await;

        assert_eq!(summary.monitors_count, 2);
        assert!(summary.auto_update_enabled);
        assert_eq!(summary.connection_rate_limit, 42);
        assert!(
            auto.load(Ordering::Acquire),
            "checker mirror must follow YAML"
        );
        let live = live.read().await;
        assert_eq!(live.monitors, vec![7, 9]);
        assert_eq!(live.connection_rate_window, 7);
        assert!(live.auto_update.enabled);
        // The checker reads this exact snapshot every cycle.
        let settings = crate::auto_update::checker_settings(&*live);
        assert!(settings.enabled);
        assert_eq!(settings.interval_secs, 120);
    }

    #[tokio::test]
    async fn second_reload_turns_auto_update_off_without_restart() {
        let dir = temp_dir("toggle");
        let path = write_yaml(&dir, &[], true, 30);
        let current = base_config(&path);
        let (live, admins, auto, limiter) = holders();

        let first = load_candidate(&current).expect("candidate on");
        apply(
            ReloadTarget {
                live_config: &live,
                admin_ids: &admins,
                auto_update_enabled: &auto,
                connection_limiter: &limiter,
            },
            first,
        )
        .await;
        assert!(crate::auto_update::checker_settings(&*live.read().await).enabled);

        write_yaml(&dir, &[], false, 30);
        let second = load_candidate(&current).expect("candidate off");
        apply(
            ReloadTarget {
                live_config: &live,
                admin_ids: &admins,
                auto_update_enabled: &auto,
                connection_limiter: &limiter,
            },
            second,
        )
        .await;

        assert!(!auto.load(Ordering::Acquire));
        assert!(!crate::auto_update::checker_settings(&*live.read().await).enabled);
    }

    #[tokio::test]
    async fn invalid_yaml_keeps_previous_live_config() {
        let dir = temp_dir("invalid");
        let path = write_yaml(&dir, &[3], true, 30);
        let current = base_config(&path);
        let (live, admins, auto, limiter) = holders();
        {
            let mut guard = live.write().await;
            guard.monitors = vec![1];
            guard.auto_update = AutoUpdateConfig {
                enabled: true,
                ..AutoUpdateConfig::default()
            };
        }
        auto.store(true, Ordering::Release);

        std::fs::write(&path, "monitors: [oops\n").expect("corrupt yaml");
        let err = load_candidate(&current).expect_err("invalid yaml must fail");
        assert!(err.contains("解析配置文件失败"), "unexpected error: {err}");

        // Fail-closed: nothing was applied.
        assert_eq!(live.read().await.monitors, vec![1]);
        assert!(auto.load(Ordering::Acquire));
        assert!(admins.read().await.is_empty());
        for _ in 0..30 {
            assert!(limiter.check("unchanged-after-failed-reload"));
        }
        assert!(
            !limiter.check("unchanged-after-failed-reload"),
            "candidate validation failure must not update the limiter"
        );
    }

    #[tokio::test]
    async fn cli_monitor_override_survives_reload() {
        let dir = temp_dir("override");
        let path = write_yaml(&dir, &[7], true, 30);
        let mut current = base_config(&path);
        current.cli_monitors_override = Some(vec![11]);
        let candidate = load_candidate(&current).expect("candidate");
        assert_eq!(
            candidate.live.monitors,
            vec![11],
            "explicit --monitor outranks YAML on reload"
        );
    }

    #[tokio::test]
    async fn admin_ids_from_yaml_replace_runtime_set() {
        let dir = temp_dir("admins");
        let path = dir.join("server_config.yml");
        std::fs::write(
            &path,
            r#"database_url: "postgres://pmp:pmp@localhost/pmp_test"
admin_phira_ids: [5, -1, 6]
"#,
        )
        .expect("write yaml");
        let current = base_config(&path);
        let candidate = load_candidate(&current).expect("candidate");
        let ids = candidate.admin_ids.expect("yaml admins");
        assert_eq!(ids, HashSet::from([5, 6]));
    }

    #[tokio::test]
    async fn missing_yaml_does_not_touch_runtime_state() {
        let dir = temp_dir("missing");
        let current = base_config(&dir.join("nope.yml"));
        let err = load_candidate(&current).expect_err("missing file must fail");
        assert!(err.contains("读取配置文件失败"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn reload_monitors_whitelists_normal_monitor_join() {
        use crate::session::SessionCategory;
        use crate::session_room::{resolve_monitor_role, MonitorAdmissionError};

        let dir = temp_dir("monitor-join");
        let (live, admins, auto, limiter) = holders();
        assert_eq!(
            resolve_monitor_role(
                SessionCategory::Normal,
                true,
                live.read().await.monitors.contains(&7)
            ),
            Err(MonitorAdmissionError::MonitorRequiresDedicatedAuth),
            "a fresh server has an empty monitor whitelist"
        );

        let path = write_yaml(&dir, &[7], false, 30);
        let current = base_config(&path);
        let candidate = load_candidate(&current).expect("candidate");
        apply(
            ReloadTarget {
                live_config: &live,
                admin_ids: &admins,
                auto_update_enabled: &auto,
                connection_limiter: &limiter,
            },
            candidate,
        )
        .await;

        let whitelisted = live.read().await.monitors.contains(&7);
        assert!(whitelisted);
        assert_eq!(
            resolve_monitor_role(SessionCategory::Normal, true, whitelisted),
            Ok(true),
            "reloaded whitelist must admit the official phira-monitor join"
        );
    }
}
