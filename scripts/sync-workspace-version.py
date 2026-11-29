#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Keep workspace package versions and Cargo.lock entries consistent.

The six product version axes (server / plugin_sdk / server_api / wit_abi /
wire_protocol / db_schema) are intentionally decoupled.  This script only
owns the Cargo-managed axes: every workspace package keeps its own SemVer
and its own ``Cargo.lock`` entry.  In particular ``phira-plugin-sdk`` is
**not** forced to match ``phira-mp-plus-server`` any more.

Usage:
    sync-workspace-version.py --check [SERVER_VERSION]
    sync-workspace-version.py VERSION
    sync-workspace-version.py --package PACKAGE VERSION
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SERVER_PACKAGE = "phira-mp-plus-server"
PACKAGES = {
    SERVER_PACKAGE: ROOT / "phira-mp-plus-server" / "Cargo.toml",
    "phira-plugin-sdk": ROOT / "phira-plugin-sdk" / "Cargo.toml",
    "phira-mp-plus-server-api": ROOT / "phira-mp-plus-server-api" / "Cargo.toml",
    "phira-mp-common": ROOT / "phira-mp" / "phira-mp-common" / "Cargo.toml",
    "phira-mp-macros": ROOT / "phira-mp" / "phira-mp-macros" / "Cargo.toml",
}
LOCK_PATH = ROOT / "Cargo.lock"
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$")


def toml_version(path: Path) -> str:
    # Cargo.toml may contain UTF-8 comments; always decode as UTF-8 so the
    # check behaves identically on every platform (Windows cp1252 included).
    match = re.search(
        r'^version\s*=\s*"([^"]+)"',
        path.read_text(encoding="utf-8"),
        re.MULTILINE,
    )
    if match is None:
        raise RuntimeError(f"package version not found: {path}")
    return match.group(1)


def lock_version(text: str, package: str) -> str:
    pattern = re.compile(
        rf'\[\[package\]\]\nname = "{re.escape(package)}"\nversion = "([^"]+)"\n'
    )
    matches = pattern.findall(text)
    if len(matches) != 1:
        raise RuntimeError(
            f"Cargo.lock entry must occur exactly once for {package}; found {len(matches)}"
        )
    return matches[0]


def check(expected_server: str | None = None) -> str:
    versions: dict[str, str] = {}
    for package, path in PACKAGES.items():
        version = toml_version(path)
        if VERSION_RE.fullmatch(version) is None:
            raise RuntimeError(f"invalid semantic version for {package}: {version}")
        versions[package] = version

    lock_text = LOCK_PATH.read_text(encoding="utf-8")
    for package, version in versions.items():
        locked = lock_version(lock_text, package)
        if locked != version:
            raise RuntimeError(
                f"Cargo.lock version for {package} is {locked}, manifest says {version}"
            )

    if expected_server is not None and versions[SERVER_PACKAGE] != expected_server:
        raise RuntimeError(
            f"server version {versions[SERVER_PACKAGE]} != expected {expected_server}"
        )

    rendered = ", ".join(f"{package}={version}" for package, version in versions.items())
    print(f"workspace versions consistent (decoupled axes): {rendered}")
    return versions[SERVER_PACKAGE]


def update(package: str, version: str) -> None:
    if VERSION_RE.fullmatch(version) is None:
        raise RuntimeError(f"invalid semantic version: {version}")
    path = PACKAGES.get(package)
    if path is None:
        known = ", ".join(sorted(PACKAGES))
        raise RuntimeError(f"unknown workspace package: {package} (known: {known})")

    text = path.read_text(encoding="utf-8")
    text, count = re.subn(
        r'^version\s*=\s*"[^"]+"',
        f'version = "{version}"',
        text,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise RuntimeError(f"failed to update package version: {package}")
    path.write_text(text, encoding="utf-8")

    lock_text = LOCK_PATH.read_text(encoding="utf-8")
    pattern = re.compile(
        rf'(\[\[package\]\]\nname = "{re.escape(package)}"\nversion = ")[^"]+("\n)'
    )
    lock_text, count = pattern.subn(rf"\g<1>{version}\2", lock_text, count=1)
    if count != 1:
        raise RuntimeError(f"failed to update Cargo.lock entry: {package}")
    LOCK_PATH.write_text(lock_text, encoding="utf-8")
    check()


def main(argv: list[str]) -> int:
    try:
        if argv == ["--check"]:
            check()
        elif len(argv) == 2 and argv[0] == "--check":
            check(argv[1])
        elif len(argv) == 1:
            update(SERVER_PACKAGE, argv[0])
        elif len(argv) == 3 and argv[0] == "--package":
            update(argv[1], argv[2])
        else:
            print(
                "usage: sync-workspace-version.py VERSION | "
                "--package PACKAGE VERSION | --check [SERVER_VERSION]",
                file=sys.stderr,
            )
            return 2
    except (OSError, RuntimeError) as error:
        print(f"version synchronization failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
