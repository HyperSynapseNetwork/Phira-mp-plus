//! Process-level contracts for the offline configuration entry points:
//! `pmpd --check-config`, `pmpd --init-config`, and first-run template
//! generation. These run the real `pmpd` binary in a temporary working
//! directory with database env vars removed, so no server, database, or log
//! directory is required.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pmp-config-cli-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run_pmpd(cwd: &Path, args: &[&str]) -> Output {
    run_pmpd_with_env(cwd, args, &[])
}

fn run_pmpd_with_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pmpd"));
    command
        .current_dir(cwd)
        .args(args)
        .env_remove("PM_DATABASE_URL")
        .env_remove("PM_DATABASE_URL_FILE")
        .stdin(Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("spawn pmpd")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn write_config(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write config");
    path
}

fn template_from_stdout() -> String {
    let dir = temp_dir("template");
    let output = run_pmpd(&dir, &["--init-config"]);
    assert!(
        output.status.success(),
        "`pmpd --init-config` must succeed, stderr: {}",
        text(&output.stderr)
    );
    text(&output.stdout)
}

#[test]
fn init_config_stdout_is_a_valid_embedded_template_by_default() {
    let template = template_from_stdout();
    assert!(
        template.contains("embedded_postgres:\n  enabled: true"),
        "default template must enable embedded PostgreSQL"
    );
    assert!(
        template.contains("database_url: \"\""),
        "default embedded template must keep database_url empty"
    );
    assert!(
        !template.contains("CHANGE_ME"),
        "default template must not require an external database placeholder"
    );
    assert!(
        template.contains("--external"),
        "default template must point at the external PostgreSQL variant"
    );
    assert!(
        !template.contains("cli_enabled: true\n"),
        "deprecated cli_enabled must not be active in a fresh template"
    );
    assert!(
        template.contains("#   humanize: true"),
        "template must document the default-on humanize switch"
    );
    assert!(
        template.contains("#   random_messages:"),
        "template must document random_messages"
    );
}

#[test]
fn check_config_reports_welcome_humanize_override() {
    let dir = temp_dir("humanize");
    write_config(
        &dir,
        "server_config.yml",
        "port: 12346\nhttp_port: 12347\ndatabase_url: \"postgres://user:pass@db.example:5432/pmp\"\nwelcome:\n  humanize: false\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "config should validate, stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("welcome.humanize = false  [yaml]"),
        "humanize override must appear in the effective summary: {stdout}"
    );
    assert!(
        !stdout.contains("supersecret"),
        "database password must stay redacted: {stdout}"
    );
}

#[test]
fn init_config_writes_file_and_refuses_overwrite_without_force() {
    let dir = temp_dir("write");
    let first = run_pmpd(&dir, &["--init-config", "server_config.yml"]);
    assert!(
        first.status.success(),
        "first write must succeed, stderr: {}",
        text(&first.stderr)
    );
    let path = dir.join("server_config.yml");
    assert!(path.is_file(), "config file must be written");
    let original = std::fs::read_to_string(&path).expect("read config");
    assert!(
        original.contains("embedded_postgres:\n  enabled: true"),
        "default written config must enable embedded PostgreSQL"
    );
    assert!(!original.contains("CHANGE_ME"));

    let second = run_pmpd(&dir, &["--init-config", "server_config.yml"]);
    assert!(
        !second.status.success(),
        "existing config must not be overwritten without --force"
    );
    assert!(
        text(&second.stderr).contains("--force"),
        "overwrite refusal must mention --force: {}",
        text(&second.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("read config"),
        original,
        "refused overwrite must leave the file untouched"
    );

    let forced = run_pmpd(
        &dir,
        &[
            "--init-config",
            "server_config.yml",
            "--external",
            "--force",
        ],
    );
    assert!(
        forced.status.success(),
        "--force with --external must succeed, stderr: {}",
        text(&forced.stderr)
    );
    let forced_content = std::fs::read_to_string(&path).expect("read config");
    assert!(
        forced_content.contains("CHANGE_ME"),
        "forced external template must contain the placeholder database URL"
    );
    assert!(
        forced_content.contains("embedded_postgres:\n  enabled: false"),
        "external template must explicitly disable embedded PostgreSQL"
    );

    // `--embedded` remains accepted for compatibility and writes the default
    // embedded template again.
    let explicit_embedded = run_pmpd(
        &dir,
        &[
            "--init-config",
            "server_config.yml",
            "--embedded",
            "--force",
        ],
    );
    assert!(
        explicit_embedded.status.success(),
        "--force with --embedded must succeed, stderr: {}",
        text(&explicit_embedded.stderr)
    );
    assert!(
        std::fs::read_to_string(&path)
            .expect("read config")
            .contains("embedded_postgres:\n  enabled: true"),
        "forced embedded template must be written"
    );
}

#[test]
fn init_config_rejects_conflicting_or_orphan_template_flags() {
    let dir = temp_dir("template-flags");
    let conflict = run_pmpd(
        &dir,
        &[
            "--init-config",
            "server_config.yml",
            "--embedded",
            "--external",
        ],
    );
    assert_eq!(
        conflict.status.code(),
        Some(2),
        "--embedded and --external must be a usage error, stderr: {}",
        text(&conflict.stderr)
    );
    assert!(
        !dir.join("server_config.yml").exists(),
        "usage error must not write a template"
    );

    let orphan = run_pmpd(&dir, &["--external"]);
    assert_eq!(
        orphan.status.code(),
        Some(2),
        "--external without --init-config must be a usage error, stderr: {}",
        text(&orphan.stderr)
    );
}

#[test]
fn external_template_passes_check_config_and_redacts_secrets() {
    let dir = temp_dir("check-external");
    let init = run_pmpd(&dir, &["--init-config", "server_config.yml", "--external"]);
    assert!(
        init.status.success(),
        "external template write must succeed, stderr: {}",
        text(&init.stderr)
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "placeholder template must pass --check-config (warnings only), stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(stdout.contains("database_mode = external  [effective]"));
    assert!(stdout.contains("database_url = postgres://***@"));
    assert!(stdout.contains("embedded_postgres.enabled = false  [yaml]"));
    assert!(
        !stdout.contains("CHANGE_ME"),
        "database_url credentials must be redacted, got: {stdout}"
    );
    assert!(
        stdout.contains("placeholder"),
        "placeholder warning expected: {stdout}"
    );
    assert!(stdout.contains("max_rooms is unlimited"));
    assert!(stdout.contains("admin_phira_ids is empty"));
    assert!(
        !dir.join("log").exists() && !dir.join("data").exists(),
        "--check-config must not create runtime directories"
    );
}

#[test]
fn repository_sample_config_passes_check_config_with_embedded_default() {
    // The repo-root sample is the default embedded-PostgreSQL configuration and
    // must pass --check-config offline without an external database URL.
    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("server_config.yml");
    let dir = temp_dir("repo-sample");
    let output = run_pmpd(
        &dir,
        &[
            "--check-config",
            "--config",
            sample.to_str().expect("utf-8 path"),
        ],
    );
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(
        output.status.success(),
        "repository server_config.yml must pass --check-config; stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("database_mode = embedded  [effective]"),
        "sample config must select embedded PostgreSQL: {stdout}"
    );
    assert!(
        stdout.contains("embedded_postgres.enabled = true  [yaml]"),
        "sample config must enable embedded PostgreSQL explicitly: {stdout}"
    );
    assert!(
        !stdout.contains("placeholder"),
        "embedded sample must not warn about an external placeholder: {stdout}"
    );
    assert!(
        !stdout.contains("CHANGE_ME"),
        "sample config must not contain a placeholder password: {stdout}"
    );
}

#[test]
fn embedded_template_passes_check_config() {
    let dir = temp_dir("check-embedded");
    let init = run_pmpd(&dir, &["--init-config", "server_config.yml", "--embedded"]);
    assert!(
        init.status.success(),
        "embedded template write must succeed, stderr: {}",
        text(&init.stderr)
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "embedded template must pass --check-config, stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(stdout.contains("database_mode = embedded  [effective]"));
    assert!(stdout.contains("embedded_postgres.enabled = true  [yaml]"));
    assert!(stdout.contains("database_url = (empty)  [yaml]"));
    assert!(
        !stdout.contains("placeholder"),
        "embedded template has no external placeholder URL: {stdout}"
    );
}

#[test]
fn default_config_without_database_url_uses_embedded_postgres() {
    let dir = temp_dir("default-embedded");
    write_config(&dir, "server_config.yml", "port: 12346\n");
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "minimal config without a database section must validate via embedded default: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("database_mode = embedded  [effective]"),
        "default must select embedded PostgreSQL: {stdout}"
    );
    assert!(
        stdout.contains("embedded_postgres.enabled = true  [default]"),
        "embedded default must be reported: {stdout}"
    );
    assert!(
        stdout.contains("database_url = (empty)  [default]"),
        "external database_url must be empty by default: {stdout}"
    );
    assert!(!stdout.contains("placeholder"), "{stdout}");
}

#[test]
fn explicit_external_url_takes_precedence_over_embedded_default() {
    let dir = temp_dir("external-precedence");
    write_config(
        &dir,
        "server_config.yml",
        "port: 12346\ndatabase_url: \"postgres://user:supersecret@db.example:5432/pmp\"\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "explicit external URL must remain valid without an embedded block: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("database_mode = external  [effective]"),
        "external URL must win over the embedded default: {stdout}"
    );
    assert!(
        stdout.contains("database_url = postgres://***@db.example:5432/pmp  [yaml]"),
        "external URL must be reported redacted: {stdout}"
    );
    assert!(
        stdout.contains("embedded_postgres.enabled = true  [default]"),
        "unset enabled still reports its default: {stdout}"
    );
    assert!(!stdout.contains("supersecret"), "password leaked: {stdout}");
    assert!(
        !stdout.contains("placeholder"),
        "real external URL must not warn about placeholders: {stdout}"
    );
}

#[test]
fn pm_database_url_env_selects_external_over_embedded_default() {
    let dir = temp_dir("env-external");
    write_config(&dir, "server_config.yml", "port: 12346\n");
    let output = run_pmpd_with_env(
        &dir,
        &["--check-config", "--config", "server_config.yml"],
        &[(
            "PM_DATABASE_URL",
            "postgres://envuser:envsecret@env.example:5432/pmp",
        )],
    );
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "PM_DATABASE_URL must work with an embedded-default config: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("database_mode = external  [effective]"),
        "environment URL must select external mode: {stdout}"
    );
    assert!(
        stdout
            .contains("database_url = postgres://***@env.example:5432/pmp  [env:PM_DATABASE_URL]"),
        "environment source must be reported redacted: {stdout}"
    );
    assert!(
        !stdout.contains("envsecret"),
        "env password leaked: {stdout}"
    );
}

#[test]
fn disabled_embedded_without_external_url_fails_closed() {
    let dir = temp_dir("disabled-no-url");
    write_config(
        &dir,
        "server_config.yml",
        "port: 12346\nembedded_postgres:\n  enabled: false\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        !output.status.success(),
        "embedded disabled without a database URL must fail closed: {stdout}"
    );
    assert!(
        stdout.contains("database_mode = none  [effective]"),
        "effective mode must be reported as none: {stdout}"
    );
    assert!(
        stdout.contains("未配置数据库"),
        "error must explain the missing database: {stdout}"
    );
    assert!(
        stdout.contains("embedded_postgres.enabled") && stdout.contains("false"),
        "error should mention the disabled embedded switch: {stdout}"
    );
}

#[test]
fn disabled_embedded_with_external_url_is_allowed() {
    let dir = temp_dir("disabled-external");
    write_config(
        &dir,
        "server_config.yml",
        "port: 12346\ndatabase_url: \"postgres://user:pass@db.example:5432/pmp\"\nembedded_postgres:\n  enabled: false\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "explicit external URL with embedded disabled must validate: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(stdout.contains("database_mode = external  [effective]"));
    assert!(stdout.contains("embedded_postgres.enabled = false  [yaml]"));
}

#[test]
fn invalid_embedded_settings_fail_closed_when_selected() {
    let dir = temp_dir("invalid-embedded");
    write_config(
        &dir,
        "server_config.yml",
        "port: 12346\nembedded_postgres:\n  enabled: true\n  port: 80\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        !output.status.success(),
        "invalid embedded port must fail closed: {stdout}"
    );
    assert!(stdout.contains("database_mode = embedded  [effective]"));
    assert!(
        stdout.contains("embedded_postgres.port"),
        "error must identify the invalid embedded port: {stdout}"
    );
}

#[test]
fn check_config_redacts_database_password_and_reports_yaml_source() {
    let dir = temp_dir("redact");
    write_config(
        &dir,
        "server_config.yml",
        "port: 12346\nhttp_port: 12347\ndatabase_url: \"postgres://user:supersecret@db.example:5432/pmp\"\nadmin_phira_ids: [42]\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "config should validate, stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(
        stdout.contains("database_url = postgres://***@db.example:5432/pmp  [yaml]"),
        "password must be redacted and source reported: {stdout}"
    );
    assert!(!stdout.contains("supersecret"), "password leaked: {stdout}");
    assert!(
        stdout.contains("admin_phira_ids = [42]  [yaml]"),
        "explicit YAML value must be shown with [yaml] source: {stdout}"
    );
    assert!(
        !stdout.contains("admin_phira_ids is empty"),
        "configured admin must not trigger the empty-admin warning: {stdout}"
    );
}

#[test]
fn unknown_keys_warn_without_failing() {
    let dir = temp_dir("unknown");
    let body = format!(
        "{}\nunknown_key: 1\nopenuds:\n  nope: true\nwelcome:\n  messages:\n    zh-CN: [\"hi\"]\n  bogus: 1\ntable_retention:\n  made_up_table: {{ days: 1, time_col: created_at }}\n",
        template_from_stdout()
    );
    write_config(&dir, "server_config.yml", &body);
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "unknown keys must be warnings, not failures, stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    for expected in [
        "unknown configuration key 'unknown_key'",
        "unknown configuration key 'openuds.nope'",
        "unknown configuration key 'welcome.bogus'",
        "table_retention.made_up_table",
    ] {
        assert!(
            stdout.contains(expected),
            "missing warning {expected}: {stdout}"
        );
    }
    assert!(
        !stdout.contains("welcome.messages.zh-CN"),
        "dynamic language map must not be reported as unknown: {stdout}"
    );
    assert!(!stdout.contains("unknown configuration key 'table_retention"));
}

#[test]
fn invalid_config_exits_non_zero_with_error() {
    let dir = temp_dir("invalid");
    write_config(
        &dir,
        "server_config.yml",
        "port: 0\nhttp_port: 12347\ndatabase_url: \"postgres://user:pass@db.example:5432/pmp\"\n",
    );
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(!output.status.success(), "port=0 must fail validation");
    assert!(stdout.contains("error:"), "expected error line: {stdout}");
    assert!(
        stdout.contains("端口"),
        "expected port validation error: {stdout}"
    );
}

#[test]
fn missing_config_check_fails_with_next_step() {
    let dir = temp_dir("missing");
    let output = run_pmpd(&dir, &["--check-config", "--config", "does-not-exist.yml"]);
    let stderr = text(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("configuration file not found"),
        "missing config must be reported: {stderr}"
    );
    assert!(
        stderr.contains("--init-config"),
        "missing config must point at --init-config: {stderr}"
    );
    assert!(
        !dir.join("does-not-exist.yml").exists(),
        "--check-config must not generate a config file"
    );
}

#[test]
fn first_run_generates_template_and_exits_with_next_steps() {
    let dir = temp_dir("first-run");
    let output = run_pmpd(&dir, &[]);
    let stderr = text(&output.stderr);
    assert!(
        !output.status.success(),
        "first run must not pretend the server started"
    );
    assert!(
        dir.join("server_config.yml").is_file(),
        "first run must generate the template"
    );
    let generated = std::fs::read_to_string(dir.join("server_config.yml")).expect("read template");
    assert!(
        generated.contains("embedded_postgres:\n  enabled: true"),
        "first-run template must default to embedded PostgreSQL: {generated}"
    );
    assert!(
        !generated.contains("CHANGE_ME"),
        "first-run default template must not require an external placeholder: {generated}"
    );
    assert!(
        stderr.contains("已生成配置模板") && stderr.contains("--check-config"),
        "first run guidance must name the generated file and next steps: {stderr}"
    );
    assert!(
        stderr.contains("内嵌"),
        "first-run guidance must explain the embedded default: {stderr}"
    );
    assert!(
        !dir.join("log").exists() && !dir.join("data").exists(),
        "first-run exit must not create runtime directories"
    );

    let check = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let check_stdout = text(&check.stdout);
    assert!(
        check.status.success(),
        "generated template must pass --check-config, stdout: {check_stdout}\nstderr: {}",
        text(&check.stderr)
    );
    assert!(
        check_stdout.contains("database_mode = embedded  [effective]"),
        "generated template must select embedded PostgreSQL: {check_stdout}"
    );
}
