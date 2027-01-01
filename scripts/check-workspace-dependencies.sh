#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

python3 - <<'PY'
import pathlib
import subprocess
import sys
import tomllib

# Include untracked manifests, but not ignored build artifacts or vendored trees.
paths = subprocess.check_output(
    ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z",
     "--", "Cargo.toml", "*Cargo.toml"]
).decode().split("\0")
manifests = {
    path: tomllib.loads(pathlib.Path(path).read_text())
    for path in sorted(set(paths)) if path and pathlib.Path(path).is_file()
}
workspace_dependencies = manifests["Cargo.toml"]["workspace"]["dependencies"]
errors = []


def owning_dependencies(path):
    # Nested independent workspaces (the portable Mermaid guest) own their
    # inheritance tables; dependencies must never resolve against the host.
    for parent in pathlib.Path(path).parents:
        candidate = str(parent / "Cargo.toml")
        manifest = manifests.get(candidate)
        if manifest is not None and "workspace" in manifest:
            return manifest["workspace"].get("dependencies", {})
    return workspace_dependencies


def check(path, table, section=()):
    for key, value in table.items():
        current = section + (key,)
        if key in {"dependencies", "dev-dependencies", "build-dependencies"}:
            for name, dependency in value.items():
                spec = dependency if isinstance(dependency, dict) else {}
                location = f"{path} [{'.'.join(current)}] {name}"
                if spec.get("package", name) == "unicode-segmentation" and path not in {
                    "tools/grapheme-oracle/Cargo.toml", "tools/grapheme-perf/Cargo.toml",
                }:
                    errors.append(f"{location}: segment text through bmux_unicode_segmentation")
                if spec.get("package", name) == "semver" and path != "tools/plugin-version-oracle/Cargo.toml":
                    errors.append(f"{location}: use bmux_plugin::dependency_version")
                if spec.get("package", name) == "image" and path != "tools/image-oracle/Cargo.toml":
                    errors.append(f"{location}: use bmux_raster for raster payloads and pixel operations")
                if spec.get("package", name) == "arboard":
                    errors.append(f"{location}: use the owned bmux_clipboard backend")
                if current == ("workspace", "dependencies"):
                    continue
                if spec.get("package", name) == "unicode-width":
                    errors.append(f"{location}: measure terminal cells through bmux_cell_geometry")
                inherited = spec.get("workspace") is True
                if "path" in spec:
                    errors.append(f"{location}: define paths in workspace.dependencies only")
                if not inherited:
                    errors.append(f"{location}: dependencies must use workspace = true")
                if inherited and name not in owning_dependencies(path):
                    errors.append(f"{location}: missing workspace.dependencies definition")
        elif isinstance(value, dict):
            check(path, value, current)


for path, manifest in manifests.items():
    check(path, manifest)


# bmux runs in every terminal and on servers without a screen: what understands shaders or draws
# with a GPU belongs to bterm, which bmux runs when it needs that. Tests may use it.
def needed(manifest):
    tables = [manifest, *manifest.get("target", {}).values()]
    for table in tables:
        for kind in ("dependencies", "build-dependencies"):
            for name, spec in table.get(kind, {}).items():
                yield spec.get("package", name) if isinstance(spec, dict) else name


local = {manifest["package"]["name"]: manifest
         for path, manifest in manifests.items()
         # Not the copies that tests read.
         if "package" in manifest and pathlib.Path(path).name == "Cargo.toml"}
reached = {"bmux_cli": ["bmux_cli"]}
waiting = ["bmux_cli"]
while waiting:
    package = waiting.pop()
    for name in needed(local[package]):
        if name in reached:
            continue
        reached[name] = [*reached[package], name]
        if name in {"naga", "wgpu", "bmux_render_shaders"}:
            errors.append(f"bmux must not contain {name}: {' -> '.join(reached[name])}")
        if name in local:
            waiting.append(name)


def git_sources(path):
    packages = tomllib.loads(pathlib.Path(path).read_text())["package"]
    sources = {package.get("source", "") for package in packages}
    return {tuple(source.split("#")) for source in sources if source.startswith("git+")}


# A repository has one revision: two build its crates twice, as different types. The nested
# workspaces build this one's crates, each with a lock file of its own: a repository moved in
# the main lock only leaves them building against its old revision.
main_revisions = {}
for repository, revision in sorted(git_sources("Cargo.lock")):
    if main_revisions.setdefault(repository, revision) != revision:
        errors.append(f"Cargo.lock: {repository} is at {main_revisions[repository]} and {revision}")
locks = subprocess.check_output(["git", "ls-files", "-z", "--", "*/Cargo.lock"]).decode().split("\0")
for path in filter(None, locks):
    for repository, revision in sorted(git_sources(path)):
        expected = main_revisions.get(repository, revision)
        if revision != expected:
            errors.append(f"{path}: {repository} is at {revision}, Cargo.lock has {expected}")
if errors:
    print("\n".join(errors), file=sys.stderr)
    sys.exit(1)
print(f"Workspace dependency check passed ({len(manifests)} manifests)")
PY
