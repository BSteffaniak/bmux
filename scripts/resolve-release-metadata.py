#!/usr/bin/env python3
"""Resolve one exact release version/tag for every distribution job."""

import os
from pathlib import Path
import re
import tomllib


def next_version(version, run):
    """The version of a release built by run number ``run``.

    While Cargo.toml names a numbered prerelease such as 0.1.0-alpha.5, every build is
    one of its own, numbered by its run: higher than all before it, and never used
    twice however many builds wait for approval. Any other version is meant as it is,
    for one release.
    """
    numbered = re.fullmatch(r"(.+-[A-Za-z]+\.)([0-9]+)", version)
    if not numbered:
        return version
    if run <= int(numbered[2]):
        raise ValueError(f"run {run} cannot follow {version}")
    return f"{numbered[1]}{run}"


def main():
    channel = os.environ.get("RELEASE_CHANNEL") or "stable"
    if channel not in ("stable", "nightly"):
        raise ValueError("unsupported release channel")
    root = Path(__file__).resolve().parent.parent
    workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    base = os.environ.get("RELEASE_VERSION") or next_version(
        workspace["workspace"]["package"]["version"], int(os.environ["GITHUB_RUN_NUMBER"]))
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?", base):
        raise ValueError("release version must be a URL-safe semantic version")
    if channel == "nightly":
        sha = os.environ["GITHUB_SHA"]
        if not re.fullmatch(r"[0-9a-f]{40,64}", sha):
            raise ValueError("invalid release commit")
        version = f"{base}-nightly.{sha}"
    else:
        version = base
    # The tag template of the `bmux` product in clippier.toml.
    tag = f"v{version}"
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        for key, value in (
            ("channel", channel), ("version", version), ("tag", tag),
            ("prerelease", str(channel == "nightly").lower()),
        ):
            output.write(f"{key}={value}\n")


if __name__ == "__main__":
    main()
