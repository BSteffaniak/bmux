#!/usr/bin/env python3
"""Package BMUX plugins as dynamic libraries; inspect and install artifacts.

A plugin crate that declares the role features ``dynamic-backend`` /
``dynamic-frontend`` packages itself: ``plugin!`` exports the entry symbol only
under ``--cfg bmux_plugin_dylib`` plus the selected role feature, and this
script builds the crate directly with ``cargo rustc --crate-type cdylib`` in its
own workspace (its own Cargo.lock and dependency graph, so a git-pinned SDK is
used exactly as resolved). No wrapper crate is generated; a crate without the
role feature for the requested component cannot be packaged.

The plugin's metadata (identity, roles, capabilities, generated manifest) is
evaluated once at build time and compiled into a dedicated object-file section
of the library (``embed_metadata``); install, discovery and
``--declaration-of`` read it with ``bmux-plugin-artifact inspect``
(packages/plugin-artifact) without loading the library.

Python 3.11+. Build output is obtained from Cargo JSON, never guessed from
target/debug or host operating system suffixes.
"""
from __future__ import annotations

import argparse
import ctypes
import errno
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sys
import subprocess
import tempfile
import tomllib
import uuid

ABI_VERSION = 3
CAPABILITIES_BY_ABI = {2: 15, 3: 31}
# Explicit supported packaging profiles, not the SDK's broader subset validator.
# 2047 adds callback authority, which the SDK descriptor advertises and the
# host requires for selected lifecycle activation. 4095 adds host wake v1
# (bit 2048), which requires the size-checked `read_wake` descriptor tail.
# 8191 adds stream refusal v1 (bit 4096). 16383 adds stream frame bytes v1
# (bit 8192). 32767 adds stream credit v1 (bit 16384), the SDK's
# DESCRIPTOR_CAPABILITIES.
SUPPORTED_CAPABILITIES_BY_ABI = {
    2: frozenset({15}),
    3: frozenset({31, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767}),
}
CAP_HOST_WAKE_V1 = 2048
REQUIRED_CAPABILITIES = CAPABILITIES_BY_ABI[ABI_VERSION]


def component_features(manifest: dict, role: str, extra: list[str]) -> list[str]:
    """Features that make up one component, declared by the implementation itself.

    `[package.metadata.bmux-plugin.components.<role>] features = [...]` is the
    single source of truth, so every packager caller builds the same component;
    explicit --feature values extend it. Packaged builds disable default
    features, so an implementation that gates its plugin definition behind a
    feature must declare it here.
    """
    declared = (manifest.get("package", {}).get("metadata", {}).get("bmux-plugin", {})
                .get("components", {}).get(role, {}).get("features", []))
    if not isinstance(declared, list) or not all(isinstance(item, str) for item in declared):
        raise ValueError(f"package.metadata.bmux-plugin.components.{role}.features must be a list of strings")
    return list(dict.fromkeys([*declared, *extra]))


DYNAMIC_MODE_CFG = "bmux_plugin_dylib"


def dynamic_mode_environment(base: dict[str, str] | None = None) -> dict[str, str]:
    """Select plug-rt dynamic mode (``--cfg bmux_plugin_dylib``) for a dylib build.

    Dynamic mode routes the plugin's spawns and timers through the host's
    runtime table instead of Tokio. It is a compiler cfg, never a Cargo
    feature, and is applied only to dylib builds, which own their target
    directory (see ``direct_target_dir``), so a workspace build can never
    unify it into the host. Existing flags are preserved; Cargo prefers
    ``CARGO_ENCODED_RUSTFLAGS`` over ``RUSTFLAGS`` when both are set.
    """
    return with_cfg(dict(os.environ if base is None else base), DYNAMIC_MODE_CFG)


