use super::super::*;

/// Subcommands that manage plugin updates and approvals.
///
/// These are routed through [`CliHandler::dispatch_plugin_command`] directly so
/// the update workflow stays in one place next to the update manager methods.
pub(in crate::cli) fn is_plugin_updater_subcommand(sub: &str) -> bool {
    matches!(
        sub,
        "approve" | "reject" | "update" | "rollback" | "versions"
    )
}

const PLUGIN_USAGE: &str = "plugin list | enable | disable | remove | reload | info | call | update | approve | reject | rollback | versions";

fn short_sha(sha256: &str) -> String {
    sha256.chars().take(12).collect()
}

fn format_unix_ms(millis: u64) -> String {
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| format!("{millis} ms"))
}

fn format_update_outcome(outcome: &crate::plugin::UpdateOutcome) -> String {
    match outcome {
        crate::plugin::UpdateOutcome::Applied {
            name,
            old_version,
            new_version,
            ..
        } => format!("插件 {name} 已更新: {old_version} → {new_version}（当前版本已备份）"),
        crate::plugin::UpdateOutcome::PendingApproval {
            name,
            old_version,
            new_version,
            sensitive_added,
            ..
        } => format!(
            "插件 {name} 更新待审批: {old_version} → {new_version}；新增敏感能力: {}（旧版继续服务，使用 plugin approve {name} 批准或 plugin reject {name} 丢弃）",
            sensitive_added.join(", ")
        ),
    }
}

#[derive(Debug)]
struct PluginUpdateArgs {
    name: String,
    file: String,
    sha256: String,
    manifest: Option<String>,
}

/// Parse `plugin update <name> --file <wasm> --sha256 <hex> [--manifest <json>]`.
fn parse_update_args(args: &[&str]) -> Result<PluginUpdateArgs, String> {
    let mut name: Option<String> = None;
    let mut file: Option<String> = None;
    let mut sha256: Option<String> = None;
    let mut manifest: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let token = args[index];
        index += 1;
        if let Some(value) = token.strip_prefix("--file=") {
            file = Some(value.to_string());
            continue;
        }
        if let Some(value) = token.strip_prefix("--sha256=") {
            sha256 = Some(value.to_string());
            continue;
        }
        if let Some(value) = token.strip_prefix("--manifest=") {
            manifest = Some(value.to_string());
            continue;
        }
        match token {
            "--file" | "--sha256" | "--manifest" => {
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{token} 需要一个值"))?;
                index += 1;
                match token {
                    "--file" => file = Some((*value).to_string()),
                    "--sha256" => sha256 = Some((*value).to_string()),
                    _ => manifest = Some((*value).to_string()),
                }
            }
            value if value.starts_with('-') => {
                return Err(format!("未知参数: {value}"));
            }
            value => {
                if name.is_some() {
                    return Err(format!("多余的参数: {value}"));
                }
                name = Some(value.to_string());
            }
        }
    }
    let name = name.ok_or_else(|| "缺少插件名".to_string())?;
    let file = file.ok_or_else(|| "缺少 --file <路径>".to_string())?;
    let sha256 = sha256.ok_or_else(|| "缺少 --sha256 <hex>".to_string())?;
    Ok(PluginUpdateArgs {
        name,
        file,
        sha256,
        manifest,
    })
}

