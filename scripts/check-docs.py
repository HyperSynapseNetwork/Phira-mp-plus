#!/usr/bin/env python3
"""Check README/docs against the code and repository layout.

The check is intentionally structural: it validates links, paths, test targets,
installer options, CLI command names, WIT interface/method counts and a small
set of phrases that must not reappear. It uses only the Python standard library
and exits non-zero on any mismatch.
"""

from __future__ import annotations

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
README_BENCHMARK_SANDBOX_NOTE = "CI 进程内沙箱，不代表真实网络/数据库容量"

FORBIDDEN_PHRASES = [
    "round_data_retention_days",
    "touch_judge_retention_days",
    "--trusted-forwarded-http-port",
    "留空时自动连接",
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
        r"```[^\n]*\n(phira-mp-plus-server \[OPTIONS\].*?)```", re.S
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


def main() -> int:
    check_links()
    check_repo_paths()
    check_test_targets()
    check_install_options()
    check_startup_options()
    check_wit_counts()
    check_cli_commands()
    check_forbidden_phrases()
    check_readme_benchmark_section()

    if failures:
        print(f"docs check failed ({len(failures)} issue(s)):", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    print(
        "docs check passed: links, paths, cargo test targets, install/startup "
        "options, WIT/CLI surfaces, README benchmark block"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
