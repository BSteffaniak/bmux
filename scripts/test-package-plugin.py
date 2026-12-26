#!/usr/bin/env python3
"""Focused packaging tests: no Cargo, native build, daemon or user installation."""
import copy
import importlib.util
import json
import os
import shutil
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


pack = load("packaging_under_test", "package-plugin.py")


class ArtifactMetadataTests(unittest.TestCase):
    """The record is read by bmux-plugin-artifact; descriptor parsing is tested in Rust."""

    metadata = {"plugin_id": "acceptance.scoped-loader", "version": "1.0.0", "roles": ["backend"]}

    def observation(self, version=3, capabilities=31, metadata=None):
        return {"version": version, "capabilities": capabilities,
                "metadata": self.metadata if metadata is None else metadata}

    def test_supported_profiles_are_accepted(self):
        for version, profiles in pack.SUPPORTED_CAPABILITIES_BY_ABI.items():
            for capabilities in profiles:
                with self.subTest(version=version, capabilities=capabilities):
                    observed = pack.validated_observation(self.observation(version, capabilities))
                    self.assertEqual((observed["version"], observed["capabilities"]), (version, capabilities))

    def test_unknown_versions_profiles_and_metadata_are_rejected(self):
        for arguments in ({"version": 1}, {"version": 4}, {"capabilities": 7}, {"version": 2, "capabilities": 31},
                          {"capabilities": 63}, {"capabilities": 2048}, {"metadata": []}, {"metadata": "x"}):
            with self.subTest(arguments=arguments):
                with self.assertRaises(RuntimeError):
                    pack.validated_observation(self.observation(**arguments))

    def test_inspection_reads_the_record_and_never_loads_the_library(self):
        calls = []

        def tool(command, library):
            calls.append(command)
            return self.observation()

        with patch.object(pack, "run_artifact_tool", side_effect=tool):
            observed = pack.artifact_metadata(Path(__file__))
        self.assertEqual(calls, ["inspect"])
        self.assertEqual(observed["metadata"]["plugin_id"], "acceptance.scoped-loader")

    def test_the_real_tool_compiles_and_refuses_a_file_without_a_record(self):
        if shutil.which(os.environ.get("RUSTC") or "rustc") is None:
            self.skipTest("rustc is not on PATH")
        with patch.dict(os.environ, {pack.ARTIFACT_TOOL_VARIABLE: ""}):
            self.assertTrue(pack.artifact_tool().is_file())
            with self.assertRaisesRegex(RuntimeError, "malformed object file"):
                pack.artifact_metadata(Path(__file__))


class EmbedMetadataTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.library = self.root / "libplugin.so"
        self.library.write_bytes(b"first build")
        self.metadata_file = self.root / "plugin-backend.json"
        self.metadata_file.write_bytes(b"")
        self.observed = {"version": 3, "capabilities": 31, "metadata": {"plugin_id": "a", "roles": ["backend"]}}
        self.embedded = None
        self.calls = []
        self.rebuilds = 0

    def tool(self, command, library):
        self.calls.append(command)
        if command == "observe":
            return self.observed
        if self.embedded is None:
            raise RuntimeError("the record holds no metadata")
        return self.embedded

    def rebuild(self):
        self.rebuilds += 1
        self.library.write_bytes(b"rebuilt with " + self.metadata_file.read_bytes())
        if self.metadata_file.read_bytes():
            self.embedded = {**self.observed, "metadata": json.loads(self.metadata_file.read_bytes())}
        return self.library

    def embed(self):
        with patch.object(pack, "run_artifact_tool", side_effect=self.tool):
            return pack.embed_metadata(self.library, self.metadata_file, self.rebuild)

    def test_missing_metadata_is_written_and_only_the_crate_rebuilt(self):
        self.assertEqual(self.embed(), self.library)
        self.assertEqual(self.rebuilds, 1)
        self.assertEqual(json.loads(self.metadata_file.read_bytes()), self.observed["metadata"])
        self.assertEqual(self.calls, ["observe", "inspect", "inspect"])

    def test_a_current_record_needs_no_rebuild(self):
        self.embedded = self.observed
        self.embed()
        self.assertEqual(self.rebuilds, 0)

    def test_a_verified_library_is_not_loaded_again(self):
        self.embed()
        self.calls.clear()
        self.embed()
        self.assertEqual(self.calls, [])
        self.assertEqual(self.rebuilds, 1)

    def test_a_changed_library_is_observed_again(self):
        self.embed()
        self.library.write_bytes(b"source changed")
        self.calls.clear()
        self.embed()
        self.assertEqual(self.calls[0], "observe")

    def test_a_rebuild_that_does_not_carry_the_metadata_fails(self):
        with patch.object(self, "rebuild", side_effect=lambda: self.library):
            with self.assertRaisesRegex(RuntimeError, "does not carry"):
                self.embed()


class PublicationTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.library = self.root / "fixture.dylib"
        self.library.write_bytes(b"not executable: metadata is mocked")
        self.declaration = self.root / "plugin.toml"
        # The embedded manifest's exact bytes (a text-mode write would turn its
        # newlines into CRLF on Windows).
        self.declaration.write_bytes(
            b'id = "acceptance.example"\nversion = "1.0.0"\nrequired_capabilities = ["example.read"]\n')
        self.observed = {"version": 2, "capabilities": 15, "metadata": {
            "plugin_id": "acceptance.example", "version": "1.0.0", "roles": ["backend"],
            "required_capabilities": ["example.read"], "contracts": [],
            "manifest_toml": self.declaration.read_bytes().decode()}}

    def publish(self):
        with patch.object(pack, "artifact_metadata", return_value=self.observed):
            return pack.install(self.library, self.root / "install", "backend", "build-label")

    def test_current_v3_receipt_preserves_profile_and_declaration(self):
        self.observed["version"] = 3
        self.observed["capabilities"] = 2047
        destination = self.publish()
        found = pack.discover(self.root / "install")
        self.assertEqual(found[0]["shared_descriptor"], self.observed)
        self.assertEqual((destination / self.declaration.name).read_bytes(),
                         self.declaration.read_bytes())

    def test_immutable_receipt_repeat_inventory_and_tamper_rejection(self):
        destination = self.publish()
        receipt = (destination / "artifact.json").read_bytes()
        self.assertEqual(self.publish(), destination)
        self.assertEqual((destination / "artifact.json").read_bytes(), receipt)
        found = pack.discover(self.root / "install")
        self.assertEqual(len(found), 1)
        self.assertEqual(found[0]["shared_descriptor"], self.observed)
        (destination / self.library.name).write_bytes(b"tampered")
        with self.assertRaises(RuntimeError):
            pack.discover(self.root / "install")
        with self.assertRaises(RuntimeError):
            self.publish()

    def test_receipt_mismatch_is_rejected_without_overwriting_it(self):
        destination = self.publish()
        receipt_path = destination / "artifact.json"
        value = json.loads(receipt_path.read_text())
        value["shared_descriptor"]["capabilities"] = 7
        receipt_path.write_text(json.dumps(value))
        corrupted = receipt_path.read_bytes()
        with self.assertRaises(RuntimeError):
            pack.discover(self.root / "install")
        with self.assertRaises(RuntimeError):
            self.publish()
        self.assertEqual(receipt_path.read_bytes(), corrupted)

    def test_v3_receipt_preserves_negotiated_capabilities(self):
        self.observed["version"] = 3
        self.observed["capabilities"] = 31
        self.publish()
        inventory = pack.discover(self.root / "install")
        self.assertEqual(len(inventory), 1)
        self.assertEqual(inventory[0]["shared_descriptor"]["version"], 3)
        self.assertEqual(inventory[0]["shared_descriptor"]["capabilities"], 31)

    def test_identity_role_version_declaration_and_capability_mismatches_do_not_publish(self):
        for field, value in (("plugin_id", "wrong"), ("version", "2.0.0"),
                             ("roles", ["frontend"]), ("manifest_toml", "wrong"),
                             ("required_capabilities", [])):
            with self.subTest(field=field):
                observed = copy.deepcopy(self.observed)
                observed["metadata"][field] = value
                with patch.object(pack, "artifact_metadata", return_value=observed):
                    with self.assertRaises(RuntimeError):
                        pack.install(self.library, self.root / "install", "backend", "label")
                self.assertFalse((self.root / "install").exists())