impl CliHandler {
    pub(in crate::cli) async fn dispatch_plugin_command(&self, args: &[&str]) {
        let sub = args.first().copied().unwrap_or("");
        match sub {
            "list" => self.list_plugins().await,
            "" | "help" => self.print_plugin_usage(),
            "enable" => {
                if args.len() < 2 {
                    self.print_usage("plugin enable <插件名>");
                } else {
                    self.enable_plugin(args[1]).await;
                }
            }
            "disable" => {
                if args.len() < 2 {
                    self.print_usage("plugin disable <插件名>");
                } else {
                    self.disable_plugin(args[1]).await;
                }
            }
            "remove" | "uninstall" => {
                if args.len() < 2 {
                    self.print_usage("plugin remove <插件名> [-y]");
                } else {
                    // `-y` 跳过确认（供 OpenUDS / 非交互调用）；无 TTY 时自动取消，不阻塞。
                    let force = args.contains(&"-y") || args.contains(&"--yes");
                    self.remove_plugin(args[1], force).await;
                }
            }
            "reload" => self.reload_plugins().await,
            "info" => {
                if args.len() < 2 {
                    self.print_usage("plugin info <插件ID或名称>");
                } else {
                    self.plugin_info(args[1]).await;
                }
            }
            "call" => {
                if args.len() < 3 {
                    self.print_usage("plugin call <插件ID或名称> <方法> [JSON数组]");
                } else {
                    self.plugin_call(args[1], args[2], &args[3..].join(" "))
                        .await;
                }
            }
            "approve" => {
                if args.len() < 2 {
                    self.print_usage("plugin approve <插件名>");
                } else {
                    let result = self
                        .state
                        .plugin_manager
                        .approve_plugin_update(args[1])
                        .await;
                    self.print_update_result(result);
                }
            }
            "reject" => {
                if args.len() < 2 {
                    self.print_usage("plugin reject <插件名>");
                } else {
                    match self
                        .state
                        .plugin_manager
                        .reject_plugin_update(args[1])
                        .await
                    {
                        Ok(pending) => self.out(format!(
                            "  {} 已丢弃插件 {} 的待审批更新 {}（保留当前版本 {}）",
                            c::green("✓"),
                            c::bold(&pending.name),
                            pending.new_version,
                            pending.old_version
                        )),
                        Err(error) => self.out(format!("  {} {}", c::red("✗"), error)),
                    }
                }
            }
            "update" => match parse_update_args(&args[1..]) {
                Ok(parsed) => {
                    let manifest = parsed.manifest.as_deref().map(std::path::Path::new);
                    let result = self
                        .state
                        .plugin_manager
                        .update_plugin(
                            &parsed.name,
                            std::path::Path::new(&parsed.file),
                            &parsed.sha256,
                            manifest,
                        )
                        .await;
                    self.print_update_result(result);
                }
                Err(error) => {
                    self.out(format!("  {} {}", c::red("✗"), error));
                    self.print_usage(
                        "plugin update <插件名> --file <wasm路径> --sha256 <hex> [--manifest <json路径>]",
                    );
                }
            },
            "rollback" => {
                if args.len() < 2 {
                    self.print_usage("plugin rollback <插件名>");
                } else {
                    match self.state.plugin_manager.rollback_plugin(args[1]).await {
                        Ok(outcome) => self.out(format!(
                            "  {} 插件 {} 已回滚: {} → {}",
                            c::green("✓"),
                            c::bold(&outcome.name),
                            outcome.from_version,
                            outcome.to_version
                        )),
                        Err(error) => self.out(format!("  {} {}", c::red("✗"), error)),
                    }
                }
            }
            "versions" => {
                if args.len() < 2 {
                    self.print_usage("plugin versions <插件名>");
                } else {
                    self.show_plugin_versions(args[1]).await;
                }
            }
            _ => {
                self.out(format!(
                    "  {} 未知子命令: {}  ",
                    c::red("✗"),
                    c::yellow(sub)
                ));
                self.out(format!("  {} 可用: {}", c::dim("▸"), PLUGIN_USAGE));
            }
        }
    }
}

impl CliHandler {
    fn print_usage(&self, usage: &str) {
        self.out(format!(
            "  {} {} {}",
            c::yellow("?"),
            c::bold("用法"),
            usage
        ));
    }

    fn print_plugin_usage(&self) {
        self.out(format!("  {} 插件管理命令", c::green("◆")));
        let lines = [
            ("plugin list", "列出已加载插件、待审批更新与状态"),
            ("plugin info <名称>", "查看插件详情、能力、待审批与版本历史"),
            ("plugin enable <名称>", "启用插件"),
            ("plugin disable <名称>", "禁用插件"),
            ("plugin remove <名称> [-y]", "卸载并删除插件文件与数据"),
            ("plugin reload", "重载所有插件"),
            ("plugin call <名称> <方法> [JSON]", "调用插件导出 API"),
            (
                "plugin update <名称> --file <wasm> --sha256 <hex> [--manifest <json>]",
                "校验 SHA256 后更新；新增敏感能力转待审批",
            ),
            ("plugin approve <名称>", "批准并应用待审批版本"),
            ("plugin reject <名称>", "丢弃待审批版本，保留当前版本"),
            ("plugin rollback <名称>", "回滚到上一个备份版本"),
            ("plugin versions <名称>", "查看当前版本、待审批与备份版本"),
        ];
        for (usage, description) in lines {
            self.out(format!(
                "  {} {}  {}",
                c::dim("│"),
                c::cyan(usage),
                c::dim(description)
            ));
        }
    }