def with_cfg(environment: dict[str, str], cfg: str) -> dict[str, str]:
    """``environment`` with ``--cfg <cfg>`` added to the compiler flags Cargo reads."""
    encoded = environment.get("CARGO_ENCODED_RUSTFLAGS")
    if encoded is not None:
        flags = [flag for flag in encoded.split("\x1f") if flag]
        environment["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags + ["--cfg", cfg])
    else:
        flags = environment.get("RUSTFLAGS", "").strip()
        environment["RUSTFLAGS"] = f"{flags} --cfg {cfg}".strip()
    return environment


# The SDK compiles the file named by METADATA_FILE_VARIABLE into the
# artifact's metadata record section under this cfg (see ``embed_metadata``).
METADATA_CFG = "bmux_plugin_metadata"
METADATA_FILE_VARIABLE = "BMUX_PLUGIN_METADATA_FILE"


ROLE_FEATURE = "dynamic-{}"
SDK_PACKAGE = "bmux_plugin_sdk"


def packages_itself(manifest: dict, role: str) -> bool:
    """Whether the crate exports its own entry for ``role`` (``plugin!`` + role feature)."""
    return ROLE_FEATURE.format(role) in manifest.get("features", {})


ROLES = re.compile(r"^\s*roles\s+([a-z ]+);", re.MULTILINE)


def declared_roles(implementation: Path) -> list[str]:
    """The components the plugin's contract declares, in its own crate or its ``-api`` one.

    A crate whose contract is elsewhere has those it declares role features for.
    """
    crate = implementation.parent
    for directory in (crate, crate.with_name(f"{crate.name}-api")):
        for contract in sorted(directory.glob("bpdl/*.bpdl")):
            if found := ROLES.search(contract.read_text(encoding="utf-8")):
                return found[1].split()
    manifest = tomllib.loads(implementation.read_text(encoding="utf-8"))
    return [role for role in ("backend", "frontend") if packages_itself(manifest, role)]


def cargo_metadata(manifest: Path) -> dict:
    """Resolve the crate's own workspace: its Cargo.lock and dependency graph."""
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(manifest)],
        check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8")
    return json.loads(result.stdout)


def resolved_package(metadata: dict, manifest: Path) -> dict:
    for package in metadata["packages"]:
        if Path(package["manifest_path"]).resolve() == manifest.resolve():
            return package
    raise RuntimeError(f"cargo metadata does not list {manifest}")


def sdk_source(metadata: dict, package: dict) -> str:
    """The SDK the crate actually links, as its own lockfile resolved it.

    The SDK may be a direct dependency or reached through a product author
    layer that re-exports it; either way exactly one SDK is linked. Path
    dependencies report ``path+file://...``; git dependencies report the
    exact ``git+...#<commit>``; registry dependencies their registry. Nothing
    is substituted: the artifact speaks the ABI of this SDK.
    """
    nodes = {node["id"]: node for node in metadata.get("resolve", {}).get("nodes", [])}
    packages = {candidate["id"]: candidate for candidate in metadata["packages"]}
    if package["id"] not in nodes:
        raise RuntimeError(f"no resolved dependency graph for {package['name']}")
    found: dict[str, dict] = {}
    seen = {package["id"]}
    pending = [package["id"]]
    while pending:
        for dependency in nodes.get(pending.pop(), {}).get("deps", []):
            # Only normal (linked) dependencies: build scripts and dev
            # dependencies never reach the packaged library.
            kinds = {kind.get("kind") for kind in dependency.get("dep_kinds", [{"kind": None}])}
            if None not in kinds or dependency["pkg"] in seen:
                continue
            seen.add(dependency["pkg"])
            candidate = packages.get(dependency["pkg"])
            if candidate and candidate["name"] == SDK_PACKAGE:
                found[candidate["id"]] = candidate
            else:
                pending.append(dependency["pkg"])
    if not found:
        raise RuntimeError(f"{package['name']} does not link {SDK_PACKAGE}; it cannot export a plugin entry")
    if len(found) > 1:
        versions = ", ".join(sorted(found))
        raise RuntimeError(f"{package['name']} links more than one {SDK_PACKAGE} ({versions}); a plugin speaks one ABI")
    candidate = next(iter(found.values()))
    # Cargo reports absolute manifest paths; a path source is the directory's
    # file URL, as Cargo itself spells it (``file:///C:/...`` on Windows).
    return candidate.get("source") or f"path+{Path(candidate['manifest_path']).parent.as_uri()}"


def direct_target_dir(metadata: dict, cargo_target_dir: Path | None) -> Path:
    """A target directory for dylib builds only.

    The cfg changes every crate's compiler flags, so sharing the workspace's
    own target directory would rebuild everything back and forth.
    """
    return (cargo_target_dir or Path(metadata["target_directory"]) / "plugin-dylib").resolve()


