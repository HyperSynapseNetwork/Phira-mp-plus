#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Update the README benchmark block from a BenchmarkReport JSON file.

Only the Python standard library is used. The script validates the fields it
renders, substitutes them into ``scripts/templates/readme-benchmark.md`` and
replaces the content between the README markers:

    <!-- BENCHMARK:START -->
    ...
    <!-- BENCHMARK:END -->

The surrounding README is left untouched. Re-running with the same JSON is
idempotent.

Usage:
    update-readme-benchmark.py --input benchmark.json
    update-readme-benchmark.py --input benchmark.json --readme README.md
    update-readme-benchmark.py --self-test
"""

from __future__ import annotations

import argparse
import datetime as datetime
import json
import sys
import tempfile
from pathlib import Path
from string import Template

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_README = ROOT / "README.md"
DEFAULT_TEMPLATE = ROOT / "scripts" / "templates" / "readme-benchmark.md"
START_MARKER = "<!-- BENCHMARK:START -->"
END_MARKER = "<!-- BENCHMARK:END -->"
SANDBOX_NOTE = "不是服务器容量承诺或 SLO"


class UpdateError(RuntimeError):
    """Invalid input report, template or README layout."""


def _as_mapping(value: object, field: str) -> dict:
    if not isinstance(value, dict):
        raise UpdateError(f"{field} must be a JSON object")
    return value


def _as_int(value: object, field: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise UpdateError(f"{field} must be an integer")
    if value < 0:
        raise UpdateError(f"{field} must be non-negative")
    return value


def _as_number(value: object, field: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise UpdateError(f"{field} must be a number")
    if value < 0:
        raise UpdateError(f"{field} must be non-negative")
    return float(value)


def _as_text(value: object, field: str) -> str:
    if not isinstance(value, str):
        raise UpdateError(f"{field} must be a string")
    return value


def _required(mapping: dict, key: str, field: str) -> object:
    if key not in mapping:
        raise UpdateError(f"missing required field: {field}")
    return mapping[key]


def format_bytes(value: int) -> str:
    """Human-readable IEC bytes (RSS values are reported in bytes)."""
    if value >= 1024**3:
        return f"{value / 1024**3:.2f} GiB"
    if value >= 1024**2:
        return f"{value / 1024**2:.1f} MiB"
    if value >= 1024:
        return f"{value / 1024:.1f} KiB"
    return f"{value} B"


def format_duration(seconds: int) -> str:
    hours, remainder = divmod(seconds, 3600)
    minutes, secs = divmod(remainder, 60)
    if hours:
        return f"{hours}h{minutes}m{secs}s"
    if minutes:
        return f"{minutes}m{secs}s"
    return f"{secs}s"


def format_environment(environment: dict) -> str:
    os_name = _as_text(
        _required(environment, "os_name", "environment.os_name"), "environment.os_name"
    )
    os_version = _as_text(
        _required(environment, "os_version", "environment.os_version"),
        "environment.os_version",
    )
    cpu_cores = _as_int(
        _required(environment, "cpu_cores", "environment.cpu_cores"),
        "environment.cpu_cores",
    )
    cpu_model = _as_text(
        _required(environment, "cpu_model", "environment.cpu_model"),
        "environment.cpu_model",
    )
    total_memory = _as_int(
        _required(
            environment, "total_memory_bytes", "environment.total_memory_bytes"
        ),
        "environment.total_memory_bytes",
    )
    kernel_version = _as_text(
        _required(environment, "kernel_version", "environment.kernel_version"),
        "environment.kernel_version",
    )
    rust_version = _as_text(
        _required(environment, "rust_version", "environment.rust_version"),
        "environment.rust_version",
    )
    target_triple = _as_text(
        _required(environment, "target_triple", "environment.target_triple"),
        "environment.target_triple",
    )

    os_label = " ".join(part for part in (os_name.capitalize(), os_version) if part).strip()
    parts = [
        os_label or "unknown OS",
        f"{cpu_cores} vCPU",
        cpu_model or "unknown CPU",
        f"{format_bytes(total_memory)} RAM",
    ]
    if kernel_version:
        parts.append(f"kernel {kernel_version}")
    rust_label = rust_version or "unknown rust"
    if target_triple:
        rust_label += f" ({target_triple})"
    parts.append(rust_label)
    return " · ".join(parts)


def _report_date(report: dict) -> str:
    finished_ms = report.get("finished_at_ms")
    started_ms = report.get("started_at_ms")
    timestamp_ms = finished_ms if isinstance(finished_ms, int) else started_ms
    if isinstance(timestamp_ms, int) and timestamp_ms > 0:
        moment = datetime.datetime.fromtimestamp(
            timestamp_ms / 1000, tz=datetime.timezone.utc
        )
        return moment.strftime("%Y-%m-%d")
    return datetime.datetime.now(tz=datetime.timezone.utc).strftime("%Y-%m-%d")


def render_report(report: dict, template_text: str) -> str:
    """Validate a BenchmarkReport and render the README template."""
    report = _as_mapping(report, "report")
    environment = _as_mapping(
        _required(report, "environment", "environment"), "environment"
    )
    summary = _as_mapping(
        _required(report, "summary", "summary"), "summary"
    )
    avg_commands = _as_number(
        _required(summary, "avg_commands_per_sec", "summary.avg_commands_per_sec"),
        "summary.avg_commands_per_sec",
    )
    peak_commands = _as_number(
        _required(summary, "peak_commands_per_sec", "summary.peak_commands_per_sec"),
        "summary.peak_commands_per_sec",
    )
    # A window maximum cannot be below the run average. Reject reports from an
    # older build that used the trailing cumulative average as the "peak"
    # (README once showed peak 41934 < avg 42050). Allow 1 ppm for float
    # round-trips; a real inversion is far larger.
    if peak_commands + max(1e-9, avg_commands * 1e-6) < avg_commands:
        raise UpdateError(
            "summary.peak_commands_per_sec must be >= summary.avg_commands_per_sec "
            f"(peak={peak_commands}, avg={avg_commands})"
        )

    version = _as_text(
        _required(environment, "version", "environment.version"),
        "environment.version",
    )
    values = {
        "VERSION": version,
        "DATE": _report_date(report),
        "PEAK_SESSIONS": str(
            _as_int(
                _required(report, "peak_sessions", "peak_sessions"), "peak_sessions"
            )
        ),
        "PEAK_PLAYING_ROOMS": str(
            _as_int(
                _required(report, "peak_playing_rooms", "peak_playing_rooms"),
                "peak_playing_rooms",
            )
        ),
        "RAM_AVG": format_bytes(
            _as_int(
                _required(report, "ram_avg_bytes", "ram_avg_bytes"),
                "ram_avg_bytes",
            )
        ),
        "RAM_PEAK": format_bytes(
            _as_int(
                _required(report, "ram_peak_bytes", "ram_peak_bytes"),
                "ram_peak_bytes",
            )
        ),
        "CPU_AVG": f"{_as_number(_required(report, 'cpu_avg_pct', 'cpu_avg_pct'), 'cpu_avg_pct'):.1f}%",
        "CPU_PEAK": f"{_as_number(_required(report, 'cpu_peak_pct', 'cpu_peak_pct'), 'cpu_peak_pct'):.1f}%",
        "CMD_AVG": f"{avg_commands:.1f} cmd/s",
        "CMD_PEAK": f"{peak_commands:.1f} cmd/s",
        "DURATION": format_duration(
            _as_int(
                _required(summary, "duration_secs", "summary.duration_secs"),
                "summary.duration_secs",
            )
        ),
        "ENVIRONMENT": format_environment(environment),
    }

    try:
        rendered = Template(template_text).substitute(values)
    except KeyError as exc:
        raise UpdateError(f"template uses unknown placeholder: ${{{exc.args[0]}}}") from exc

    if SANDBOX_NOTE not in rendered:
        raise UpdateError(
            "rendered template must contain the sandbox evidence boundary: "
            f"'{SANDBOX_NOTE}'"
        )
    return rendered.strip() + "\n"


def replace_readme_block(readme_text: str, rendered_block: str) -> str:
    starts = readme_text.count(START_MARKER)
    ends = readme_text.count(END_MARKER)
    if starts != 1 or ends != 1:
        raise UpdateError(
            "README must contain exactly one "
            f"'{START_MARKER}' and one '{END_MARKER}' (found {starts}/{ends})"
        )
    start = readme_text.index(START_MARKER) + len(START_MARKER)
    end = readme_text.index(END_MARKER)
    if end <= start:
        raise UpdateError("README benchmark markers are in the wrong order")
    return f"{readme_text[:start]}\n{rendered_block}{readme_text[end:]}"


def update_readme(
    report: dict,
    readme_path: Path = DEFAULT_README,
    template_path: Path = DEFAULT_TEMPLATE,
) -> bool:
    """Update the README block. Returns True when the file changed."""
    template_text = template_path.read_text(encoding="utf-8")
    rendered = render_report(report, template_text)
    readme_text = readme_path.read_text(encoding="utf-8")
    updated = replace_readme_block(readme_text, rendered)
    if updated == readme_text:
        return False
    readme_path.write_text(updated, encoding="utf-8")
    return True


def _fake_report() -> dict:
    return {
        "title": "Phira-mp+ benchmark (ramp)",
        "started_at_ms": 1_787_000_000_000,
        "finished_at_ms": 1_787_000_060_000,
        "environment": {
            "version": "9.8.7",
            "git_commit": "0123456789abcdef",
            "cpu_cores": 4,
            "cpu_model": "Example Runner CPU @ 3.00GHz",
            "total_memory_bytes": 16 * 1024**3,
            "available_memory_bytes": 12 * 1024**3,
            "os_name": "linux",
            "os_version": "Ubuntu 24.04",
            "kernel_version": "6.8.0-1018-azure",
            "hostname": "runner",
            "rust_version": "1.96.0",
            "target_triple": "x86_64-linux",
            "postgres_version": None,
            "captured_at_ms": 1_787_000_060_500,
        },
        "params": {
            "mode": "ramp",
            "max_playing_rooms": 0,
            "max_cpu_pct": 80.0,
            "max_ram_bytes": 4 * 1024**3,
            "duration": {"secs": 60, "nanos": 0},
        },
        "summary": {
            "duration_secs": 60,
            "total_commands": 12345,
            "avg_commands_per_sec": 205.75,
            "peak_commands_per_sec": 512.5,
        },
        "peak_sessions": 24,
        "avg_sessions": 18.5,
        "peak_playing_rooms": 12,
        "avg_playing_rooms": 9.25,
        "cpu_avg_pct": 42.5,
        "cpu_peak_pct": 79.9,
        "ram_avg_bytes": 210 * 1024**2,
        "ram_peak_bytes": 3 * 1024**3 // 2,
        "ramp": None,
        "errors_total": 0,
        "aborted": False,
        "abort_reason": None,
        "notes": [SANDBOX_NOTE],
    }


def self_test() -> int:
    """Exercise rendering, marker replacement, idempotence and failure paths."""
    report = _fake_report()
    template_text = DEFAULT_TEMPLATE.read_text(encoding="utf-8")
    rendered = render_report(report, template_text)
    for expected in (
        "9.8.7",
        "2026-08-17",
        "| 沙箱虚拟会话（最大） | 24 |",
        "| 沙箱游玩房间（最大） | 12 |",
        "1.50 GiB",
        "210.0 MiB",
        "79.9%",
        "512.5 cmd/s",
        "1m0s",
        "4 vCPU",
        "1.96.0 (x86_64-linux)",
        SANDBOX_NOTE,
    ):
        if expected not in rendered:
            raise SystemExit(f"self-test failed: missing '{expected}' in rendered block")

    with tempfile.TemporaryDirectory(prefix="pmp-readme-benchmark-") as temp_dir:
        temp = Path(temp_dir)
        readme = temp / "README.md"
        original = (
            "# Example\n\n"
            "before\n\n"
            f"{START_MARKER}\nold data\n{END_MARKER}\n\n"
            "after\n"
        )
        readme.write_text(original, encoding="utf-8")
        if not update_readme(report, readme, DEFAULT_TEMPLATE):
            raise SystemExit("self-test failed: first update should change README")
        updated = readme.read_text(encoding="utf-8")
        if "before\n\n" not in updated or "\nafter\n" not in updated:
            raise SystemExit("self-test failed: surrounding README text changed")
        if updated.count(START_MARKER) != 1 or updated.count(END_MARKER) != 1:
            raise SystemExit("self-test failed: markers were not preserved")
        if "old data" in updated:
            raise SystemExit("self-test failed: old block content survived")
        if update_readme(report, readme, DEFAULT_TEMPLATE):
            raise SystemExit("self-test failed: second update must be idempotent")

        broken = temp / "broken.md"
        broken.write_text("# no markers\n", encoding="utf-8")
        try:
            update_readme(report, broken, DEFAULT_TEMPLATE)
        except UpdateError:
            pass
        else:
            raise SystemExit("self-test failed: missing markers must be rejected")

        missing_field = _fake_report()
        del missing_field["summary"]["duration_secs"]
        try:
            render_report(missing_field, template_text)
        except UpdateError:
            pass
        else:
            raise SystemExit("self-test failed: missing duration must be rejected")

        bad_type = _fake_report()
        bad_type["ram_peak_bytes"] = "1.5 GiB"
        try:
            render_report(bad_type, template_text)
        except UpdateError:
            pass
        else:
            raise SystemExit("self-test failed: string RSS must be rejected")

        inverted_peak = _fake_report()
        inverted_peak["summary"]["avg_commands_per_sec"] = 600.0
        inverted_peak["summary"]["peak_commands_per_sec"] = 419.0
        try:
            render_report(inverted_peak, template_text)
        except UpdateError:
            pass
        else:
            raise SystemExit("self-test failed: peak < avg must be rejected")

    print("self-test passed: render, markers, idempotence and validation errors")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, help="BenchmarkReport JSON file")
    parser.add_argument(
        "--readme",
        type=Path,
        default=DEFAULT_README,
        help="README to update (default: repository README.md)",
    )
    parser.add_argument(
        "--template",
        type=Path,
        default=DEFAULT_TEMPLATE,
        help="Markdown template (default: scripts/templates/readme-benchmark.md)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run the fake-JSON self-test and exit without touching README.md",
    )
    args = parser.parse_args()

    if args.self_test:
        return self_test()
    if args.input is None:
        parser.error("--input is required unless --self-test is used")

    try:
        report = json.loads(args.input.read_text(encoding="utf-8"))
        changed = update_readme(report, args.readme, args.template)
    except (OSError, json.JSONDecodeError, UpdateError) as exc:
        print(f"update-readme-benchmark: {exc}", file=sys.stderr)
        return 1

    if changed:
        print(f"updated {args.readme} from {args.input}")
    else:
        print(f"{args.readme} benchmark block already up to date")
    return 0


if __name__ == "__main__":
    sys.exit(main())