    fn print_update_result(&self, result: Result<crate::plugin::UpdateOutcome, String>) {
        match result {
            Ok(outcome @ crate::plugin::UpdateOutcome::Applied { .. }) => {
                self.out(format!(
                    "  {} {}",
                    c::green("✓"),
                    format_update_outcome(&outcome)
                ));
            }
            Ok(outcome @ crate::plugin::UpdateOutcome::PendingApproval { .. }) => {
                self.out(format!(
                    "  {} {}",
                    c::yellow("⚠"),
                    format_update_outcome(&outcome)
                ));
            }
            Err(error) => self.out(format!("  {} {}", c::red("✗"), error)),
        }
        self.out(format!(
            "  {} 可用: plugin approve <名称> | plugin reject <名称> | plugin versions <名称>",
            c::dim("▸")
        ));
    }

    fn print_pending_update(&self, pending: &crate::plugin::PendingUpdate) {
        self.out(format!(
            "  {} 待审批:   {} → {}  新增敏感能力: {}  时间: {}",
            c::dim("│"),
            pending.old_version,
            c::yellow(&pending.new_version),
            pending.sensitive_added.join(", "),
            format_unix_ms(pending.created_at_ms)
        ));
        self.out(format!(
            "  {} 审批:     plugin approve {} | plugin reject {}",
            c::dim("│"),
            pending.name,
            pending.name
        ));
    }

    fn print_version_history(&self, versions: &[crate::plugin::VersionRecord]) {
        if versions.is_empty() {
            self.out(format!("  {} 备份版本: （无）", c::dim("│")));
            return;
        }
        self.out(format!(
            "  {} 备份版本 ({}，旧→新):",
            c::dim("│"),
            versions.len()
        ));
        for record in versions {
            self.out(format!(
                "  {}   - {}  sha256:{}  时间: {}",
                c::dim("│"),
                record.version,
                short_sha(&record.sha256),
                format_unix_ms(record.saved_at_ms)
            ));
        }
    }

    fn print_pending_and_versions(&self, report: &crate::plugin::PluginVersionReport) {
        match &report.pending {
            Some(pending) => self.print_pending_update(pending),
            None => self.out(format!("  {} 待审批:   （无）", c::dim("│"))),
        }
        self.print_version_history(&report.versions);
    }

    pub(crate) async fn show_plugin_versions(&self, name: &str) {
        match self.state.plugin_manager.plugin_version_report(name).await {
            Ok(report) => {
                self.out(format!(
                    "  {} 插件版本: {}",
                    c::green("◆"),
                    c::bold(&report.name)
                ));
                self.out(format!("  {} ID:       {}", c::dim("│"), report.stable_id));
                match (&report.active_version, &report.active_sha256) {
                    (Some(version), Some(sha256)) => self.out(format!(
                        "  {} 当前版本: {}  sha256:{}",
                        c::dim("│"),
                        version,
                        short_sha(sha256)
                    )),
                    (Some(version), None) => {
                        self.out(format!("  {} 当前版本: {}", c::dim("│"), version))
                    }
                    _ => self.out(format!("  {} 当前版本: （未安装）", c::dim("│"))),
                }
                self.print_pending_and_versions(&report);
            }
            Err(error) => self.out(format!("  {} {}", c::red("✗"), error)),
        }
    }