def build_direct(implementation: Path, role: str, features: list[str], release: bool,
                 target: str | None, cargo_target_dir: Path | None, artifact_id: str,
                 locked: bool = False) -> tuple[Path, dict]:
    """Build the crate itself as a cdylib for one role; return the library and provenance."""
    manifest = tomllib.loads(implementation.read_text(encoding="utf-8"))
    if not packages_itself(manifest, role):
        raise ValueError(f"{implementation} does not declare the {ROLE_FEATURE.format(role)!r} feature")
    metadata = cargo_metadata(implementation)
    package = resolved_package(metadata, implementation)
    sdk = sdk_source(metadata, package)
    selected = component_features(manifest, role, features)
    selected = list(dict.fromkeys([*selected, ROLE_FEATURE.format(role)]))
    target_dir = direct_target_dir(metadata, cargo_target_dir)
    command = ["cargo", "rustc", "--manifest-path", str(implementation),
               "--package", package["name"], "--lib", "--crate-type", "cdylib",
               "--no-default-features", "--features", ",".join(selected),
               "--target-dir", str(target_dir), "--message-format=json-render-diagnostics"]
    if release:
        command.append("--release")
    if target:
        command.extend(["--target", target])
    if locked:
        command.append("--locked")
    environment = with_cfg(dynamic_mode_environment(), METADATA_CFG)
    environment["BMUX_PLUGIN_ARTIFACT_ID"] = artifact_id
    # One metadata file per build configuration; its path never changes, so
    # an unchanged build stays fresh in Cargo.
    configuration = hashlib.sha256(json.dumps(
        [package["id"], role, selected, release, target]).encode()).hexdigest()[:16]
    metadata_file = target_dir / "plugin-metadata" / f'{package["name"]}-{role}-{configuration}.json'
    metadata_file.parent.mkdir(parents=True, exist_ok=True)
    if not metadata_file.exists():
        metadata_file.write_bytes(b"")
    environment[METADATA_FILE_VARIABLE] = str(metadata_file)

    def build() -> Path:
        artifacts = set()
        with subprocess.Popen(command, stdout=subprocess.PIPE, text=True,
                              encoding="utf-8", env=environment) as process:
            assert process.stdout is not None
            for line in process.stdout:
                message = json.loads(line)
                if message.get("reason") == "compiler-message":
                    rendered = message.get("message", {}).get("rendered")
                    if rendered:
                        print(rendered, end="", file=sys.stderr)
                if (message.get("reason") == "compiler-artifact"
                        and message.get("package_id") == package["id"]
                        and "cdylib" in message.get("target", {}).get("crate_types", [])):
                    artifacts.update(Path(name) for name in message["filenames"]
                                     if Path(name).suffix in {".so", ".dylib", ".dll"})
            if process.wait() != 0:
                raise RuntimeError("plugin build failed; nothing installed")
        if len(artifacts) != 1:
            raise RuntimeError(f"expected one plugin library, received {len(artifacts)}")
        return artifacts.pop()

    # Builds of one crate with different artifact ids share Cargo's output
    # path, and each rebuild replaces the library there. Building and
    # snapshotting the library hold the target directory exclusively, across
    # processes, so the returned library is always the one this build made.
    with target_directory_lock(target_dir):
        built = embed_metadata(build(), metadata_file, build)
        library = snapshot_library(built, target_dir, artifact_id)
    provenance = {"package": package["name"], "version": package["version"],
                  "component": role, "features": selected, "sdk_source": sdk,
                  "artifact_id": artifact_id}
    return library, provenance


@contextmanager
def target_directory_lock(target_dir: Path):
    """Hold ``target_dir`` exclusively against other packager processes.

    The operating system releases the lock when its holder exits, so a killed
    build never leaves the directory locked.
    """
    target_dir.mkdir(parents=True, exist_ok=True)
    with open(target_dir / ".package-plugin.lock", "a+b") as stream:
        if os.name == "nt":
            import msvcrt
            stream.seek(0)
            # LK_LOCK gives up after ten one-second retries; a build can
            # hold the lock far longer, so keep waiting like flock does.
            while True:
                try:
                    msvcrt.locking(stream.fileno(), msvcrt.LK_LOCK, 1)
                    break
                except OSError as error:
                    # Only the retries running out is worth waiting through.
                    if error.errno != errno.EDEADLK:
                        raise
        else:
            import fcntl
            fcntl.flock(stream.fileno(), fcntl.LOCK_EX)
        yield


