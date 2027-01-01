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
            .example("help rooms")
            .example("help room set")
            .example("help group rooms")
            .example("help all")
            .example("help groups"),
        CommandSpec::new("exit", "core", "关闭服务器。", "exit")
            .example("exit")
            .dangerous(),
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
                // The OpenUDS `server.config_reload` action calls the exact same
                // function, so both surfaces share validation and failure
                // semantics (no try_write "busy" path).
                let summary = match crate::server::reload::reload_from_disk(&state).await {
                    Ok(summary) => summary,
                    Err(e) => return vec![format!("  ✗ {e}")],
                };
                vec![
                    format!("  ✓ 已从 {} 重新加载配置", summary.path),
                    format!(
                        "  ▸ 已热更新：chat_enabled={}、monitors（{} 个）、auto_update.enabled={}、连接限流 {}/{}s",
                        summary.chat_enabled,
                        summary.monitors_count,
                        summary.auto_update_enabled,
                        summary.connection_rate_limit,
                        summary.connection_rate_window,
                    ),
                    if summary.admin_ids_updated {
                        "  ▸ 管理员列表已按 YAML/持久化文件同步".to_string()
                    } else {
                        "  ▸ YAML 与持久化文件均未声明管理员，保留当前运行时管理员列表".to_string()
                    },
                    "  ▸ CLI monitor 覆盖及未在 YAML/持久化文件中声明的动态状态保持不变"
                        .to_string(),
                    "  ▸ 端口、目录、数据库和持久化/Runtime 策略仍需重启生效".to_string(),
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