    pub(crate) async fn list_plugins(&self) {
        let plugins = self.state.plugin_manager.list_plugins().await;
        if plugins.is_empty() {
            self.out(format!("  {} 无已加载的插件", c::dim("·")));
        } else {
            self.out(format!(
                "  {} 已加载插件 ({})",
                c::green("◆"),
                plugins.len()
            ));
            self.out(format!(
                "  {}",
                c::dim("  ────────────────────────────────────────────")
            ));
            for p in &plugins {
                let state_str = match &p.state {
                    crate::plugin::PluginState::Enabled => c::green("启用"),
                    crate::plugin::PluginState::Disabled => c::yellow("禁用"),
                    crate::plugin::PluginState::Loaded => c::cyan("已加载"),
                    crate::plugin::PluginState::Error(_) => c::red("错误"),
                };
                let stable_id = std::path::Path::new(&p.path)
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .unwrap_or("?");
                self.out(format!(
                    "  {} {:<18} {} {}  {}",
                    c::dim("│"),
                    stable_id,
                    c::dim(p.info.version.as_str()),
                    state_str,
                    c::dim(&format!("({})", p.info.name))
                ));
            }
        }
        let pending = self.state.plugin_manager.pending_updates();
        if !pending.is_empty() {
            self.out(format!(
                "  {} 待审批更新 ({})",
                c::yellow("⚠"),
                pending.len()
            ));
            for update in &pending {
                self.out(format!(
                    "  {} {}  {} → {}  新增敏感能力: {}  时间: {}",
                    c::dim("│"),
                    c::bold(&update.name),
                    update.old_version,
                    c::yellow(&update.new_version),
                    update.sensitive_added.join(", "),
                    format_unix_ms(update.created_at_ms)
                ));
            }
            self.out(format!(
                "  {} 使用 plugin approve <名称> 批准，plugin reject <名称> 丢弃",
                c::dim("▸")
            ));
        }
    }

    pub(crate) async fn enable_plugin(&self, name: &str) {
        match self.state.plugin_manager.enable_plugin(name).await {
            Ok(_) => self.out(format!("  {} 插件 {} 已启用", c::green("✓"), c::bold(name))),
            Err(e) => self.out(format!("  {} {}", c::red("✗"), e)),
        }
    }

    pub(crate) async fn disable_plugin(&self, name: &str) {
        match self.state.plugin_manager.disable_plugin(name).await {
            Ok(_) => self.out(format!("  {} 插件 {} 已禁用", c::green("✓"), c::bold(name))),
            Err(e) => self.out(format!("  {} {}", c::red("✗"), e)),
        }
    }