def snapshot_library(built: Path, target_dir: Path, artifact_id: str) -> Path:
    """Copy the library Cargo built to a path only this artifact id uses.

    Cargo's own output path is shared by every artifact id and replaced by the
    next build; the snapshot is replaced only by a build with the same id, and
    atomically, so a reader sees one complete library or the other.
    """
    if (artifact_id and artifact_id not in {".", ".."}
            and all(c in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-" for c in artifact_id)):
        name = artifact_id
    else:
        name = hashlib.sha256(artifact_id.encode()).hexdigest()
    directory = target_dir / "artifacts" / name
    directory.mkdir(parents=True, exist_ok=True)
    destination = directory / built.name
    library_bytes = built.read_bytes()
    if destination.is_file() and destination.read_bytes() == library_bytes:
        return destination
    with tempfile.NamedTemporaryFile(prefix=f".{built.name}.", dir=directory, delete=False) as stream:
        stream.write(library_bytes)
    staged = Path(stream.name)
    try:
        os.chmod(staged, built.stat().st_mode & 0o777)
        os.replace(staged, destination)
    except BaseException:
        staged.unlink(missing_ok=True)
        raise
    return destination


def sync_file(path: Path) -> None:
    """Flush a file's data and metadata to stable storage.

    Opened for writing: Windows' ``FlushFileBuffers`` (``os.fsync``) requires
    write access to the handle.
    """
    with path.open("r+b") as stream:
        os.fsync(stream.fileno())


def sync_directory(path: Path) -> None:
    """Persist the entries of ``path`` (creations and renames inside it).

    POSIX needs an fsync of the directory itself. Windows cannot open a
    directory for fsync and needs none: NTFS journals directory changes in
    order, and the journal is committed by the write-through move that
    publishes an artifact (``durable_rename``) and by flushing a file
    (``sync_file``), which take every earlier directory change with them.
    """
    if os.name == "nt":
        return
    descriptor = os.open(path, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def durable_rename(source: Path, destination: Path) -> None:
    """Rename ``source`` to a ``destination`` that must not exist, durably.

    POSIX renames, then fsyncs the parent. Windows moves with
    ``MOVEFILE_WRITE_THROUGH``, which returns only once the move is on disk.
    Either way an existing destination is never replaced: the rename raises.
    """
    if os.name != "nt":
        source.rename(destination)
        sync_directory(destination.parent)
        return
    move_file_write_through = 0x8
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    move = kernel32.MoveFileExW
    move.argtypes = [ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_uint32]
    move.restype = ctypes.c_int
    if not move(str(source), str(destination), move_file_write_through):
        error = ctypes.get_last_error()
        raise OSError(None, ctypes.FormatError(error), str(source), error, str(destination))


ARTIFACT_TOOL_VARIABLE = "BMUX_PLUGIN_ARTIFACT_TOOL"
ARTIFACT_TOOL_SOURCE = Path(__file__).resolve().parents[1] / "packages/plugin-artifact/src"
_artifact_tool: Path | None = None
# The target the tool is built for: it loads a new plugin, so it is made like one.
# None: this machine's.
_artifact_target: str | None = None


def artifact_tool() -> Path:
    """``bmux-plugin-artifact``, compiled from this checkout on first use.

    It is compiled with plain ``rustc`` (the crate is standard-library only),
    the same toolchain and linker that build plugins, so the process that
    observes a freshly built plugin shares that plugin's C library. For another
    target (``--target``) this machine has to be able to run that target's
    programs, as Arm Macs run Intel ones. Builds are cached by source, compiler
    and target. ``BMUX_PLUGIN_ARTIFACT_TOOL`` names a
    prebuilt tool instead.
    """
    global _artifact_tool
    explicit = os.environ.get(ARTIFACT_TOOL_VARIABLE)
    if explicit:
        return Path(explicit)
    if _artifact_tool is not None and _artifact_tool.is_file():
        return _artifact_tool
    rustc = os.environ.get("RUSTC") or "rustc"
    compiler = subprocess.run([rustc, "-vV"], check=True, stdout=subprocess.PIPE).stdout
    digest = hashlib.sha256(compiler)
    if _artifact_target:
        digest.update(_artifact_target.encode() + b"\0")
    for source in sorted(ARTIFACT_TOOL_SOURCE.rglob("*.rs")):
        digest.update(source.relative_to(ARTIFACT_TOOL_SOURCE).as_posix().encode() + b"\0")
        digest.update(source.read_bytes() + b"\0")
    owner = os.getuid() if hasattr(os, "getuid") else os.environ.get("USERNAME", "user")
    cache = Path(tempfile.gettempdir()) / f"bmux-plugin-artifact-{owner}" / digest.hexdigest()[:24]
    tool = cache / ("bmux-plugin-artifact.exe" if os.name == "nt" else "bmux-plugin-artifact")
    if not tool.is_file():
        cache.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".build-", dir=cache) as scratch:
            flags = ["--edition", "2024", "-C", "opt-level=1", "-C", "debuginfo=0", "--cap-lints", "allow"]
            if _artifact_target:
                flags += ["--target", _artifact_target]
            subprocess.run([rustc, *flags, "--crate-type", "rlib", "--crate-name", "bmux_plugin_artifact",
                            "--out-dir", scratch, str(ARTIFACT_TOOL_SOURCE / "lib.rs")], check=True)
            built = Path(scratch) / tool.name
            subprocess.run([rustc, *flags, "--crate-type", "bin", "--crate-name", "bmux_plugin_artifact_tool",
                            "--extern", f"bmux_plugin_artifact={Path(scratch) / 'libbmux_plugin_artifact.rlib'}",
                            "-o", str(built), str(ARTIFACT_TOOL_SOURCE / "main.rs")], check=True)
            os.replace(built, tool)
    _artifact_tool = tool
    return tool


def run_artifact_tool(command: str, library: Path) -> dict:
    """``bmux-plugin-artifact <command> <library>`` as JSON."""
    result = subprocess.run([str(artifact_tool()), command, str(library)],
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or f"bmux-plugin-artifact {command} failed")
    return json.loads(result.stdout)


def validated_observation(observed: dict) -> dict:
    """``observed`` when it is a supported descriptor profile with object metadata."""
    version = observed.get("version")
    if version not in CAPABILITIES_BY_ABI:
        raise RuntimeError("unsupported shared ABI descriptor version/size")
    if observed.get("capabilities") not in SUPPORTED_CAPABILITIES_BY_ABI[version]:
        raise RuntimeError("shared descriptor capabilities do not match the negotiated ABI")
    if not isinstance(observed.get("metadata"), dict):
        raise RuntimeError("shared metadata must be an object")
    return {"version": version, "capabilities": observed["capabilities"], "metadata": observed["metadata"]}


def embedded_metadata(library: Path) -> dict | None:
    """The record ``library`` carries, or None when it carries no metadata yet."""
    try:
        return validated_observation(run_artifact_tool("inspect", library))
    except RuntimeError:
        return None


def embed_metadata(built: Path, metadata_file: Path, rebuild) -> Path:
    """Make ``built`` carry the metadata its own descriptor reports, in its record.

    The metadata is produced by plugin code, so it is evaluated here, at build
    time, by loading the new library in ``bmux-plugin-artifact observe`` (a
    separate process built by the plugin's own toolchain). When the record
    does not already hold it, the metadata is written to ``metadata_file``,
    which the SDK compiles into the record, and only the plugin crate is
    rebuilt. A library verified once is not loaded again.
    """
    marker = metadata_file.with_suffix(".verified")
    digest = hashlib.sha256(built.read_bytes()).hexdigest()
    if marker.is_file() and marker.read_text(encoding="utf-8") == digest:
        return built
    observed = validated_observation(run_artifact_tool("observe", built))
    if embedded_metadata(built) != observed:
        canonical = json.dumps(observed["metadata"], sort_keys=True, separators=(",", ":")).encode()
        staged = metadata_file.with_name(f".{metadata_file.name}.staged")
        staged.write_bytes(canonical)
        os.replace(staged, metadata_file)
        built = rebuild()
        if embedded_metadata(built) != observed:
            raise RuntimeError(f"{built} does not carry the metadata its descriptor reports")
    marker.write_text(hashlib.sha256(built.read_bytes()).hexdigest(), encoding="utf-8")
    return built


def artifact_metadata(library: Path) -> dict:
    """The metadata record a packaged artifact carries, read without loading it.

    ``bmux-plugin-artifact inspect`` finds the record in the library's own
    object-file section; no plugin code runs, and nothing about this process
    (its C library, its architecture) has to match the plugin.
    """
    return validated_observation(run_artifact_tool("inspect", library.resolve(strict=True)))


def discover(root: Path) -> list[dict]:
    """Read/hash immutable receipts without loading executable code or selecting it.

    The Rust reader in packages/plugin/src/installed.rs is the authority for this
    layout; packages/plugin/tests/installed_layout_parity.rs runs both on the same
    installs. Hidden entries (an installer's `.pending-*` staging) are skipped.
    """
    found = []
    for receipt_path in sorted(root.glob("*/*/*/artifact.json")):
        if any(part.startswith(".") for part in receipt_path.relative_to(root).parts[:3]):
            continue
        if len(found) >= 4096:
            raise RuntimeError("artifact inventory limit exceeded")
        if receipt_path.stat().st_size > 2 * 1024 * 1024:
            raise RuntimeError(f"oversized artifact receipt: {receipt_path}")
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        if receipt.get("schema_version") != 1:
            raise RuntimeError(f"unsupported artifact receipt: {receipt_path}")
        for key, digest_key in (("library", "sha256"), ("declaration", "declaration_sha256")):
            name = receipt[key]
            if not name or Path(name).name != name or name in {".", ".."}:
                raise RuntimeError(f"invalid artifact path: {receipt_path}")
            path = receipt_path.parent / name
            if path.is_symlink() or hashlib.sha256(path.read_bytes()).hexdigest() != receipt[digest_key]:
                raise RuntimeError(f"artifact integrity mismatch: {path}")
        if (receipt["component"] not in {"backend", "frontend"}
                or receipt["component"] != receipt_path.parents[1].name
                or receipt["plugin_id"] != receipt_path.parents[2].name
                or receipt_path.parent.name != f'{receipt["sha256"]}-{receipt["declaration_sha256"]}'):
            raise RuntimeError(f"artifact identity/layout mismatch: {receipt_path}")
        embedded = receipt["shared_descriptor"]["metadata"]
        declaration_text = (receipt_path.parent / receipt["declaration"]).read_bytes().decode()
        declaration = tomllib.loads(declaration_text)
        if declaration.get("id") != receipt["plugin_id"]:
            raise RuntimeError(f"artifact declaration names another plugin: {receipt_path}")
        descriptor_version = receipt["shared_descriptor"]["version"]
        if (descriptor_version not in CAPABILITIES_BY_ABI
                or receipt["shared_descriptor"]["capabilities"] not in SUPPORTED_CAPABILITIES_BY_ABI[descriptor_version]
                or embedded.get("plugin_id") != receipt["plugin_id"]
                or embedded.get("roles") != [receipt["component"]]
                or embedded.get("version") != declaration["version"]
                or embedded.get("manifest_toml") != declaration_text
                or sorted(embedded.get("required_capabilities", [])) != sorted(declaration.get("required_capabilities", []))):
            raise RuntimeError(f"artifact descriptor/declaration mismatch: {receipt_path}")
        found.append({**receipt, "receipt_path": str(receipt_path.resolve())})
    return found


DECLARATION_NAME = "plugin.toml"


def declaration_of(library: Path) -> str:
    """The sidecar declaration published for a built artifact: its embedded manifest."""
    manifest_toml = artifact_metadata(library)["metadata"].get("manifest_toml")
    if not isinstance(manifest_toml, str) or not manifest_toml:
        raise RuntimeError("artifact embeds no generated manifest")
    return manifest_toml


def install(library: Path, root: Path, component: str, artifact_id: str) -> Path:
    """Publish one immutable artifact directory, leaving selection to the host.

    The sidecar declaration is the manifest the plugin generated from its BPDL
    world and embedded in the artifact; the host reads it without running
    plugin code and later verifies it against the embedded copy. The receipt
    records observed bytes, not proof of ABI compatibility. No active plugin,
    selection file, daemon or prior artifact is replaced or removed.
    """
    library_bytes = library.read_bytes()
    observed = artifact_metadata(library)
    embedded = observed["metadata"]
    if library.read_bytes() != library_bytes:
        raise RuntimeError("artifact changed during descriptor discovery")
    manifest_toml = embedded.get("manifest_toml")
    if not isinstance(manifest_toml, str) or not manifest_toml:
        raise RuntimeError("artifact embeds no generated manifest")
    declaration_bytes = manifest_toml.encode()
    try:
        metadata = tomllib.loads(manifest_toml)
    except tomllib.TOMLDecodeError as error:
        raise RuntimeError("artifact embeds an invalid manifest") from error
    plugin_id = metadata["id"]
    if not plugin_id or any(c not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-" for c in plugin_id):
        raise ValueError("plugin id must be a safe single path component")
    if plugin_id in {".", ".."}:
        raise ValueError("invalid plugin id")
    if embedded.get("plugin_id") != plugin_id or embedded.get("version") != metadata["version"]:
        raise RuntimeError("embedded plugin identity/version differs from declaration")
    if embedded.get("roles") != [component]:
        raise RuntimeError("embedded component role differs from requested package")
    if sorted(embedded.get("required_capabilities", [])) != sorted(metadata.get("required_capabilities", [])):
        raise RuntimeError("embedded required capabilities differ from declaration")
    digest = hashlib.sha256(library_bytes).hexdigest()
    manifest_digest = hashlib.sha256(declaration_bytes).hexdigest()
    parent = root / plugin_id / component
    missing_parents = []
    ancestor = parent
    while not ancestor.exists():
        missing_parents.append(ancestor)
        ancestor = ancestor.parent
    parent.mkdir(parents=True, exist_ok=True)
    for created in reversed(missing_parents):
        sync_directory(created.parent)
    destination = parent / f"{digest}-{manifest_digest}"
    receipt = {"schema_version": 1, "plugin_id": plugin_id, "component": component,
               "artifact_id": artifact_id, "sha256": digest,
               "declaration_sha256": manifest_digest, "library": library.name,
               "declaration": DECLARATION_NAME, "shared_descriptor": observed}
    if destination.exists():
        if (json.loads((destination / "artifact.json").read_text(encoding="utf-8")) != receipt
                or hashlib.sha256((destination / library.name).read_bytes()).hexdigest() != digest
                or (destination / DECLARATION_NAME).read_bytes() != declaration_bytes):
            raise RuntimeError(f"existing immutable artifact differs: {destination}")
        # A concurrent publisher may not have made it durable yet.
        for file in (destination / library.name, destination / DECLARATION_NAME, destination / "artifact.json"):
            sync_file(file)
        sync_directory(destination)
        sync_directory(parent)
        return destination
    with tempfile.TemporaryDirectory(prefix=".pending-", dir=parent) as temporary:
        stage = Path(temporary) / "artifact"
        stage.mkdir()
        (stage / library.name).write_bytes(library_bytes)
        # The embedded generated manifest is written verbatim. artifact.json resolves
        # the platform-specific library; old loaders must not guess this layout.
        (stage / DECLARATION_NAME).write_bytes(declaration_bytes)
        (stage / "artifact.json").write_bytes((json.dumps(receipt, indent=2) + "\n").encode())
        for file in stage.iterdir():
            sync_file(file)
        sync_directory(stage)
        try:
            durable_rename(stage, destination)
        except OSError:
            if not destination.exists():
                raise
            # A concurrent publisher must agree exactly, not merely share a name.
            return install(library, root, component, artifact_id)
    return destination


def host_target() -> str:
    """The target triple Cargo builds for when none is given."""
    result = subprocess.run(["rustc", "-vV"], check=True, stdout=subprocess.PIPE,
                            text=True, encoding="utf-8")
    return next(line.removeprefix("host: ") for line in result.stdout.splitlines()
                if line.startswith("host: "))


def write_file(library: Path, folder: Path, component: str, target: str) -> Path:
    """Copy ``library`` to ``folder``, named so that ``bmux plugin install`` finds the
    one for its system among those of a release."""
    plugin_id = artifact_metadata(library)["metadata"]["plugin_id"]
    folder.mkdir(parents=True, exist_ok=True)
    destination = folder / f"{plugin_id}-{component}-{target}{library.suffix}"
    shutil.copyfile(library, destination)
    return destination


@contextmanager
def packaging_owner(output: Path):
    """One writer/build per generated target; never steal uncertain ownership."""
    output.parent.mkdir(parents=True, exist_ok=True)
    lock = output.parent / f".{output.name}.packaging-owner"
    try:
        descriptor = os.open(lock, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except FileExistsError as error:
        raise RuntimeError(f"packaging target already owned: {lock}; investigate the owner before removing stale evidence") from error
    try:
        with os.fdopen(descriptor, "w") as stream:
            stream.write(json.dumps({"pid": os.getpid(), "output": str(output)}))
            stream.flush()
            os.fsync(stream.fileno())
        yield
    finally:
        lock.unlink()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--implementation-manifest", type=Path)
    parser.add_argument("--output", type=Path,
                        help="provenance receipt directory (packaging.json)")
    parser.add_argument("--discover-root", type=Path, help="hash-verified inventory only; never loads native code")
    parser.add_argument("--declaration-of", type=Path, metavar="LIBRARY",
                        help="print the sidecar plugin.toml a built artifact publishes (its embedded manifest)")
    parser.add_argument("--component", choices=["backend", "frontend"],
                        help="the component to build (default: backend; with --files, every one the plugin has)")
    parser.add_argument("--feature", action="append", default=[])
    parser.add_argument("--artifact-id", help="Build label retained in artifact bytes; defaults to a fresh UUID; byte hash is artifact identity")
    parser.add_argument("--build", action="store_true")
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--target")
    parser.add_argument("--cargo-target-dir", type=Path,
                        help="target directory dedicated to dylib builds; defaults to <target>/plugin-dylib of the crate's workspace")
    parser.add_argument("--install-root", type=Path,
                        help="publish the artifact with its embedded generated manifest as plugin.toml")
    parser.add_argument("--files", type=Path, metavar="FOLDER",
                        help="put the libraries there under names to publish them with, for "
                             "`bmux plugin install` to take from a release or a web server")
    parser.add_argument("--locked", action="store_true",
                        help="direct builds: require the crate's Cargo.lock to be up to date")
    args = parser.parse_args()
    if args.declaration_of:
        print(declaration_of(args.declaration_of.resolve()), end="")
        return
    if args.discover_root:
        if args.build or args.install_root:
            parser.error("discovery cannot build or install")
        print(json.dumps(discover(args.discover_root.resolve()), indent=2))
        return
    if not args.implementation_manifest:
        parser.error("packaging requires --implementation-manifest")
    if args.cargo_target_dir and not args.build:
        parser.error("--cargo-target-dir requires --build")
    if args.install_root and not args.build:
        parser.error("--install-root requires --build")
    if args.files and not args.build:
        parser.error("--files requires --build")
    if args.files and (args.install_root or args.output):
        parser.error("--files does not go with --install-root or --output")
    artifact_id = args.artifact_id or str(uuid.uuid4())
    implementation = args.implementation_manifest.resolve()
    if args.component:
        components = [args.component]
    else:
        components = declared_roles(implementation) if args.files else ["backend"]
    if not components:
        parser.error(f"{implementation} is not a plugin that packages itself: declare a role feature "
                     f"such as {ROLE_FEATURE.format('backend')!r} and define the plugin with plugin!")
    for component in components:
        if not packages_itself(tomllib.loads(implementation.read_text(encoding="utf-8")), component):
            parser.error(f"{implementation} cannot be packaged as a {component}: declare the "
                         f"{ROLE_FEATURE.format(component)!r} feature and define the plugin with plugin!")
    global _artifact_target
    _artifact_target = args.target
    if not args.build:
        parser.error("a plugin crate packages itself; there is nothing to generate without --build")
    if args.files:
        for component in components:
            library, _ = build_direct(implementation, component, args.feature, args.release,
                                      args.target, args.cargo_target_dir,
                                      f"{artifact_id}-{component}", args.locked)
            print(write_file(library, args.files.resolve(), component, args.target or host_target()))
        return
    [component] = components
    library, provenance = build_direct(implementation, component, args.feature,
                                       args.release, args.target, args.cargo_target_dir,
                                       artifact_id, args.locked)
    if args.output:
        output = args.output.resolve()
        output.mkdir(parents=True, exist_ok=True)
        (output / "packaging.json").write_bytes((json.dumps(
            {"schema_version": 2, **provenance, "library": str(library)}, indent=2) + "\n").encode())
    print(library)
    if args.install_root:
        print(install(library, args.install_root.resolve(), component, artifact_id))

if __name__ == "__main__":
    main()
