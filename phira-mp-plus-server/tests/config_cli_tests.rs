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
    Command::new(env!("CARGO_BIN_EXE_pmpd"))
        .current_dir(cwd)
        .args(args)
        .env_remove("PM_DATABASE_URL")
        .env_remove("PM_DATABASE_URL_FILE")
        .stdin(Stdio::null())
        .output()
        .expect("spawn pmpd")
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
fn init_config_stdout_is_a_valid_template() {
    let template = template_from_stdout();
    assert!(
        template
            .contains("database_url: \"postgres://pmp:CHANGE_ME@127.0.0.1:5432/phira_mp_plus\""),
        "external template must contain the placeholder database URL"
    );
    assert!(
        template.contains("embedded_postgres:"),
        "template must document the embedded PostgreSQL alternative"
    );
    assert!(
        template.contains("--init-config <path> --embedded"),
        "template must point at the embedded variant"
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
    assert!(original.contains("CHANGE_ME"));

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
            "--embedded",
            "--force",
        ],
    );
    assert!(
        forced.status.success(),
        "--force must overwrite, stderr: {}",
        text(&forced.stderr)
    );
    assert!(
        std::fs::read_to_string(&path)
            .expect("read config")
            .contains("embedded_postgres:"),
        "forced embedded template must be written"
    );
}

#[test]
fn external_template_passes_check_config_and_redacts_secrets() {
    let dir = temp_dir("check-external");
    write_config(&dir, "server_config.yml", &template_from_stdout());
    let output = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "placeholder template must pass --check-config (warnings only), stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    assert!(stdout.contains("database_url = postgres://***@"));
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
fn repository_sample_config_passes_check_config_with_placeholder_warning() {
    // The repo-root sample must be offline-checkable as shipped: it carries a
    // placeholder database_url that --check-config reports as a warning (not a
    // validation error), with credentials redacted.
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
        stdout.contains("placeholder"),
        "sample placeholder database_url must produce a warning: {stdout}"
    );
    assert!(
        stdout.contains("database_url = postgres://***@"),
        "sample database_url must be reported redacted: {stdout}"
    );
    assert!(
        !stdout.contains("CHANGE_ME"),
        "placeholder password must not leak into --check-config output: {stdout}"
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
    assert!(stdout.contains("embedded_postgres.enabled = true  [yaml]"));
    assert!(stdout.contains("database_url = (empty)  [yaml]"));
    assert!(
        !stdout.contains("placeholder"),
        "embedded template has no external placeholder URL: {stdout}"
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
    assert!(
        stderr.contains("已生成配置模板") && stderr.contains("--check-config"),
        "first run guidance must name the generated file and next steps: {stderr}"
    );
    assert!(
        !dir.join("log").exists() && !dir.join("data").exists(),
        "first-run exit must not create runtime directories"
    );

    let check = run_pmpd(&dir, &["--check-config", "--config", "server_config.yml"]);
    assert!(
        check.status.success(),
        "generated template must pass --check-config, stdout: {}\nstderr: {}",
        text(&check.stdout),
        text(&check.stderr)
    );
}