class GenerationTests(unittest.TestCase):
    def test_dylib_builds_select_dynamic_mode_by_cfg_not_feature(self):
        plain = pack.dynamic_mode_environment({"RUSTFLAGS": "-C debuginfo=1"})
        self.assertEqual(plain["RUSTFLAGS"], "-C debuginfo=1 --cfg bmux_plugin_dylib")
        empty = pack.dynamic_mode_environment({})
        self.assertEqual(empty["RUSTFLAGS"], "--cfg bmux_plugin_dylib")
        encoded = pack.dynamic_mode_environment({"CARGO_ENCODED_RUSTFLAGS": "-Cdebuginfo=1"})
        self.assertEqual(encoded["CARGO_ENCODED_RUSTFLAGS"].split("\x1f"),
                         ["-Cdebuginfo=1", "--cfg", "bmux_plugin_dylib"])
        self.assertNotIn("RUSTFLAGS", encoded)

    def test_component_features_come_from_implementation_metadata(self):
        manifest = tomllib.loads(
            '[package]\nname = "demo_plugin"\nversion = "0.0.0"\n\n'
            '[package.metadata.bmux-plugin.components.backend]\nfeatures = ["native"]\n'
            '[package.metadata.bmux-plugin.components.frontend]\nfeatures = ["native", "presentation"]\n')
        self.assertEqual(pack.component_features(manifest, "backend", []), ["native"])
        # Declared features come first; explicit ones extend without duplicates.
        self.assertEqual(pack.component_features(manifest, "frontend", ["native", "tui"]),
                         ["native", "presentation", "tui"])
        invalid = tomllib.loads(
            '[package]\nname = "demo_plugin"\nversion = "0.0.0"\n\n'
            '[package.metadata.bmux-plugin.components.backend]\nfeatures = "native"\n')
        with self.assertRaises(ValueError):
            pack.component_features(invalid, "backend", [])

    def test_packager_has_no_generated_wrapper_path(self):
        for legacy in ("generate", "build", "wrapper_target_dir", "workspace_patches"):
            self.assertNotIn(legacy, vars(pack))
        source = (ROOT / "scripts/package-plugin.py").read_text()
        self.assertNotIn("--sdk-manifest", source)


