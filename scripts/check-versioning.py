#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Validate and expose the six product version axes.

Axes:
  server         phira-mp-plus-server/Cargo.toml
  plugin_sdk     phira-plugin-sdk/Cargo.toml
  server_api     phira-mp-plus-server-api/Cargo.toml
  wit_abi        package declaration in wit/phira-plugin.wit
  wire_protocol  PROTOCOL_VERSION in phira-mp/phira-mp-common/src/lib.rs
  db_schema      newest timestamped migration in phira-mp-plus-server/migrations

Usage:
  check-versioning.py --check     verify versioning.json matches the sources
  check-versioning.py --write     rewrite versioning.json from the sources
  check-versioning.py --json      print the axes as JSON
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "versioning.json"

PACKAGES = {
    "server": ROOT / "phira-mp-plus-server" / "Cargo.toml",
    "plugin_sdk": ROOT / "phira-plugin-sdk" / "Cargo.toml",
    "server_api": ROOT / "phira-mp-plus-server-api" / "Cargo.toml",
}
WIT = ROOT / "wit" / "phira-plugin.wit"
COMMON_LIB = ROOT / "phira-mp" / "phira-mp-common" / "src" / "lib.rs"
MIGRATIONS = ROOT / "phira-mp-plus-server" / "migrations"

VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)
SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$")
WIT_RE = re.compile(r"^package\s+phira:plugin@([0-9]+\.[0-9]+\.[0-9]+);", re.MULTILINE)
WIRE_RE = re.compile(r"pub const PROTOCOL_VERSION: u8 = ([0-9]+);")


def cargo_version(path: Path) -> str:
    match = VERSION_RE.search(path.read_text(encoding="utf-8"))
    if not match:
        raise SystemExit(f"version not found in {path}")
    return match.group(1)


def axes() -> dict:
    result = {name: cargo_version(path) for name, path in PACKAGES.items()}
    wit = WIT_RE.search(WIT.read_text(encoding="utf-8"))
    if not wit:
        raise SystemExit("package phira:plugin@X.Y.Z not found in wit/phira-plugin.wit")
    result["wit_abi"] = wit.group(1)
    wire = WIRE_RE.search(COMMON_LIB.read_text(encoding="utf-8"))
    if not wire:
        raise SystemExit("PROTOCOL_VERSION not found in phira-mp-common/src/lib.rs")
    result["wire_protocol"] = wire.group(1)
    migrations = sorted(
        path.name.split("_", 1)[0]
        for path in MIGRATIONS.glob("*.sql")
        if path.name[:1].isdigit()
    )
    if not migrations:
        raise SystemExit("no timestamped migrations found")
    result["db_schema"] = migrations[-1]
    return result


def manifest_payload(values: dict) -> dict:
    return {
        "manifest_version": 1,
        "scheme": "six independent axes",
        "axes": values,
        "notes": {
            "wit_abi": "MAJOR.MINOR compatibility is tracked separately from the server release",
            "wire_protocol": "v1 is frozen; a breaking change bumps the constant",
            "db_schema": "timestamped forward-only migrations; never edited in place",
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--check", action="store_true")
    group.add_argument("--write", action="store_true")
    group.add_argument("--json", action="store_true")
    args = parser.parse_args()

    values = axes()
    if args.json:
        print(json.dumps(values, ensure_ascii=False, sort_keys=True))
        return 0
    if args.write:
        MANIFEST.write_text(
            json.dumps(manifest_payload(values), ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        print(f"wrote {MANIFEST}")
        return 0

    expected = manifest_payload(values)
    try:
        actual = json.loads(MANIFEST.read_text(encoding="utf-8"))
    except FileNotFoundError:
        print("versioning.json is missing; run scripts/check-versioning.py --write", file=sys.stderr)
        return 1
    if actual != expected:
        # Auto-patch bumps the server version after the merge and rewrites this
        # manifest. On a PR's merge ref the server axis can therefore be one
        # release ahead; accept only that single-axis lag.
        actual_axes = actual.get("axes", {})
        expected_axes = expected.get("axes", {})
        differing = {
            key
            for key in set(actual_axes) | set(expected_axes)
            if actual_axes.get(key) != expected_axes.get(key)
        }
        server = actual_axes.get("server", "")
        if (
            differing <= {"server"}
            and SEMVER_RE.fullmatch(server)
            and actual.get("manifest_version") == expected.get("manifest_version")
            and actual.get("scheme") == expected.get("scheme")
            and actual.get("notes") == expected.get("notes")
        ):
            print(
                f"versioning.json server axis lags the merge ref ({server}); "
                "auto-patch rewrites it on main",
                file=sys.stderr,
            )
            return 0
        print("versioning.json is out of date; run scripts/check-versioning.py --write", file=sys.stderr)
        print(json.dumps(actual, ensure_ascii=False, sort_keys=True), file=sys.stderr)
        print(json.dumps(expected, ensure_ascii=False, sort_keys=True), file=sys.stderr)
        return 1
    print("version axes are consistent: " + ", ".join(f"{k}={v}" for k, v in values.items()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
