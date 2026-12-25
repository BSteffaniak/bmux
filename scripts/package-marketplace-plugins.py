#!/usr/bin/env python3
"""Package the plugins that a published bmux does not contain.

They are what the official plugin repository offers: every crate in plugins/
that packages itself as a dynamic library (see package-plugin.py) and is not
linked by bmux_cli's ``release`` feature, which published builds are made
with. Each of a plugin's roles is built for this machine (or ``--target``) and installed into
``--install-root``, ready for ``bmux plugin repository publish``.

Set BMUX_BUILD_ID as for the bmux build the plugins are for: a published bmux
loads only plugins of its own build. Python 3.11+.
"""
import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RELEASE_FEATURE = "release"
CLI = "bmux_cli"
ROLES = re.compile(r"^\s*roles\s+([a-z ]+);", re.MULTILINE)


def workspace_packages() -> list[dict]:
    result = subprocess.run(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8")
    return json.loads(result.stdout)["packages"]


def linked_dependencies(package: dict, feature: str) -> set[str]:
    """The optional dependencies of ``package`` that ``feature`` turns on."""
    linked, seen, pending = set(), set(), [feature]
    while pending:
        name = pending.pop()
        if name in seen:
            continue
        seen.add(name)
        for enabled in package["features"].get(name, []):
            if enabled.startswith("dep:"):
                linked.add(enabled.removeprefix("dep:"))
            elif "/" not in enabled:
                pending.append(enabled)
            elif "?" not in enabled:
                linked.add(enabled.split("/")[0])
    return linked


def roles(crate: Path) -> list[str]:
    """The component roles the plugin's contract declares."""
    for directory in (crate, crate.with_name(f"{crate.name}-api")):
        for contract in sorted(directory.glob("bpdl/*.bpdl")):
            if found := ROLES.search(contract.read_text(encoding="utf-8")):
                return found[1].split()
    raise RuntimeError(f"no component roles declared for {crate}")


def offered(packages: list[dict]) -> dict[str, Path]:
    """The crates to package, by name."""
    cli = next(package for package in packages if package["name"] == CLI)
    if RELEASE_FEATURE not in cli["features"]:
        raise RuntimeError(f"{CLI} has no feature {RELEASE_FEATURE!r}")
    bundled = linked_dependencies(cli, RELEASE_FEATURE)
    found = {}
    for package in packages:
        crate = Path(package["manifest_path"]).parent
        if (crate.parent == ROOT / "plugins" and package["name"] not in bundled
                and any(feature.startswith("dynamic-") for feature in package["features"])):
            found[package["name"]] = crate
    return dict(sorted(found.items()))


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--list", action="store_true", help="print the plugins and their roles")
    parser.add_argument("--install-root", type=Path)
    parser.add_argument("--plugin", action="append", default=[], metavar="CRATE",
                        help="package this crate, bundled or not, instead (repeatable)")
    parser.add_argument("--debug", action="store_true", help="build without optimizations")
    parser.add_argument("--target", help="build for this target triple instead of this machine")
    args = parser.parse_args()
    packages = workspace_packages()
    crates = offered(packages)
    if args.plugin:
        every = {package["name"]: Path(package["manifest_path"]).parent for package in packages}
        if unknown := set(args.plugin) - set(every):
            parser.error(f"no such crate: {', '.join(sorted(unknown))}")
        crates = {name: every[name] for name in args.plugin}
    if args.list:
        for name, crate in crates.items():
            print(name, *roles(crate))
        return
    if args.install_root is None:
        parser.error("--install-root is required")
    args.install_root.mkdir(parents=True, exist_ok=True)
    for name, crate in crates.items():
        for role in roles(crate):
            print(f"packaging {name} ({role})", file=sys.stderr, flush=True)
            command = [sys.executable, "-B", str(ROOT / "scripts/package-plugin.py"),
                       "--implementation-manifest", str(crate / "Cargo.toml"),
                       "--component", role, "--artifact-id", f"{name}-{role}", "--build", "--locked",
                       "--install-root", str(args.install_root.resolve())]
            if not args.debug:
                command.append("--release")
            if args.target:
                command += ["--target", args.target]
            subprocess.run(command, check=True, cwd=ROOT)


if __name__ == "__main__":
    main()
