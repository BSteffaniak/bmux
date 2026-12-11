#!/usr/bin/env python3
"""Focused packaging tests: no Cargo, native build, daemon or user installation."""
import copy
import ctypes
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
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
acceptance = load("acceptance_under_test", "package-plugin-acceptance.py")
artifact_acceptance = load("artifact_acceptance_under_test", "shared-plugin-artifact-acceptance.py")


class DescriptorTests(unittest.TestCase):
    def descriptor(self, version=2, capabilities=15, size=None):
        callback_type = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.c_void_p, ctypes.c_size_t,
                                         ctypes.POINTER(ctypes.c_size_t))
        payload = json.dumps({"plugin_id": "acceptance.scoped-loader", "version": "1.0.0",
                              "roles": ["backend"]}).encode()

        def metadata(output, capacity, required):
            required[0] = len(payload)
            if capacity < len(payload):
                return 3
            ctypes.memmove(output, payload, len(payload))
            return 0

        class Descriptor(ctypes.Structure):
            _fields_ = [("size", ctypes.c_uint32), ("version", ctypes.c_uint32),
                        ("capabilities", ctypes.c_uint64)] + [
                (name, ctypes.c_void_p) for name in
                ("start_scoped", "metadata", "create", "destroy", "start", "read", "cancel", "ack")]
            if version == 3:
                _fields_ += [("declarations", ctypes.c_void_p)]
            if version == 3 and capabilities & 2048:
                _fields_ += [("read_wake", ctypes.c_void_p)]

        callback = callback_type(metadata)
        table = Descriptor(ctypes.sizeof(Descriptor) if size is None else size,
                           version, capabilities, 1, ctypes.cast(callback, ctypes.c_void_p),
                           1, 1, 1, 1, 1, 1, *([1] if version == 3 else []),
                           *([1] if version == 3 and capabilities & 2048 else []))

        class Entry:
            def __call__(self):
                return ctypes.addressof(table)

        class Library:
            bmux_plugin_entry_v2 = Entry()

        return Library(), table, callback

    def test_scoped_descriptor_layout_and_all_capabilities(self):
        library, table, callback = self.descriptor()
        with patch.object(pack.ctypes, "CDLL", return_value=library):
            observed = pack.artifact_metadata(Path(__file__))
        self.assertEqual(observed["capabilities"], 15)
        self.assertEqual(observed["metadata"]["plugin_id"], "acceptance.scoped-loader")

    def test_v3_descriptor_and_declarations_required(self):
        library, table, callback = self.descriptor(version=3, capabilities=31)
        with patch.object(pack.ctypes, "CDLL", return_value=library):
            self.assertEqual(pack.artifact_metadata(Path(__file__))["version"], 3)
            table.declarations = None
            with self.assertRaisesRegex(RuntimeError, "declarations"):
                pack.artifact_metadata(Path(__file__))

    def test_identity_harness_negotiates_v2_v3_and_rejects_wrong_id(self):
        for version, capabilities in ((2, 15), (3, 31)):
            library, table, callback = self.descriptor(version=version, capabilities=capabilities)
            with patch.object(artifact_acceptance.ctypes, "CDLL", return_value=library):
                observed = artifact_acceptance.inspect_artifact("acceptance.scoped-loader", Path(__file__), 2)
                self.assertEqual(observed["abi_version"], version)
                with self.assertRaisesRegex(ValueError, "identity mismatch"):
                    artifact_acceptance.inspect_artifact("bcode.filesystem", Path(__file__), 2)

    def test_supported_v3_profiles_preserve_observed_capabilities(self):
        for capabilities in (31, 127, 255, 511, 1023, 2047, 4095, 8191):
            with self.subTest(capabilities=capabilities):
                library, table, callback = self.descriptor(version=3, capabilities=capabilities)
                with patch.object(pack.ctypes, "CDLL", return_value=library):
                    observed = pack.artifact_metadata(Path(__file__))
                self.assertEqual(observed["capabilities"], capabilities)
                self.assertEqual(observed["version"], 3)

    def test_host_wake_profile_requires_read_wake_tail(self):
        library, table, callback = self.descriptor(version=3, capabilities=4095)
        with patch.object(pack.ctypes, "CDLL", return_value=library):
            self.assertEqual(pack.artifact_metadata(Path(__file__))["capabilities"], 4095)
            table.read_wake = None
            with self.assertRaisesRegex(RuntimeError, "read_wake"):
                pack.artifact_metadata(Path(__file__))

    def test_missing_scoped_operation_rejected(self):
        library, table, callback = self.descriptor()
        table.start_scoped = None
        with patch.object(pack.ctypes, "CDLL", return_value=library):
            with self.assertRaisesRegex(RuntimeError, "incomplete"):
                pack.artifact_metadata(Path(__file__))

    def test_descriptor_version_size_and_missing_or_unknown_capabilities_rejected(self):
        for arguments in ({"version": 1}, {"version": 4}, {"size": 8}, {"capabilities": 7}, {"capabilities": 31},
                          {"version": 3, "capabilities": 15}, {"version": 3, "capabilities": 63},
                          {"version": 3, "capabilities": 1024}, {"version": 3, "capabilities": 3071},
                          {"version": 3, "capabilities": 2048}, {"version": 3, "capabilities": 6143},
                          {"version": 3, "capabilities": 16383}, {"version": 2, "capabilities": 2063},
                          {"version": 3, "capabilities": 4095, "size": 88},
                          {"version": 3, "capabilities": 31, "size": 80}):
            with self.subTest(arguments=arguments):
                library, table, callback = self.descriptor(**arguments)
                with patch.object(pack.ctypes, "CDLL", return_value=library):
                    with self.assertRaises(RuntimeError):
                        pack.artifact_metadata(Path(__file__))


class PublicationTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.library = self.root / "fixture.dylib"
        self.library.write_bytes(b"not executable: metadata is mocked")
        self.declaration = self.root / "plugin.toml"
        self.declaration.write_text('id = "acceptance.example"\nversion = "1.0.0"\nrequired_capabilities = ["example.read"]\n')
        self.observed = {"version": 2, "capabilities": 15, "metadata": {
            "plugin_id": "acceptance.example", "version": "1.0.0", "roles": ["backend"],
            "required_capabilities": ["example.read"], "contracts": [],
            "manifest_toml": self.declaration.read_text()}}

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

    @unittest.skipIf(sys.platform == "win32", "POSIX durable publisher")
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

    @unittest.skipIf(sys.platform == "win32", "POSIX durable publisher")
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

    @unittest.skipIf(sys.platform == "win32", "POSIX durable publisher")
    def test_v3_receipt_preserves_negotiated_capabilities(self):
        self.observed["version"] = 3
        self.observed["capabilities"] = 31
        self.publish()
        inventory = pack.discover(self.root / "install")
        self.assertEqual(len(inventory), 1)
        self.assertEqual(inventory[0]["shared_descriptor"]["version"], 3)
        self.assertEqual(inventory[0]["shared_descriptor"]["capabilities"], 31)

    @unittest.skipIf(sys.platform == "win32", "POSIX durable publisher")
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

    def test_fixture_is_one_self_packaging_crate_without_a_wrapper(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "fixture"
            manifest = acceptance.fixture_package(ROOT, output, vars(pack))
            value = tomllib.loads(manifest.read_text())
            self.assertEqual(value["lib"]["crate-type"], ["rlib"])
            self.assertEqual(value["lib"]["path"], "src/scoped_loader_native.rs")
            self.assertEqual(set(value["dependencies"]), {"bmux_plugin", "bmux_plugin_sdk", "serde_json", "tokio"})
            self.assertTrue(pack.packages_itself(value, "backend"))
            self.assertNotIn("members", value["workspace"])
            self.assertFalse((output / "implementation").exists(), "no wrapper/implementation split")
            fixtures = ROOT / "packages/plugin/tests/fixtures"
            for name in ("scoped_loader_native.rs", "scoped_loader_definition.rs"):
                self.assertEqual((output / "src" / name).read_bytes(), (fixtures / name).read_bytes())
            self.assertEqual((output / "Cargo.lock").read_bytes(), (ROOT / "Cargo.lock").read_bytes())
            identity = json.loads((output / "packaging.json").read_text())
            self.assertEqual(identity["abi_version"], pack.ABI_VERSION)
            self.assertEqual(identity["required_capabilities"], pack.REQUIRED_CAPABILITIES)
            self.assertEqual(identity["expected_id"], "acceptance.scoped-loader")
            # Regenerating an earlier output is allowed; foreign directories are not.
            acceptance.fixture_package(ROOT, output, vars(pack))
            foreign = Path(temporary) / "foreign"
            foreign.mkdir()
            (foreign / "keep").write_text("x")
            with self.assertRaises(ValueError):
                acceptance.fixture_package(ROOT, foreign, vars(pack))


    def test_driver_generates_only_the_fixture_without_cargo(self):
        with tempfile.TemporaryDirectory() as temporary:
            with patch.dict("os.environ", {"PATH": ""}):
                subprocess.run([sys.executable, str(ROOT / "scripts/package-plugin-acceptance.py"),
                                "--bcode-root", str(Path(temporary) / "bcode"),
                                "--output", temporary], check=True)
            self.assertTrue((Path(temporary) / "scoped-loader/Cargo.toml").exists())
            # Every other artifact is a crate that packages itself: nothing is generated.
            for domain in ("hello", "file-references", "filesystem", "shell"):
                self.assertFalse((Path(temporary) / domain / "Cargo.toml").exists())
            self.assertFalse((Path(temporary) / "acceptance-artifacts.json").exists())

    def test_built_artifact_report_records_exact_filesystem_and_shell_paths(self):
        bcode = ROOT.parents[1] / "wt-bcode/shared-plugin-architecture"
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            def built_direct(manifest, role, features, release, target, target_dir, artifact_id):
                # Build-result plumbing only: no native code is loaded here.
                name = manifest.parent.name.removesuffix("-plugin")
                return output / name / "cargo-selected-native-artifact", {}
            with patch.object(acceptance.runpy, "run_path",
                              return_value={**vars(pack), "build_direct": built_direct}):
                with patch.object(sys, "argv", ["acceptance", "--bcode-root", str(bcode),
                                               "--output", str(output), "--build"]):
                    acceptance.main()
            report = json.loads((output / "acceptance-artifacts.json").read_text())
            self.assertEqual(len(report["artifacts"]), 5)
            for domain in ("filesystem", "shell"):
                artifact = str(output / domain / "cargo-selected-native-artifact")
                self.assertEqual(report["environment"][f"BCODE_{domain.upper()}_BACKEND_ARTIFACT"], artifact)
                self.assertIn({"expected_id": f"bcode.{domain}", "path": artifact}, report["artifacts"])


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

    def test_sdk_comes_from_the_crates_own_resolved_graph(self):
        package = self.METADATA["packages"][0]
        self.assertEqual(pack.sdk_source(self.METADATA, package), "git+file:///repo/bmux?branch=master#abc")
        local = copy.deepcopy(self.METADATA)
        local["packages"][1]["source"] = None
        self.assertEqual(pack.sdk_source(local, package),
                         "path+file:///cargo/git/bmux/packages/plugin-sdk")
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
                def __init__(self, command, stdout, text, env):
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

            with patch.object(pack, "cargo_metadata", return_value=metadata), \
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

    def test_self_packaging_crates_reject_a_substituted_sdk(self):
        with tempfile.TemporaryDirectory() as temporary:
            implementation = Path(temporary) / "Cargo.toml"
            implementation.write_text('[package]\nname = "demo"\nversion = "0.1.0"\n\n'
                                      '[features]\ndynamic-backend = []\n')
            argv = ["package-plugin.py", "--implementation-manifest", str(implementation),
                    "--sdk-manifest", str(ROOT / "packages/plugin-sdk/Cargo.toml"), "--build"]
            with patch.object(sys, "argv", argv), self.assertRaises(SystemExit):
                pack.main()


if __name__ == "__main__":
    unittest.main(verbosity=2)
