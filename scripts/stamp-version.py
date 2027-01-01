#!/usr/bin/env python3
"""Give this checkout the version that is being released.

    stamp-version.py VERSION

Cargo.toml names the version in development; every release build gets its own (see
resolve-release-metadata.py), which the programs, plugins and the phone app then say
they are. Changes Cargo.toml and Cargo.lock together, so ``--locked`` still holds.
Python 3.11+.
"""
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parent.parent


def own_crates(lock: str) -> set[str]:
    """The workspace's crates: those that come from nowhere else."""
    return {package["name"] for package in tomllib.loads(lock)["package"] if "source" not in package}


def stamp_manifest(text: str, own: set[str], old: str, new: str) -> str:
    """The workspace's version, and what its crates ask of each other."""
    lines = []
    section = ""
    for line in text.splitlines(keepends=True):
        if line.startswith("["):
            section = line.strip()
        if (section == "[workspace.package]" and re.match(r"version\s*=", line)) or (
                section == "[workspace.dependencies]" and line.split("=")[0].strip() in own):
            line = line.replace(f'"{old}"', f'"{new}"')
        lines.append(line)
    return "".join(lines)


def stamp_lock(text: str, old: str, new: str) -> str:
    return "[[package]]".join(
        part if "\nsource = " in part
        else part.replace(f'\nversion = "{old}"\n', f'\nversion = "{new}"\n', 1)
        for part in text.split("[[package]]"))


def main() -> None:
    if len(sys.argv) != 2 or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.-]+)?", sys.argv[1]):
        raise SystemExit("usage: stamp-version.py VERSION")
    new = sys.argv[1]
    manifest, lock = ROOT / "Cargo.toml", ROOT / "Cargo.lock"
    text = manifest.read_text(encoding="utf-8")
    old = tomllib.loads(text)["workspace"]["package"]["version"]
    locked = lock.read_text(encoding="utf-8")
    stamped = stamp_manifest(text, own_crates(locked), old, new)
    if tomllib.loads(stamped)["workspace"]["package"]["version"] != new:
        raise SystemExit("cannot find the workspace's version in Cargo.toml")
    manifest.write_text(stamped, encoding="utf-8", newline="\n")
    lock.write_text(stamp_lock(locked, old, new), encoding="utf-8", newline="\n")
    print(f"{old} -> {new}", file=sys.stderr)


if __name__ == "__main__":
    main()
