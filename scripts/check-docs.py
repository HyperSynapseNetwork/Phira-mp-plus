#!/usr/bin/env python3
"""Check README/docs against the code and repository layout.

The check is intentionally structural: it validates links, paths, test targets,
installer options, CLI command names, WIT interface/method counts and a small
set of phrases that must not reappear. It uses only the Python standard library
and exits non-zero on any mismatch.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOC_FILES = [
    ROOT / "README.md",
    ROOT / "SECURITY.md",
    *sorted((ROOT / "docs").rglob("*.md")),
]
WIT_PATH = ROOT / "wit" / "phira-plugin.wit"
CAPABILITIES_SRC = ROOT / "phira-mp-plus-server" / "src" / "capabilities" / "mod.rs"
SPECS_DIR = ROOT / "phira-mp-plus-server" / "src" / "cli" / "commands" / "specs"
MAIN_RS = ROOT / "phira-mp-plus-server" / "src" / "main.rs"
INSTALL_SH = ROOT / "install.sh"
TESTS_DIR = ROOT / "phira-mp-plus-server" / "tests"
README_BENCHMARK_SCRIPT = ROOT / "scripts" / "update-readme-benchmark.py"
README_BENCHMARK_TEMPLATE = ROOT / "scripts" / "templates" / "readme-benchmark.md"
README_BENCHMARK_START = "<!-- BENCHMARK:START -->"
README_BENCHMARK_END = "<!-- BENCHMARK:END -->"
README_BENCHMARK_PLACEHOLDERS = [
    "VERSION",
    "DATE",
    "PEAK_SESSIONS",
    "PEAK_PLAYING_ROOMS",
    "RAM_AVG",
    "RAM_PEAK",
    "CPU_AVG",
    "CPU_PEAK",
    "CMD_AVG",
    "CMD_PEAK",
    "DURATION",
    "ENVIRONMENT",
]
README_BENCHMARK_SANDBOX_NOTE = "不是服务器容量承诺或 SLO"

CONFIG_SCHEMA = ROOT / "docs" / "operations" / "config-schema.json"
CONFIG_REFERENCE = ROOT / "docs" / "reference" / "config.md"
SERVER_CONFIG = ROOT / "server_config.yml"
SERVER_CONFIG_RS = (
    ROOT / "phira-mp-plus-server" / "src" / "server" / "config.rs"
)

CONFIG_TIERS = ("necessary", "main", "side")
CONFIG_TIER_COUNTS = {"necessary": 6, "main": 19, "side": 19}
CONFIG_TIER_KEYS = {
    "necessary": {
        "database_url",
        "embedded_postgres",
        "port",
        "http_port",
        "http_bind_address",
        "phira_api_endpoint",
    },
    "main": {
        "max_rooms",
        "max_users_per_room",
        "ready_countdown_secs",
        "playing_timeout_offset_secs",
        "room_creation_enabled",
        "chat_enabled",
        "chat_history_limit",
        "play_history_cache_size",
        "welcome",
        "server_name",
        "admin_phira_ids",
        "monitors",
        "filtered_player_ids",
        "openuds",
        "connection_rate_limit",
        "connection_rate_window",
        "auto_update",
        "log_retention_days",
        "plugins_dir",
    },
    "side": {
        "profile",
        "max_sessions",
        "max_pending_auth",
        "graceful_shutdown_timeout_secs",
        "cors_allow_origins",
        "trusted_forwarded_http_port",
        "proxy_allow_cidr",
        "db_max_connections",
        "db_acquire_timeout_ms",
        "db_statement_timeout_ms",
        "db_lock_timeout_ms",
        "db_idle_in_transaction_timeout_ms",
        "extensions_file",
        "cli_enabled",
        "table_retention",
        "wasm_runtime",
        "runtime",
        "idle",
        "compatibility",
    },
}
CONFIG_REFERENCE_HEADINGS = {
    "necessary": "### necessary（必要）",
    "main": "### main（常用）",
    "side": "### side（高级）",
}
SERVER_CONFIG_HEADINGS = {
    "necessary": "# ═══ 1. 必要配置（necessary）═══",
    "main": "# ═══ 2. 常用配置（main）═══",
    "side": "# ═══ 3. 高级配置（side，默认无需修改）═══",
}

# (schema path, expected default, code anchor) where code anchor is
# ("field", name) for an inline Default impl field or ("fn", helper) for a
# default_* helper function in server/config.rs.
CONFIG_DEFAULT_SAMPLES = [
    (("port",), 12346, ("field", "port")),
    (("http_port",), 12347, ("fn", "default_http_port")),
    (("max_sessions",), 4096, ("fn", "default_max_sessions")),
    (("max_pending_auth",), 256, ("fn", "default_max_pending_auth")),
    (("ready_countdown_secs",), 60, ("fn", "default_ready_countdown_secs")),
    (
        ("playing_timeout_offset_secs",),
        60,
        ("fn", "default_playing_timeout_offset_secs"),
    ),
    (
        ("graceful_shutdown_timeout_secs",),
        20,
        ("fn", "default_graceful_shutdown_timeout_secs"),
    ),
    (("log_retention_days",), 7, ("fn", "default_log_retention_days")),
    (("db_max_connections",), 10, ("fn", "default_db_max_connections")),
    (("connection_rate_limit",), 30, ("field", "connection_rate_limit")),
    (("connection_rate_window",), 10, ("field", "connection_rate_window")),
    (
        ("runtime", "persistence_queue_capacity"),
        2048,
        ("fn", "default_runtime_persistence_queue_capacity"),
    ),
    (
        ("compatibility", "session_command_deadline_ms"),
        4500,
        ("fn", "default_session_command_deadline_ms"),
    ),
    (
        ("compatibility", "commit_response_reserve_ms"),
        1000,
        ("fn", "default_commit_response_reserve_ms"),
    ),
    (
        ("compatibility", "auth_deadline_ms"),
        5000,
        ("fn", "default_auth_deadline_ms"),
    ),
    (
        ("compatibility", "gate_max_pending_events"),
        256,
        ("fn", "default_gate_max_pending_events"),
    ),
    (
        ("compatibility", "gate_max_pending_bytes"),
        1048576,
        ("fn", "default_gate_max_pending_bytes"),
    ),
    (
        ("compatibility", "gate_max_auth_duration_ms"),
        8000,
        ("fn", "default_gate_max_auth_duration_ms"),
    ),
]

CONFIG_RANGE_SAMPLES = {
    ("compatibility", "minimum_response_latency_ms"): (0, 1000),
    ("compatibility", "session_command_deadline_ms"): (100, 6000),
    ("compatibility", "commit_response_reserve_ms"): (200, 2500),
    ("compatibility", "auth_deadline_ms"): (1000, 6500),
    ("compatibility", "gate_max_pending_events"): (64, 4096),
    ("compatibility", "gate_max_pending_bytes"): (65536, 8388608),
    ("compatibility", "gate_max_auth_duration_ms"): (1000, 15000),
    ("compatibility", "protocol_hack_delay_ms"): (0, 1000),
}

FORBIDDEN_PHRASES = [
    "round_data_retention_days",
    "touch_judge_retention_days",
    "--trusted-forwarded-http-port",
    "persistence_wal_path",
    "persistence_dead_letter_path",
    "--allow-empty",
    "留空时自动连接",
    # The SDK/guest trait generated by WIT is `Guest`; `PhiraPluginV3` is a
    # host-side Rust type and does not exist in guest examples.
    "PhiraPluginV3",
    # Auto-update no longer spawns a replacement process; it exits with code
    # 10 and needs an external restart.
    "spawn 新进程接管",
]

failures: list[str] = []


def fail(message: str) -> None:
    failures.append(message)


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def rel(path: Path) -> str:
    return path.relative_to(ROOT).as_posix()


def doc_texts():
    for path in DOC_FILES:
        yield path, read(path)


def check_links() -> None:
    link_re = re.compile(r'!?\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)')
    for path, text in doc_texts():
        for match in link_re.finditer(text):
            target = match.group(1).strip()
            if not target or target.startswith(
                ("#", "http://", "https://", "mailto:", "tel:")
            ):
                continue
            target = target.split("#", 1)[0].split("?", 1)[0].strip("<>")
            if not target:
                continue
            resolved = (path.parent / target).resolve()
            if not resolved.is_relative_to(ROOT):
                fail(f"{rel(path)}: link escapes the repository: {match.group(0)}")
            elif not resolved.exists():
                fail(f"{rel(path)}: broken markdown link: {target}")


def check_repo_paths() -> None:
    doc_path_re = re.compile(r"(?<![\w/.-])(docs/[A-Za-z0-9_./-]+)")
    src_path_re = re.compile(r"(?<![\w/.-])(src/[A-Za-z0-9_./-]+)")
    scripts_path_re = re.compile(r"(?<![\w/.-])(scripts/[A-Za-z0-9_./-]+)")
    for path, text in doc_texts():
        for regex, base in (
            (doc_path_re, ROOT),
            (src_path_re, ROOT / "phira-mp-plus-server"),
            (scripts_path_re, ROOT),
        ):
            for match in regex.finditer(text):
                target = match.group(1).rstrip(".,;:!?)]}")
                if "*" in target or "..." in target:
                    continue
                if not (base / target).exists():
                    fail(f"{rel(path)}: documented path does not exist: {match.group(1)}")


def check_test_targets() -> None:
    test_re = re.compile(r"cargo\s+test\b[^\n`]*?--test\s+([A-Za-z0-9_-]+)")
    for path, text in doc_texts():
        for match in test_re.finditer(text):
            target = match.group(1)
            if not (TESTS_DIR / f"{target}.rs").is_file():
                fail(
                    f"{rel(path)}: cargo test target '{target}' has no "
                    f"phira-mp-plus-server/tests/{target}.rs"
                )


def installer_options() -> set[str]:
    text = read(INSTALL_SH)
    usage_start = text.find("usage()")
    usage_end = text.find("USAGE", usage_start)
    usage = text[usage_start:usage_end] if usage_start >= 0 else text
    options = set(re.findall(r"--[a-z][a-z0-9-]*", usage))
    options.update(re.findall(r"--[a-z][a-z0-9-]*", text))
    return options


def check_install_options() -> None:
    supported = installer_options()
    text = read(ROOT / "docs" / "deployment.md")
    section_start = text.find("## 一键安装与生命周期")
    if section_start < 0:
        fail("docs/deployment.md: missing install lifecycle section")
        return
    section_end = text.find("\n## ", section_start + 1)
    section = text[section_start:section_end if section_end >= 0 else len(text)]
    documented = set(re.findall(r"--[a-z][a-z0-9-]*", section))
    for line in text.splitlines():
        if "install.sh" in line:
            documented.update(re.findall(r"--[a-z][a-z0-9-]*", line))
    for option in sorted(documented - supported):
        fail(f"docs/deployment.md: install.sh does not support option {option}")


def main_rs_long_options() -> set[str]:
    text = read(MAIN_RS)
    options = {"--help", "--version"}  # clap-generated
    arg_re = re.compile(
        r"#\[arg\((?P<attrs>.*?)\)\]\s*(?:pub\s+)?(?P<field>[a-z_][a-z0-9_]*)\s*:",
        re.S,
    )
    for match in arg_re.finditer(text):
        attrs = match.group("attrs")
        explicit = re.search(r'long\s*=\s*"([^"]+)"', attrs)
        if explicit:
            options.add(f"--{explicit.group(1)}")
        elif re.search(r"\blong\b", attrs):
            options.add(f"--{match.group('field').replace('_', '-')}")
    return options


def check_startup_options() -> None:
    supported = main_rs_long_options()
    block_re = re.compile(
        r"```[^\n]*\n(pmpd \[OPTIONS\].*?)```", re.S
    )
    for path, text in doc_texts():
        for match in block_re.finditer(text):
            for option in re.findall(r"--[a-z][a-z0-9-]*", match.group(1)):
                if option not in supported:
                    fail(
                        f"{rel(path)}: startup option {option} is not defined in main.rs"
                    )
            for short in re.findall(r"^\s+(-[A-Za-z]), --", match.group(1), re.M):
                if short not in {"-p", "-d", "-e", "-l", "-m", "-c", "-h", "-V"}:
                    fail(f"{rel(path)}: unexpected short option {short}")


def extract_body(text: str, open_brace: int) -> str:
    depth = 0
    for index in range(open_brace, len(text)):
        char = text[index]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace + 1 : index]
    raise ValueError("unbalanced braces")


def wit_layout() -> tuple[dict[str, int], int, int]:
    text = read(WIT_PATH)
    interfaces: dict[str, int] = {}
    for match in re.finditer(r"(?m)^\s*interface\s+([a-z0-9-]+)\s*\{", text):
        body = extract_body(text, match.end() - 1)
        interfaces[match.group(1)] = len(
            re.findall(r"(?m)^\s{4,}([a-z][a-z0-9-]*)\s*:\s*func\(", body)
        )
    world = re.search(r"(?m)^\s*world\s+[a-z0-9-]+\s*\{", text)
    if not world:
        raise ValueError("WIT world not found")
    world_body = extract_body(text, world.end() - 1)
    exports = len(re.findall(r"(?m)^\s*export\s+[a-z0-9-]+\s*:", world_body))
    return interfaces, sum(interfaces.values()), exports


def check_wit_counts() -> None:
    interfaces, host_functions, exports = wit_layout()
    if len(interfaces) != 16:
        fail(f"wit/phira-plugin.wit: expected 16 interfaces, found {len(interfaces)}")
    if interfaces.get("phira-room-mgmt") != 10:
        fail(
            "wit/phira-plugin.wit: phira-room-mgmt method count is "
            f"{interfaces.get('phira-room-mgmt')}, expected 10"
        )
    if interfaces.get("phira-tcp") != 7:
        fail(
            "wit/phira-plugin.wit: phira-tcp method count is "
            f"{interfaces.get('phira-tcp')}, expected 7"
        )
    runtime_total = interfaces.get("phira-runtime", 0) + exports
    if runtime_total != 8:
        fail(
            "wit/phira-plugin.wit: phira-runtime method+export count is "
            f"{runtime_total}, expected 8 (3 methods + 5 exports)"
        )
    if host_functions != 72:
        fail(f"wit/phira-plugin.wit: expected 72 host functions, found {host_functions}")

    readme = read(ROOT / "README.md")
    if "(16 interfaces)" not in readme and "16 接口" not in readme:
        fail("README.md: must state the 16-interface WIT ABI")
    if re.search(r"1[0-5]\s*(?:interfaces|接口)", readme):
        fail("README.md: stale WIT interface count")

    api = read(ROOT / "docs" / "api.md")
    overview = api.split("### 接口概览", 1)
    if len(overview) != 2:
        fail("docs/api.md: missing 接口概览 section")
        return
    table = overview[1].split("\n### ", 1)[0]
    rows = dict(
        (name, int(count))
        for name, count in re.findall(
            r"(?m)^\|\s*(phira-[a-z0-9-]+)\s*\|\s*(\d+)\s*\|", table
        )
    )
    if set(rows) != set(interfaces):
        missing = sorted(set(interfaces) - set(rows))
        extra = sorted(set(rows) - set(interfaces))
        fail(f"docs/api.md: interface table drift (missing={missing}, extra={extra})")
    for name, expected in interfaces.items():
        documented = rows.get(name)
        wanted = expected + exports if name == "phira-runtime" else expected
        if documented != wanted:
            fail(
                f"docs/api.md: {name} documented as {documented}, expected {wanted}"
            )

    plugin_dev = read(ROOT / "docs" / "plugin-dev.md")
    if "16 个接口" not in plugin_dev or "72 个宿主函数" not in plugin_dev:
        fail("docs/plugin-dev.md: must state 16 interfaces and 72 host functions")
    if re.search(r"1[0-5]\s*个接口", plugin_dev):
        fail("docs/plugin-dev.md: stale WIT interface count")


def capability_catalog() -> dict[str, tuple[bool, list[str]]]:
    """Parse the inline capability table (the single declaration source)."""
    text = read(CAPABILITIES_SRC)
    entries: dict[str, tuple[bool, list[str]]] = {}
    for match in re.finditer(
        r'"([a-z0-9.\-]+)"\s*=>\s*\{\s*sensitive:\s*(true|false),\s*'
        r'description:\s*"(?:[^"\\]|\\.)*",\s*wit_functions:\s*\[(.*?)\],\s*\}',
        text,
        re.S,
    ):
        name = match.group(1)
        if name in entries:
            fail(f"capabilities/mod.rs: duplicate capability declaration '{name}'")
        entries[name] = (
            match.group(2) == "true",
            re.findall(r'"([^"]+)"', match.group(3)),
        )
    return entries


def capability_doc_methods(cell: str) -> set[str]:
    """Extract `interface.method` entries from a Capability 映射表 cell."""
    return {
        f"{iface}.{method}"
        for iface, method in re.findall(r"([a-z][a-z0-9-]*)\.`([a-z0-9-]+)`", cell)
    }


def check_capability_declarations() -> None:
    """Keep the inline capability table and its published docs in sync.

    `phira-mp-plus-server/src/capabilities/mod.rs` is the single declaration
    source; `docs/api.md` §三, `docs/plugin-dev.md` and `docs/features.md`
    must not drift from it, and `scripts/docgen.sh` must not keep a second
    hard-coded mapping table.
    """
    catalog = capability_catalog()
    if len(catalog) != 16:
        fail(f"capabilities/mod.rs: expected 16 capabilities, found {len(catalog)}")
    all_names = set(catalog)
    defaults = {name for name, (sensitive, _) in catalog.items() if not sensitive}

    api = read(ROOT / "docs" / "api.md")
    sections = api.split("## 三、Capability 映射表", 1)
    if len(sections) != 2:
        fail("docs/api.md: missing Capability 映射表 section")
    else:
        body = sections[1].split("\n---", 1)[0]
        documented: dict[str, tuple[bool, set[str]]] = {}
        for line in body.splitlines():
            match = re.match(
                r"\|\s*`([a-z0-9.\-]+)`\s*\|\s*(.*?)\s*\|\s*(✅|❌)", line
            )
            if match:
                documented[match.group(1)] = (
                    match.group(3) == "✅",
                    capability_doc_methods(match.group(2)),
                )
        if set(documented) != all_names:
            fail(
                "docs/api.md: Capability 映射表 drift: "
                f"missing={sorted(all_names - set(documented))}, "
                f"extra={sorted(set(documented) - all_names)}"
            )
        for name in sorted(all_names & set(documented)):
            sensitive, wits = catalog[name]
            is_default, doc_wits = documented[name]
            if is_default != (not sensitive):
                fail(
                    f"docs/api.md: capability '{name}' default-grant marker "
                    "disagrees with capabilities/mod.rs"
                )
            if doc_wits != set(wits):
                fail(
                    f"docs/api.md: capability '{name}' WIT functions drift: "
                    f"docs-only={sorted(doc_wits - set(wits))}, "
                    f"catalog-only={sorted(set(wits) - doc_wits)}"
                )

    plugin_dev = read(ROOT / "docs" / "plugin-dev.md")
    allowed = re.search(r"允许值为 ([^。]*)。", plugin_dev)
    if not allowed:
        fail("docs/plugin-dev.md: missing 允许值为 ... capability list")
    else:
        listed = set(re.findall(r"`([a-z0-9.\-]+)`", allowed.group(1)))
        if listed != all_names:
            fail(
                "docs/plugin-dev.md: capability list drift: "
                f"missing={sorted(all_names - listed)}, extra={sorted(listed - all_names)}"
            )
    default_line = re.search(r"仅获得 ([^；]*?)；其余能力", plugin_dev)
    if not default_line:
        fail("docs/plugin-dev.md: missing default capability grant sentence")
    else:
        listed = set(re.findall(r"`([a-z0-9.\-]+)`", default_line.group(1)))
        if listed != defaults:
            fail(
                "docs/plugin-dev.md: default grant drift: "
                f"missing={sorted(defaults - listed)}, extra={sorted(listed - defaults)}"
            )

    features = read(ROOT / "docs" / "features.md")
    count = re.search(r"（(\d+) 个可声明能力）", features)
    if not count:
        fail("docs/features.md: missing （N 个可声明能力） count")
    elif int(count.group(1)) != len(catalog):
        fail(
            f"docs/features.md: declares {count.group(1)} capabilities, "
            f"catalog has {len(catalog)}"
        )

    docgen = read(ROOT / "scripts" / "docgen.sh")
    for stale in ("default_caps = {", 'all_caps = ["', "def resolve_cap("):
        if stale in docgen:
            fail(
                "scripts/docgen.sh: duplicated capability declaration "
                f"({stale!r}); derive it from docs/api.md"
            )


def command_names() -> set[str]:
    text = "\n".join(read(path) for path in sorted(SPECS_DIR.glob("*.rs")))
    return set(re.findall(r'CommandSpec::new\(\s*"([^"]+)"', text))


def command_matches(usage: str, commands: set[str]) -> bool:
    tokens = usage.split()
    while tokens and (tokens[-1].startswith(("<", "[")) or tokens[-1] in {"-y"}):
        tokens.pop()
    for end in range(len(tokens), 0, -1):
        if " ".join(tokens[:end]) in commands:
            return True
    return False


def check_cli_commands() -> None:
    commands = command_names()
    cli = read(ROOT / "docs" / "cli.md")
    for usage in re.findall(r"(?m)^### `([^`]+)`", cli):
        if not command_matches(usage, commands):
            fail(f"docs/cli.md: command heading is not in command_registry: {usage}")

    errors = read(ROOT / "docs" / "development" / "error-codes.en.md")
    section = errors.split("## CLI Command Reference", 1)
    if len(section) != 2:
        fail("docs/development/error-codes.en.md: missing CLI reference section")
        return
    section = section[1].split("## Error Message Format", 1)[0]
    for usage in re.findall(r"(?m)^\|\s*`([^`]+)`\s*\|", section):
        if usage.startswith("pmp-admin "):
            continue
        if not command_matches(usage, commands):
            fail(
                "docs/development/error-codes.en.md: command is not in "
                f"command_registry: {usage}"
            )


def check_forbidden_phrases() -> None:
    for path, text in doc_texts():
        for phrase in FORBIDDEN_PHRASES:
            if phrase in text:
                fail(f"{rel(path)}: forbidden stale phrase: {phrase}")


def check_readme_benchmark_section() -> None:
    """Structural check for the auto-generated README benchmark block.

    This does not run a benchmark. It only verifies that the generator and
    template exist, that the generator is syntactically valid Python, and that
    README keeps exactly one marker pair with the sandbox disclaimer.
    """
    if not README_BENCHMARK_SCRIPT.is_file():
        fail(f"missing README benchmark updater: {rel(README_BENCHMARK_SCRIPT)}")
    else:
        try:
            compile(
                read(README_BENCHMARK_SCRIPT),
                str(README_BENCHMARK_SCRIPT),
                "exec",
            )
        except SyntaxError as exc:
            fail(
                f"{rel(README_BENCHMARK_SCRIPT)}: Python syntax error at "
                f"line {exc.lineno}: {exc.msg}"
            )

    if not README_BENCHMARK_TEMPLATE.is_file():
        fail(f"missing README benchmark template: {rel(README_BENCHMARK_TEMPLATE)}")
    else:
        template = read(README_BENCHMARK_TEMPLATE)
        for placeholder in README_BENCHMARK_PLACEHOLDERS:
            if f"${{{placeholder}}}" not in template:
                fail(
                    f"{rel(README_BENCHMARK_TEMPLATE)}: missing placeholder "
                    f"${{{placeholder}}}"
                )

    readme = read(ROOT / "README.md")
    starts = readme.count(README_BENCHMARK_START)
    ends = readme.count(README_BENCHMARK_END)
    if starts != 1 or ends != 1:
        fail(
            "README.md: benchmark markers must occur exactly once "
            f"(START={starts}, END={ends})"
        )
        return
    start = readme.index(README_BENCHMARK_START) + len(README_BENCHMARK_START)
    end = readme.index(README_BENCHMARK_END)
    if end <= start:
        fail("README.md: BENCHMARK:START must precede BENCHMARK:END")
        return
    block = readme[start:end]
    if README_BENCHMARK_SANDBOX_NOTE not in block:
        fail(
            "README.md: benchmark block must contain the sandbox disclaimer "
            f"'{README_BENCHMARK_SANDBOX_NOTE}'"
        )



def config_schema_default(schema: dict, path: tuple[str, ...]):
    """Return (found, value) for the schema `default` at a property path."""
    node = schema
    for part in path:
        properties = node.get("properties") if isinstance(node, dict) else None
        if not isinstance(properties, dict) or part not in properties:
            return False, None
        node = properties[part]
    if isinstance(node, dict) and "default" in node:
        return True, node["default"]
    return False, None


def config_yaml_top_level_keys(text: str) -> set[str]:
    """Collect top-level keys from active or commented YAML lines."""
    keys: set[str] = set()
    for raw in text.splitlines():
        if not raw.strip():
            continue
        uncommented = re.sub(r"^#\s?", "", raw)
        match = re.match(r"^([a-z][a-z0-9_]*)\s*:", uncommented)
        if match:
            keys.add(match.group(1))
    return keys


def config_split_sections(
    text: str, headings: dict[str, str], source: str
) -> dict[str, str] | None:
    positions: list[tuple[int, str]] = []
    for tier in CONFIG_TIERS:
        heading = headings[tier]
        count = text.count(heading)
        if count != 1:
            fail(
                f"{source}: tier heading for '{tier}' must occur exactly once "
                f"(found {count}): {heading}"
            )
            return None
        positions.append((text.index(heading), tier))
    if positions != sorted(positions):
        fail(
            f"{source}: tier headings must appear in order "
            f"{', '.join(CONFIG_TIERS)}"
        )
        return None
    positions.sort()
    boundaries = [pos + len(headings[tier]) for pos, tier in positions]
    sections: dict[str, str] = {}
    for index, (pos, tier) in enumerate(positions):
        start = boundaries[index]
        if index + 1 < len(positions):
            end = positions[index + 1][0]
        else:
            match = re.search(r"(?m)^## ", text[start:])
            end = start + match.start() if match else len(text)
        sections[tier] = text[start:end]
    return sections


def config_reference_rows(section: str) -> dict[str, str]:
    rows: dict[str, str] = {}
    for line in section.splitlines():
        match = re.match(r"^\|\s*`([a-z][a-z0-9_]*)`\s*\|", line)
        if not match:
            continue
        cells = line.split("|")
        rows[match.group(1)] = cells[3].strip() if len(cells) > 3 else ""
    return rows


def doc_default_token(cell: str) -> str:
    raw = cell.strip()
    match = re.match(r"`([^`]*)`", raw)
    if match:
        return match.group(1).strip()
    return raw.split()[0].strip() if raw else ""


def config_doc_default_matches(value: object, cell: str) -> bool | None:
    """Compare a schema default with the reference table default cell.

    Returns None when the value is an object (documented in a dedicated
    section/table rather than as a compact literal).
    """
    raw = cell.strip()
    if isinstance(value, dict):
        return None
    if isinstance(value, list):
        token = doc_default_token(raw)
        try:
            return json.loads(token) == value
        except json.JSONDecodeError:
            compact = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
            return token.replace(" ", "") == compact
    if value is None:
        return raw in {"无", "未设置", "不限制"}
    if isinstance(value, bool):
        return doc_default_token(raw) == ("true" if value else "false")
    if isinstance(value, (int, float)):
        return doc_default_token(raw) == str(value)
    if isinstance(value, str):
        token = doc_default_token(raw)
        if value == "":
            return token in {'""', "''"}
        return token == value
    return None


def rust_fn_body(source: str, name: str) -> str | None:
    match = re.search(rf"fn\s+{re.escape(name)}\s*\(\)[^{{]*\{{", source)
    if not match:
        return None
    depth = 0
    for index in range(match.end() - 1, len(source)):
        char = source[index]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return source[match.end() : index]
    return None


def check_config_nested_tiers(
    path: str, spec: dict, inherited_tier: str
) -> None:
    properties = spec.get("properties")
    if not isinstance(properties, dict):
        return
    for name, child in properties.items():
        if not isinstance(child, dict):
            continue
        child_path = f"{path}.{name}"
        child_tier = child.get("x-pmp-tier")
        if child_tier is not None and child_tier not in CONFIG_TIERS:
            fail(
                f"docs/operations/config-schema.json: {child_path} has invalid "
                f"x-pmp-tier '{child_tier}'"
            )
        if child_tier is not None and child_tier != inherited_tier:
            fail(
                f"docs/operations/config-schema.json: nested group {child_path} "
                f"tier '{child_tier}' overrides inherited tier '{inherited_tier}'"
            )
        if isinstance(child.get("properties"), dict):
            if child_tier is None:
                fail(
                    "docs/operations/config-schema.json: nested group "
                    f"{child_path} missing x-pmp-tier"
                )
            check_config_nested_tiers(
                child_path, child, child_tier or inherited_tier
            )


def check_config_drift() -> None:
    """Keep the config schema, code defaults, template and reference in sync.

    Checks schema top-level keys and tier metadata against server_config.yml,
    docs/reference/config.md and CONFIG_SUMMARY_ROWS, samples key default
    values from server/config.rs, and guards the forbidden schema fields.
    """
    for path in (
        CONFIG_SCHEMA,
        CONFIG_REFERENCE,
        SERVER_CONFIG,
        SERVER_CONFIG_RS,
    ):
        if not path.is_file():
            fail(f"missing config source file: {rel(path)}")
            return

    try:
        schema = json.loads(read(CONFIG_SCHEMA))
    except json.JSONDecodeError as exc:
        fail(f"{rel(CONFIG_SCHEMA)}: invalid JSON at line {exc.lineno}: {exc.msg}")
        return
    if not isinstance(schema, dict) or not isinstance(schema.get("properties"), dict):
        fail(f"{rel(CONFIG_SCHEMA)}: missing top-level properties object")
        return
    properties: dict[str, dict] = schema["properties"]
    schema_text = read(CONFIG_SCHEMA)
    if "config_version" in schema_text:
        fail(f"{rel(CONFIG_SCHEMA)}: must not invent config_version")
    if re.search(r'"required"\s*:\s*\[\s*"time_col"\s*\]', schema_text):
        fail(f"{rel(CONFIG_SCHEMA)}: table_retention.time_col must not be required")
    if schema.get("additionalProperties") is not True:
        fail(f"{rel(CONFIG_SCHEMA)}: additionalProperties must stay true")

    expected_by_key = {
        key: tier for tier in CONFIG_TIERS for key in CONFIG_TIER_KEYS[tier]
    }
    if set(expected_by_key) != set(properties):
        fail(
            f"{rel(CONFIG_SCHEMA)}: top-level key set drift: "
            f"missing={sorted(set(expected_by_key) - set(properties))}, "
            f"extra={sorted(set(properties) - set(expected_by_key))}"
        )
    counts = {tier: 0 for tier in CONFIG_TIERS}
    for key, spec in properties.items():
        if not isinstance(spec, dict):
            fail(f"{rel(CONFIG_SCHEMA)}: property '{key}' is not an object")
            continue
        tier = spec.get("x-pmp-tier")
        if tier not in CONFIG_TIERS:
            fail(
                f"{rel(CONFIG_SCHEMA)}: key '{key}' missing/invalid x-pmp-tier "
                f"(found {tier!r})"
            )
            continue
        counts[tier] += 1
        if key in expected_by_key and tier != expected_by_key[key]:
            fail(
                f"{rel(CONFIG_SCHEMA)}: key '{key}' tier '{tier}' disagrees "
                f"with expected tier '{expected_by_key[key]}'"
            )
        check_config_nested_tiers(key, spec, tier)
    for tier in CONFIG_TIERS:
        expected = CONFIG_TIER_COUNTS[tier]
        if counts[tier] != expected:
            fail(
                f"{rel(CONFIG_SCHEMA)}: tier '{tier}' has {counts[tier]} "
                f"top-level keys, expected {expected}"
            )

    # server_config.yml: keys and three tier sections.
    yaml_text = read(SERVER_CONFIG)
    yaml_keys = config_yaml_top_level_keys(yaml_text)
    if yaml_keys != set(properties):
        fail(
            f"{rel(SERVER_CONFIG)}: top-level key set drift vs schema: "
            f"missing={sorted(set(properties) - yaml_keys)}, "
            f"extra={sorted(yaml_keys - set(properties))}"
        )
    yaml_sections = config_split_sections(
        yaml_text, SERVER_CONFIG_HEADINGS, rel(SERVER_CONFIG)
    )
    if yaml_sections is not None:
        for tier in CONFIG_TIERS:
            found = config_yaml_top_level_keys(yaml_sections[tier])
            expected = CONFIG_TIER_KEYS[tier]
            if found != expected:
                fail(
                    f"{rel(SERVER_CONFIG)}: tier section '{tier}' key drift: "
                    f"missing={sorted(expected - found)}, "
                    f"unexpected={sorted(found - expected)}"
                )

    # docs/reference/config.md: grouped tables and default values.
    doc_text = read(CONFIG_REFERENCE)
    doc_sections = config_split_sections(
        doc_text, CONFIG_REFERENCE_HEADINGS, rel(CONFIG_REFERENCE)
    )
    doc_defaults: dict[str, str] = {}
    if doc_sections is not None:
        for tier in CONFIG_TIERS:
            rows = config_reference_rows(doc_sections[tier])
            expected = CONFIG_TIER_KEYS[tier]
            if set(rows) != expected:
                fail(
                    f"{rel(CONFIG_REFERENCE)}: tier section '{tier}' table drift: "
                    f"missing={sorted(expected - set(rows))}, "
                    f"unexpected={sorted(set(rows) - expected)}"
                )
            for key, cell in rows.items():
                if key in doc_defaults:
                    fail(
                        f"{rel(CONFIG_REFERENCE)}: key '{key}' is documented in "
                        "multiple tier sections"
                    )
                doc_defaults[key] = cell
    for key, spec in properties.items():
        if not isinstance(spec, dict) or "default" not in spec:
            continue
        if key not in doc_defaults:
            fail(f"{rel(CONFIG_REFERENCE)}: key '{key}' missing from config table")
            continue
        matches = config_doc_default_matches(spec["default"], doc_defaults[key])
        if matches is False:
            fail(
                f"{rel(CONFIG_REFERENCE)}: key '{key}' default cell "
                f"'{doc_defaults[key]}' does not match schema default "
                f"{spec['default']!r}"
            )

    # CONFIG_SUMMARY_ROWS in main.rs must agree with schema tiers.
    main_text = read(MAIN_RS)
    match = re.search(
        r"const CONFIG_SUMMARY_ROWS: &\[\(&str, &str\)\] = &\[(.*?)\];",
        main_text,
        re.S,
    )
    if not match:
        fail("phira-mp-plus-server/src/main.rs: CONFIG_SUMMARY_ROWS not found")
    else:
        rows = re.findall(r'\("([^"]+)",\s*"(necessary|main|side)"\)', match.group(1))
        if not rows:
            fail(
                "phira-mp-plus-server/src/main.rs: CONFIG_SUMMARY_ROWS is empty "
                "or unparseable"
            )
        for row_path, row_tier in rows:
            root = row_path.split(".", 1)[0]
            spec = properties.get(root)
            if not isinstance(spec, dict):
                fail(
                    "phira-mp-plus-server/src/main.rs: CONFIG_SUMMARY_ROWS key "
                    f"'{row_path}' has no schema root '{root}'"
                )
                continue
            expected_tier = spec.get("x-pmp-tier")
            if row_tier != expected_tier:
                fail(
                    f"{rel(MAIN_RS)}: CONFIG_SUMMARY_ROWS '{row_path}' tier "
                    f"'{row_tier}' != schema tier '{expected_tier}'"
                )
            node = spec
            for part in row_path.split(".")[1:]:
                nested = node.get("properties") if isinstance(node, dict) else None
                node = nested.get(part) if isinstance(nested, dict) else None
                if not isinstance(node, dict):
                    fail(
                        f"{rel(MAIN_RS)}: CONFIG_SUMMARY_ROWS path '{row_path}' "
                        "is not described by the schema"
                    )
                    break

    # Schema default values sampled against server/config.rs and docs.
    config_rs = read(SERVER_CONFIG_RS)
    for path, expected, anchor in CONFIG_DEFAULT_SAMPLES:
        root = path[0]
        found, actual = config_schema_default(schema, path)
        dotted = ".".join(path)
        if not found:
            fail(f"{rel(CONFIG_SCHEMA)}: {dotted} missing default")
        elif actual != expected:
            fail(
                f"{rel(CONFIG_SCHEMA)}: {dotted} default {actual!r}, "
                f"expected {expected!r}"
            )
        kind, name = anchor
        if kind == "field":
            if not re.search(
                rf"(?<![A-Za-z0-9_]){re.escape(name)}:\s*{expected}\b",
                config_rs,
            ):
                fail(
                    f"{rel(SERVER_CONFIG_RS)}: {name} default does not match "
                    f"schema default {expected}"
                )
        else:
            body = rust_fn_body(config_rs, name)
            if body is None:
                fail(f"{rel(SERVER_CONFIG_RS)}: default helper '{name}' not found")
            else:
                cleaned = re.sub(r"//[^\n]*", "", body).replace("_", "")
                if not re.search(rf"(?<![\w.]){expected}(?![\w.])", cleaned):
                    fail(
                        f"{rel(SERVER_CONFIG_RS)}: {name}() default does not "
                        f"match schema default {expected}"
                    )
        leaf = path[-1]
        if not re.search(
            rf"(?m)^\s*(?:#\s*)?{re.escape(leaf)}\s*:\s*{expected}\b", yaml_text
        ):
            fail(
                f"{rel(SERVER_CONFIG)}: sample default {dotted}={expected} "
                "not documented as key: value"
            )
        if not re.search(
            rf"(?m)(?:[^\n]*\b{re.escape(leaf)}\b[^\n]*\b{expected}\b"
            rf"|[^\n]*\b{expected}\b[^\n]*\b{re.escape(leaf)}\b)",
            doc_text,
        ):
            fail(
                f"{rel(CONFIG_REFERENCE)}: sample default {dotted}={expected} "
                "not documented"
            )

    # Schema range samples must match validate() / documented bounds.
    for path, (min_expected, max_expected) in CONFIG_RANGE_SAMPLES.items():
        node: object = schema
        for part in path:
            nested = node.get("properties") if isinstance(node, dict) else None
            node = nested.get(part) if isinstance(nested, dict) else None
        if not isinstance(node, dict):
            fail(f"{rel(CONFIG_SCHEMA)}: range sample {'.'.join(path)} missing")
            continue
        if "oneOf" in node:
            branches = [
                branch
                for branch in node.get("oneOf", [])
                if isinstance(branch, dict) and branch.get("type") == "integer"
            ]
            node = branches[0] if len(branches) == 1 else {}
        minimum = node.get("minimum")
        maximum = node.get("maximum")
        if (minimum, maximum) != (min_expected, max_expected):
            fail(
                f"{rel(CONFIG_SCHEMA)}: {'.'.join(path)} range "
                f"{minimum}..={maximum}, expected {min_expected}..={max_expected}"
            )


def main() -> int:
    check_links()
    check_repo_paths()
    check_test_targets()
    check_install_options()
    check_startup_options()
    check_wit_counts()
    check_capability_declarations()
    check_cli_commands()
    check_forbidden_phrases()
    check_readme_benchmark_section()
    check_config_drift()

    if failures:
        print(f"docs check failed ({len(failures)} issue(s)):", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    print(
        "docs check passed: links, paths, cargo test targets, install/startup "
        "options, WIT/CLI surfaces, capability table drift, config schema/tier "
        "drift, README benchmark block"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
