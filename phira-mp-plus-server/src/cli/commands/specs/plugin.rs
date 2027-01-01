//! Plugin command specifications.

use crate::command_registry::{CommandHandler, CommandSpec};

use super::with_args;

/// Wrap a `plugin <sub>` dispatch as a handler.
fn plugin_sub(sub: &'static str) -> CommandHandler {
    with_args(move |h, args| {
        Box::pin(async move {
            let mut full: Vec<String> = vec![sub.to_string()];
            full.extend(args.iter().cloned());
            let arg_refs: Vec<&str> = full.iter().map(|s| s.as_str()).collect();
            h.dispatch_plugin_command(&arg_refs).await
        })
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec::new("plugin list", "plugins", "列出所有插件。", "plugin list")
            .handler(plugin_sub("list")),
        CommandSpec::new(
            "plugin enable",
            "plugins",
            "启用插件。",
            "plugin enable <name>",
        )
        .handler(plugin_sub("enable")),
        CommandSpec::new(
            "plugin disable",
            "plugins",
            "禁用插件。",
            "plugin disable <name>",
        )
        .handler(plugin_sub("disable")),
        CommandSpec::new(
            "plugin remove",
            "plugins",
            "删除插件：卸载并删除插件文件和数据。`-y` 跳过确认（OpenUDS/非交互）。",
            "plugin remove <name> [-y]",
        )
        .advanced()
        .dangerous()
        .handler(plugin_sub("remove")),
        CommandSpec::new(
            "plugin reload",
            "plugins",
            "重载所有插件。",
            "plugin reload",
        )
        .advanced()
        .handler(plugin_sub("reload")),
        CommandSpec::new(
            "plugin info",
            "plugins",
            "查看插件详情。",
            "plugin info <id_or_name>",
        )
        .advanced()
        .handler(plugin_sub("info")),
        CommandSpec::new(
            "plugin call",
            "plugins",
            "调用插件导出 API。",
            "plugin call <id_or_name> <method> [JSON_ARRAY]",
        )
        .advanced()
        .handler(plugin_sub("call")),
        CommandSpec::new(
            "plugin approve",
            "plugins",
            "批准并应用待审批的插件更新（旧版本先备份，再切换到新版本）。",
            "plugin approve <name>",
        )
        .handler(plugin_sub("approve")),
        CommandSpec::new(
            "plugin reject",
            "plugins",
            "丢弃待审批的插件更新，保留当前运行版本。",
            "plugin reject <name>",
        )
        .handler(plugin_sub("reject")),
        CommandSpec::new(
            "plugin update",
            "plugins",
            "从本地文件安装插件更新（SHA-256 校验；新增敏感能力时进入待审批，旧版继续服务）。",
            "plugin update <name> --file <WASM> --sha256 <HEX> [--manifest <JSON>]",
        )
        .advanced()
        .dangerous()
        .handler(plugin_sub("update")),
        CommandSpec::new(
            "plugin rollback",
            "plugins",
            "回滚到上一个备份版本。",
            "plugin rollback <name>",
        )
        .advanced()
        .dangerous()
        .handler(plugin_sub("rollback")),
        CommandSpec::new(
            "plugin versions",
            "plugins",
            "查看当前版本、待审批版本与保留的备份版本。",
            "plugin versions <name>",
        )
        .advanced()
        .handler(plugin_sub("versions")),
    ]
}