class DirectPackagingTests(unittest.TestCase):
    """Crates that export their own entry are built directly, never wrapped."""

    METADATA = {
        "target_directory": "/workspace/target",
        "packages": [
            {"id": "path+file:///work/plugin#demo_plugin@0.1.0", "name": "demo_plugin",
             "version": "0.1.0", "manifest_path": "/work/plugin/Cargo.toml", "source": None},
            {"id": "git+file:///repo/bmux?branch=master#abc#bmux_plugin_sdk@0.0.1",
             "name": "bmux_plugin_sdk", "version": "0.0.1",
             "manifest_path": "/cargo/git/bmux/packages/plugin-sdk/Cargo.toml",
             "source": "git+file:///repo/bmux?branch=master#abc"},
        ],
        "resolve": {"nodes": [
            {"id": "path+file:///work/plugin#demo_plugin@0.1.0",
             "deps": [{"name": "bmux_plugin_sdk",
                       "pkg": "git+file:///repo/bmux?branch=master#abc#bmux_plugin_sdk@0.0.1"}]},
        ]},
    }

    def test_role_features_select_self_packaging(self):
        manifest = {"features": {"dynamic-backend": []}}
        self.assertTrue(pack.packages_itself(manifest, "backend"))
        self.assertFalse(pack.packages_itself(manifest, "frontend"))
        self.assertFalse(pack.packages_itself({}, "backend"))

    def test_files_are_built_for_every_declared_component_and_named_for_their_system(self):
        with tempfile.TemporaryDirectory() as temporary:
            crate = Path(temporary, "demo-plugin")
            crate.mkdir()
            manifest = crate / "Cargo.toml"
            manifest.write_text('[package]\nname = "demo"\n[features]\n'
                                'dynamic-backend = []\ndynamic-frontend = []\n')
            self.assertEqual(pack.declared_roles(manifest), ["backend", "frontend"])
            contract = Path(temporary, "demo-plugin-api", "bpdl", "demo.bpdl")
            contract.parent.mkdir(parents=True)
            contract.write_text("component {\n    roles frontend;\n}\n")
            self.assertEqual(pack.declared_roles(manifest), ["frontend"])
            contract.write_text("component {\n    roles backend frontend;\n}\n")

            def build(_manifest, role, *_):
                library = Path(temporary, f"lib{role}.so")
                library.write_text(role)
                return library, {}

            folder = Path(temporary, "files")
            arguments = ["package-plugin.py", "--implementation-manifest", str(manifest), "--build",
                         "--target", "x86_64-unknown-linux-gnu", "--files", str(folder)]
            with (patch.object(pack, "build_direct", side_effect=build),
                  patch.object(pack, "artifact_metadata", return_value={"metadata": {"plugin_id": "a.demo"}}),
                  patch("builtins.print"), patch("sys.argv", arguments)):
                pack.main()
            self.assertEqual({path.name: path.read_text() for path in folder.iterdir()}, {
                "a.demo-backend-x86_64-unknown-linux-gnu.so": "backend",
                "a.demo-frontend-x86_64-unknown-linux-gnu.so": "frontend",
            })

    def test_sdk_comes_from_the_crates_own_resolved_graph(self):
        package = self.METADATA["packages"][0]
        self.assertEqual(pack.sdk_source(self.METADATA, package), "git+file:///repo/bmux?branch=master#abc")
        local = copy.deepcopy(self.METADATA)
        local["packages"][1]["source"] = None
        # Cargo reports absolute, native paths: rooted at a drive on Windows.
        sdk = Path(ROOT.anchor, "cargo", "git", "bmux", "packages", "plugin-sdk")
        local["packages"][1]["manifest_path"] = str(sdk / "Cargo.toml")
        expected = ("path+file:///C:/cargo/git/bmux/packages/plugin-sdk".replace("C:", ROOT.drive)
                    if ROOT.drive else "path+file:///cargo/git/bmux/packages/plugin-sdk")
        self.assertEqual(pack.sdk_source(local, package), expected)
        orphan = copy.deepcopy(self.METADATA)
        orphan["resolve"]["nodes"][0]["deps"] = []
        with self.assertRaises(RuntimeError):
            pack.sdk_source(orphan, package)

    def test_sdk_is_found_through_an_author_layer_and_must_be_unique(self):
        package = self.METADATA["packages"][0]
        plugin, sdk = package["id"], self.METADATA["packages"][1]["id"]
        layer = "path+file:///work/product-sdk#product_sdk@0.1.0"
        layered = copy.deepcopy(self.METADATA)
        layered["packages"].append({"id": layer, "name": "product_sdk", "version": "0.1.0",
                                    "manifest_path": "/work/product-sdk/Cargo.toml", "source": None})
        layered["resolve"]["nodes"] = [
            {"id": plugin, "deps": [{"name": "product_sdk", "pkg": layer}]},
            {"id": layer, "deps": [{"name": "bmux_plugin_sdk", "pkg": sdk}]},
        ]
        self.assertEqual(pack.sdk_source(layered, package), "git+file:///repo/bmux?branch=master#abc")

        dev_only = copy.deepcopy(self.METADATA)
        dev_only["resolve"]["nodes"][0]["deps"][0]["dep_kinds"] = [{"kind": "dev", "target": None}]
        with self.assertRaises(RuntimeError):
            pack.sdk_source(dev_only, package)

        other = "git+file:///repo/bmux?branch=master#def#bmux_plugin_sdk@0.0.1"
        twice = copy.deepcopy(layered)
        twice["packages"].append({"id": other, "name": "bmux_plugin_sdk", "version": "0.0.1",
                                  "manifest_path": "/cargo/git/bmux-def/packages/plugin-sdk/Cargo.toml",
                                  "source": "git+file:///repo/bmux?branch=master#def"})
        twice["resolve"]["nodes"][0]["deps"].append({"name": "bmux_plugin_sdk", "pkg": other})
        with self.assertRaisesRegex(RuntimeError, "more than one"):
            pack.sdk_source(twice, package)

    def test_build_runs_cargo_rustc_cdylib_with_role_feature_cfg_and_label(self):
        with tempfile.TemporaryDirectory() as temporary:
            implementation = Path(temporary) / "Cargo.toml"
            implementation.write_text(
                '[package]\nname = "demo_plugin"\nversion = "0.1.0"\n\n'
                '[features]\ndynamic-backend = []\nnative = []\n\n'
                '[package.metadata.bmux-plugin.components.backend]\nfeatures = ["native"]\n')
            metadata = copy.deepcopy(self.METADATA)
            metadata["packages"][0]["manifest_path"] = str(implementation)
            metadata["target_directory"] = str(Path(temporary) / "target")
            library = Path(temporary) / "libdemo_plugin.dylib"
            library.write_bytes(b"built by label-1")
            seen = {}

            class Process:
                def __init__(self, command, stdout, text, encoding, env):
                    seen.update(command=command, env=env)
                    self.stdout = iter([json.dumps({
                        "reason": "compiler-artifact", "package_id": metadata["packages"][0]["id"],
                        "target": {"crate_types": ["cdylib"]}, "filenames": [str(library)]}) + "\n"])
                def __enter__(self):
                    return self
                def __exit__(self, *args):
                    return False
                def wait(self):
                    return 0

            embedded = {}

            def embed(built, metadata_file, rebuild):
                embedded.update(built=built, metadata_file=metadata_file)
                return built

            with patch.object(pack, "cargo_metadata", return_value=metadata), \
                    patch.object(pack, "embed_metadata", side_effect=embed), \
                    patch.object(pack.subprocess, "Popen", Process):
                built, provenance = pack.build_direct(implementation, "backend", ["extra"], True,
                                                      None, None, "label-1")
            dylib_target = (Path(temporary) / "target/plugin-dylib").resolve()
            # The library is a snapshot only this artifact id writes, not
            # Cargo's output path, which every artifact id's build replaces.
            self.assertEqual(built, dylib_target / "artifacts/label-1/libdemo_plugin.dylib")
            self.assertEqual(built.read_bytes(), b"built by label-1")
            command = seen["command"]
            self.assertEqual(command[:2], ["cargo", "rustc"])
            self.assertIn("--crate-type", command)
            self.assertEqual(command[command.index("--crate-type") + 1], "cdylib")
            self.assertIn("--no-default-features", command)
            self.assertEqual(command[command.index("--features") + 1], "native,extra,dynamic-backend")
            self.assertEqual(command[command.index("--target-dir") + 1], str(dylib_target))
            self.assertIn("--release", command)
            flags = seen["env"].get("CARGO_ENCODED_RUSTFLAGS") or seen["env"].get("RUSTFLAGS")
            self.assertIn("bmux_plugin_dylib", flags)
            # The metadata the SDK compiles into the record section.
            self.assertIn("bmux_plugin_metadata", flags)
            self.assertEqual(seen["env"]["BMUX_PLUGIN_METADATA_FILE"], str(embedded["metadata_file"]))
            self.assertEqual(embedded["metadata_file"].parent, dylib_target / "plugin-metadata")
            self.assertEqual(embedded["built"], library)
            self.assertEqual(seen["env"]["BMUX_PLUGIN_ARTIFACT_ID"], "label-1")
            self.assertEqual(provenance["sdk_source"], "git+file:///repo/bmux?branch=master#abc")

    def test_a_later_build_of_another_artifact_id_leaves_a_snapshot_alone(self):
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary)
            built = target / "debug" / "libdemo_plugin.dylib"
            built.parent.mkdir()
            built.write_bytes(b"first")
            first = pack.snapshot_library(built, target, "first")
            # Cargo replaces its output path when another id rebuilds the crate.
            built.unlink()
            built.write_bytes(b"second")
            second = pack.snapshot_library(built, target, "second/../escape")
            self.assertEqual(first.read_bytes(), b"first")
            self.assertEqual(second.read_bytes(), b"second")
            self.assertEqual(second.parent.parent, target / "artifacts")
            self.assertEqual(pack.snapshot_library(built, target, "second/../escape"), second)


if __name__ == "__main__":
    unittest.main(verbosity=2)