    pub(crate) async fn remove_plugin(&self, name: &str, force: bool) {
        // `-y` 跳过确认（供 OpenUDS / 非交互调用）；stdin 非 TTY 时自动取消，避免阻塞。
        if force {
            match self.state.plugin_manager.remove_plugin(name).await {
                Ok(_) => self.out(format!("  {} 插件 {} 已删除", c::green("✓"), c::bold(name))),
                Err(e) => self.out(format!("  {} {}", c::red("✗"), e)),
            }
            return;
        }
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            self.out(format!(
                "  {} 非交互环境，已取消（可用 plugin remove {} -y 跳过确认）",
                c::yellow("!"),
                c::bold(name)
            ));
            return;
        }
        self.out(format!(
            "  {} 确认删除插件 {}？此操作将：",
            c::yellow("⚠"),
            c::bold(name)
        ));
        self.out(format!("  {} 删除插件文件", c::dim("•")));
        self.out(format!("  {} 清除插件扩展数据", c::dim("•")));
        self.out(format!("  {} 清除插件私有数据", c::dim("•")));
        self.out(format!("  {} 此操作不可撤销！", c::red("!")));
        self.out(format!("  {} 输入 y 确认，任意其他键取消", c::dim("→")));
        use std::io::Write;
        print!("> ");
        let _ = std::io::stdout().flush();
        let mut input = String::new();
        match std::io::stdin().read_line(&mut input) {
            Ok(_) if input.trim().to_lowercase() == "y" => {
                match self.state.plugin_manager.remove_plugin(name).await {
                    Ok(_) => self.out(format!("  {} 插件 {} 已删除", c::green("✓"), c::bold(name))),
                    Err(e) => self.out(format!("  {} {}", c::red("✗"), e)),
                }
            }
            _ => {
                self.out(format!("  {} 已取消", c::dim("·")));
            }
        }
    }

    pub(crate) async fn reload_plugins(&self) {
        self.out(format!("  {} 正在重载所有插件...", c::yellow("⟳")));
        match self.state.plugin_manager.reload_plugins().await {
            Ok(count) => self.out(format!("  {} 已重载 {} 个插件", c::green("✓"), count)),
            Err(e) => self.out(format!("  {} 重载失败: {}", c::red("✗"), e)),
        }
    }

    pub(crate) async fn plugin_info(&self, name: &str) {
        let plugins = self.state.plugin_manager.list_plugins().await;
        let report = self.state.plugin_manager.plugin_version_report(name).await;
        let loaded = plugins.into_iter().find(|p| {
            p.info.name == name
                || std::path::Path::new(&p.path)
                    .file_stem()
                    .and_then(|value| value.to_str())
                    == Some(name)
        });
        if let Some(p) = loaded {
            let state_str = match &p.state {
                crate::plugin::PluginState::Enabled => c::green("启用"),
                crate::plugin::PluginState::Disabled => c::yellow("禁用"),
                crate::plugin::PluginState::Loaded => c::cyan("已加载"),
                crate::plugin::PluginState::Error(ref e) => c::red(&format!("错误: {}", e)),
            };
            self.out(format!(
                "  {} 插件详情: {}",
                c::green("◆"),
                c::bold(&p.info.name)
            ));
            let stable_id = std::path::Path::new(&p.path)
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("?");
            self.out(format!("  {} ID:       {}", c::dim("│"), stable_id));
            self.out(format!("  {} 版本:     {}", c::dim("│"), p.info.version));
            self.out(format!("  {} 作者:     {}", c::dim("│"), p.info.author));
            self.out(format!(
                "  {} 描述:     {}",
                c::dim("│"),
                p.info.description
            ));
            self.out(format!("  {} 状态:     {}", c::dim("│"), state_str));
            self.out(format!("  {} 路径:     {}", c::dim("│"), c::dim(&p.path)));
            let capabilities = match self.state.plugin_manager.plugin_capabilities(name).await {
                Ok(capabilities) if capabilities.is_empty() => "（无）".to_string(),
                Ok(capabilities) => capabilities.join(", "),
                Err(error) => format!("（读取失败: {error}）"),
            };
            self.out(format!("  {} 能力:     {}", c::dim("│"), capabilities));
            match &report {
                Ok(report) => self.print_pending_and_versions(report),
                Err(error) => self.out(format!("  {} 版本信息: {}", c::dim("│"), error)),
            }
            return;
        }
        match report {
            Ok(report)
                if report.active_version.is_some()
                    || report.pending.is_some()
                    || !report.versions.is_empty() =>
            {
                self.out(format!(
                    "  {} 插件详情: {}",
                    c::green("◆"),
                    c::bold(&report.name)
                ));
                self.out(format!("  {} ID:       {}", c::dim("│"), report.stable_id));
                if let Some(version) = &report.active_version {
                    self.out(format!("  {} 版本:     {}", c::dim("│"), version));
                }
                if let Ok(capabilities) = self.state.plugin_manager.plugin_capabilities(name).await
                {
                    if !capabilities.is_empty() {
                        self.out(format!(
                            "  {} 能力:     {}",
                            c::dim("│"),
                            capabilities.join(", ")
                        ));
                    }
                }
                self.print_pending_and_versions(&report);
            }
            _ => self.out(format!("  {} 未找到插件: {}", c::yellow("!"), name)),
        }
    }

    pub(crate) async fn plugin_call(&self, plugin: &str, method: &str, args_json: &str) {
        let args = if args_json.trim().is_empty() {
            Vec::new()
        } else {
            match serde_json::from_str::<Vec<serde_json::Value>>(args_json) {
                Ok(value) => value,
                Err(error) => {
                    self.out(format!("  {} 参数必须是 JSON 数组: {}", c::red("✗"), error));
                    return;
                }
            }
        };
        match self
            .state
            .plugin_manager
            .call_plugin_api(plugin, method, args)
            .await
        {
            Ok(value) => self.out(format!("  {} {}", c::green("✓"), value)),
            Err(error) => self.out(format!("  {} {}", c::red("✗"), error)),
        }
    }

    pub(crate) async fn try_plugin_command(&self, command: &str, args: &[&str]) -> bool {
        let result = self
            .state
            .plugin_manager
            .execute_cli_command(command, args, &self.state.cli_status)
            .await;
        match result {
            Some(output_lines) => {
                for line in output_lines {
                    self.out(format!("  {} {}", c::magenta("◈"), line));
                }
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updater_subcommand_routing_is_limited_to_new_commands() {
        for name in ["approve", "reject", "update", "rollback", "versions"] {
            assert!(
                is_plugin_updater_subcommand(name),
                "'{name}' must route to the plugin dispatcher"
            );
        }
        for name in [
            "list", "enable", "disable", "remove", "reload", "info", "call", "help",
        ] {
            assert!(
                !is_plugin_updater_subcommand(name),
                "'{name}' must keep its existing registry route"
            );
        }
    }

    #[test]
    fn parse_update_args_accepts_space_and_equals_forms() {
        let parsed = parse_update_args(&[
            "demo",
            "--file",
            "/tmp/demo.wasm",
            "--sha256",
            "abc",
            "--manifest",
            "/tmp/demo.manifest.json",
        ])
        .expect("space-separated flags");
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.file, "/tmp/demo.wasm");
        assert_eq!(parsed.sha256, "abc");
        assert_eq!(parsed.manifest.as_deref(), Some("/tmp/demo.manifest.json"));

        let parsed = parse_update_args(&[
            "--sha256=def",
            "demo",
            "--file=/tmp/demo.wasm",
            "--manifest=/tmp/m.json",
        ])
        .expect("equals-separated flags");
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.file, "/tmp/demo.wasm");
        assert_eq!(parsed.sha256, "def");
        assert_eq!(parsed.manifest.as_deref(), Some("/tmp/m.json"));
    }

    #[test]
    fn parse_update_args_reports_missing_or_unknown_arguments() {
        let missing_name = parse_update_args(&["--file", "/tmp/demo.wasm", "--sha256", "aa"])
            .expect_err("missing plugin name");
        assert!(missing_name.contains("缺少插件名"), "{missing_name}");
        let missing_file =
            parse_update_args(&["demo", "--sha256", "aa"]).expect_err("missing --file");
        assert!(missing_file.contains("--file"), "{missing_file}");
        let missing_sha =
            parse_update_args(&["demo", "--file", "/tmp/demo.wasm"]).expect_err("missing sha");
        assert!(missing_sha.contains("--sha256"), "{missing_sha}");
        let missing_value = parse_update_args(&["demo", "--file"]).expect_err("flag without value");
        assert!(missing_value.contains("需要一个值"), "{missing_value}");
        let unknown = parse_update_args(&["demo", "--file", "/tmp/a.wasm", "--sha256", "aa", "-x"])
            .expect_err("unknown flag");
        assert!(unknown.contains("未知参数"), "{unknown}");
        let extra = parse_update_args(&["demo", "other", "--file", "/tmp/a.wasm"])
            .expect_err("extra positional argument");
        assert!(extra.contains("多余的参数"), "{extra}");
    }

    #[test]
    fn update_outcome_messages_distinguish_applied_and_pending() {
        let applied = crate::plugin::UpdateOutcome::Applied {
            stable_id: "demo".to_string(),
            name: "demo".to_string(),
            old_version: "1.0.0".to_string(),
            new_version: "2.0.0".to_string(),
        };
        let applied_message = format_update_outcome(&applied);
        assert!(
            applied_message.contains("1.0.0 → 2.0.0"),
            "{applied_message}"
        );
        assert!(applied_message.contains("已更新"), "{applied_message}");

        let pending = crate::plugin::UpdateOutcome::PendingApproval {
            stable_id: "demo".to_string(),
            name: "demo".to_string(),
            old_version: "2.0.0".to_string(),
            new_version: "3.0.0".to_string(),
            sensitive_added: vec!["admin".to_string(), "http".to_string()],
        };
        let pending_message = format_update_outcome(&pending);
        assert!(pending_message.contains("待审批"), "{pending_message}");
        assert!(pending_message.contains("admin, http"), "{pending_message}");
        assert!(
            pending_message.contains("plugin approve demo"),
            "{pending_message}"
        );
        assert!(
            pending_message.contains("plugin reject demo"),
            "{pending_message}"
        );
    }

    #[test]
    fn helper_formatting_is_stable() {
        assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
        assert_eq!(format_unix_ms(0), "1970-01-01 00:00:00 UTC");
        assert!(!format_unix_ms(1_700_000_000_000).is_empty());
    }
}
