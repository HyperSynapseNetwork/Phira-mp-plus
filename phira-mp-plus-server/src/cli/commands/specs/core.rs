//! Core command specifications: help, exit, status, config reload, check-config, doctor.
//!
//! These are the day-to-day administrative commands.

use crate::command_registry::{CommandArgSpec, CommandSpec};
use std::sync::Arc;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec::new("help", "core", "显示命令帮助。", "help [command]")
            .arg(CommandArgSpec::optional("command", "要查看详情的命令名"))
            .example("help")
            .example("help room list")
            .example("help group rooms")
            .example("help all")
            .example("help groups"),
        CommandSpec::new("exit", "core", "关闭服务器。", "exit").example("exit"),
        CommandSpec::new(
            "version",
            "core",
            "显示服务器版本号与六轴版本。",
            "version [--json]",
        )
        .arg(CommandArgSpec::optional("--json", "输出机器可读 JSON"))
        .example("version")
        .example("version --json")
        .handler(Arc::new(|_state, args| {
            let json = args.iter().any(|arg| *arg == "--json" || *arg == "json");
            Box::pin(async move {
                if json {
                    return vec![crate::version_info::VERSIONING_JSON.trim().to_string()];
                }
                let mut lines = vec![format!("  ◆ PMP v{}", env!("CARGO_PKG_VERSION"))];
                for (axis, value) in crate::version_info::axes() {
                    lines.push(format!("  ◆ {axis}: {value}"));
                }
                lines
            })
        })),
        CommandSpec::new(
            "config reload",
            "runtime",
            "重新加载启动时指定的 YAML 并热更新运行时配置。",
            "config reload",
        )
        .handler(Arc::new(|state, _args| {
            let state = Arc::clone(state);
            Box::pin(async move {
                let path = std::path::Path::new(&state.config.config_path);
                let content = match std::fs::read_to_string(path) {
                    Ok(c) => c,
                    Err(e) => return vec![format!("  ✗ 读取配置文件失败: {e}")],
                };
                let mut config: crate::server::PlusConfig = match serde_yaml::from_str(&content) {
                    Ok(c) => c,
                    Err(e) => return vec![format!("  ✗ 解析配置文件失败: {e}")],
                };
                config.config_path = state.config.config_path.clone();
                if let Some(monitors) = state.config.cli_monitors_override.clone() {
                    config.monitors = monitors.clone();
                    config.cli_monitors_override = Some(monitors);
                }
                if let Err(e) = config.normalize().and_then(|_| config.validate()) {
                    return vec![format!("  ✗ 配置校验失败: {e}")];
                }

                let admin_update = if !config.admin_phira_ids.is_empty() {
                    Some(
                        config
                            .admin_phira_ids
                            .iter()
                            .copied()
                            .filter(|id| *id > 0)
                            .collect::<std::collections::HashSet<_>>(),
                    )
                } else {
                    let admin_path = std::path::Path::new("data/admin-phira-ids.json");
                    if admin_path.exists() {
                        let raw = match std::fs::read_to_string(admin_path) {
                            Ok(raw) => raw,
                            Err(e) => return vec![format!("  ✗ 读取持久化管理员列表失败: {e}")],
                        };
                        let ids = match serde_json::from_str::<Vec<i32>>(&raw) {
                            Ok(ids) => ids,
                            Err(e) => return vec![format!("  ✗ 解析持久化管理员列表失败: {e}")],
                        };
                        Some(ids.into_iter().filter(|id| *id > 0).collect())
                    } else {
                        None
                    }
                };

                let live = crate::server::LiveConfig::from_full(&config);
                // Keep connection rate limiting in sync with hot-reloaded config.
                state
                    .connection_limiter
                    .update(live.connection_rate_limit, live.connection_rate_window);
                let mut live_guard = match state.live_config.try_write() {
                    Ok(guard) => guard,
                    Err(_) => return vec!["  ✗ 运行时配置正在被占用，请重试".to_string()],
                };
                let admin_guard = if admin_update.is_some() {
                    match state.admin_ids.try_write() {
                        Ok(guard) => Some(guard),
                        Err(_) => return vec!["  ✗ 管理员列表正在被占用，请重试".to_string()],
                    }
                } else {
                    None
                };

                *live_guard = live;
                if let (Some(mut guard), Some(ids)) = (admin_guard, admin_update) {
                    *guard = ids;
                }

                vec![
                    format!("  ✓ 已从 {} 重新加载配置", path.display()),
                    "  ▸ 已热更新：chat_enabled、monitors；显式管理员同步更新".to_string(),
                    "  ▸ CLI monitor 覆盖及未在 YAML/持久化文件中声明的动态状态保持不变"
                        .to_string(),
                    "  ▸ 端口、目录、数据库、限流和 Runtime 策略仍需重启生效".to_string(),
                ]
            })
        })),
        CommandSpec::new(
            "check-config",
            "core",
            "验证当前加载的配置并显示脱敏摘要。",
            "check-config",
        )
        .handler(Arc::new(|state, _args| {
            let state = Arc::clone(state);
            Box::pin(async move {
                let mut lines = vec![format!(
                    "  ◆ 服务端: {} v{}",
                    env!("CARGO_PKG_NAME"),
                    env!("CARGO_PKG_VERSION")
                )];
                lines.push(format!("  ◆ TCP 端口: {}", state.config.port));
                lines.push(format!(
                    "  ◆ HTTP: {}:{}",
                    state.config.http_bind_address, state.config.http_port
                ));
                lines.push(format!(
                    "  ◆ 数据库: {}",
                    redact_database_url(&state.config.database_url)
                ));
                lines.push(format!("  ◆ 插件目录: {}", state.config.plugins_dir));
                lines.push(format!("  ◆ 最大会话: {}", state.config.max_sessions));
                lines.push(format!(
                    "  ◆ 最大房间: {}",
                    state
                        .config
                        .max_rooms
                        .map(|v| v.to_string())
                        .unwrap_or("无限制".into())
                ));
                lines.push(format!(
                    "  ◆ 保留策略表: {}",
                    state.config.table_retention.len()
                ));
                lines.push(format!("  ◆ profile: {:?}", state.config.profile));
                if !state.config.database_url.is_empty() {
                    let db_status = crate::internal_hooks::DB
                        .get()
                        .map(|_db| "已连接")
                        .unwrap_or("不可用");
                    lines.push(format!("  ◆ 数据库状态: {db_status}"));
                }
                let sessions = state.sessions.try_read().map(|s| s.len()).unwrap_or(0);
                let rooms = state.rooms.try_read().map(|r| r.len()).unwrap_or(0);
                lines.push(format!("  ◆ 活跃会话: {sessions}"));
                lines.push(format!("  ◆ 活跃房间: {rooms}"));
                lines
            })
        })),
        CommandSpec::new(
            "roomcreation",
            "core",
            "开关玩家建房功能（无参数显示状态）。",
            "roomcreation [on|off]",
        )
        .handler(Arc::new(|state, args| {
            let state = Arc::clone(state);
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            Box::pin(async move {
                let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                match arg_refs.first().copied() {
                    Some("on" | "enable" | "1") => {
                        crate::cli::with_cli(&state, |h| {
                            Box::pin(async move { h.toggle_room_creation(true).await })
                        })
                        .await
                    }
                    Some("off" | "disable" | "0") => {
                        crate::cli::with_cli(&state, |h| {
                            Box::pin(async move { h.toggle_room_creation(false).await })
                        })
                        .await
                    }
                    _ => {
                        let enabled = state
                            .room_creation_enabled
                            .load(std::sync::atomic::Ordering::Acquire);
                        vec![format!(
                            "  ◆ 玩家建房：{}",
                            if enabled { "已开启" } else { "已关闭" }
                        )]
                    }
                }
            })
        })),
        CommandSpec::new(
            "connections",
            "core",
            "开关新用户连接（重连不算，运维维护时防止新玩家进入）。",
            "connections [on|off]",
        )
        .advanced()
        .handler(Arc::new(|state, args| {
            let state = Arc::clone(state);
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            Box::pin(async move {
                let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                use std::sync::atomic::Ordering;
                match arg_refs.first().copied() {
                    Some("on" | "enable" | "1") => {
                        state.accept_new_connections.store(true, Ordering::Release);
                        vec!["  ✓ 新用户连接已开启".to_string()]
                    }
                    Some("off" | "disable" | "0") => {
                        state.accept_new_connections.store(false, Ordering::Release);
                        vec!["  ✓ 新用户连接已关闭（已连接用户重连不受影响）".to_string()]
                    }
                    _ => {
                        let enabled = state.accept_new_connections.load(Ordering::Acquire);
                        vec![format!(
                            "  ◆ 新用户连接：{}",
                            if enabled {
                                "已开启"
                            } else {
                                "已关闭（重连不受影响）"
                            }
                        )]
                    }
                }
            })
        })),
    ]
}

/// Show only scheme/host/port/database, never credentials. `check-config`
/// used to print the full DSN (including the password) to the console.
pub(crate) fn redact_database_url(raw: &str) -> String {
    if raw.trim().is_empty() {
        return "本地默认".to_string();
    }
    match reqwest::Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown>");
            let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
            let database = url.path().trim_start_matches('/');
            if database.is_empty() {
                format!("{}://{host}{port}", url.scheme())
            } else {
                format!("{}://{host}{port}/{database}", url.scheme())
            }
        }
        Err(_) => "<redacted>".to_string(),
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::redact_database_url;

    #[test]
    fn database_credentials_are_never_printed() {
        let redacted = redact_database_url("postgres://pmp:s3cret@db.internal:5432/phira_mp_plus");
        assert!(!redacted.contains("pmp"));
        assert!(!redacted.contains("s3cret"));
        assert!(redacted.contains("db.internal:5432"));
        assert!(redacted.contains("phira_mp_plus"));
    }

    #[test]
    fn empty_and_broken_urls_are_safe() {
        assert_eq!(redact_database_url(""), "本地默认");
        assert_eq!(redact_database_url("not a url"), "<redacted>");
    }
}
