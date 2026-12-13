"""Native fixture lane: run with python3 packages/plugin/tests/native_loader_parity.py."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

TESTS = Path(__file__).resolve().parent
PACKAGE = TESTS.parent
SUFFIX = {"darwin": ".dylib", "linux": ".so", "win32": ".dll"}[sys.platform]


def run(*args, **kwargs):
    print(*args, flush=True)
    try:
        return subprocess.run(args, cwd=PACKAGE, check=True, text=True, encoding="utf-8", **kwargs)
    except subprocess.CalledProcessError as error:
        if error.stdout:
            print(error.stdout, file=sys.stderr)
        raise


def main(root):
    guest_env = os.environ.copy()
    if "CARGO_ENCODED_RUSTFLAGS" in guest_env:
        key = "CARGO_ENCODED_RUSTFLAGS"
        guest_env[key] = "\x1f".join(filter(None, [guest_env[key], "--cfg", "bmux_plugin_dylib"]))
    else:
        guest_env["RUSTFLAGS"] = (guest_env.get("RUSTFLAGS", "") + " --cfg bmux_plugin_dylib").strip()
    build = run("cargo", "build", "--locked", "-p", "bmux_plugin", "--example",
                "scoped_loader_native", "--message-format=json-render-diagnostics",
                env=guest_env, stdout=subprocess.PIPE)
    artifact, = (p for msg in map(json.loads, build.stdout.splitlines())
                 if msg.get("target", {}).get("name") == "scoped_loader_native"
                 for p in msg["filenames"] if p.endswith(SUFFIX))
    env = dict(os.environ, BMUX_ACCEPTANCE_NATIVE_ARTIFACT=artifact,
               BMUX_VERIFIED_NATIVE_ARTIFACT=artifact, BMUX_REJECTION_FIXTURES=str(root))
    for name in ["no_entry", "null_descriptor", "bad_header"]:
        run("rustc", "--edition=2024", "--crate-type=cdylib", "--cfg", name,
            str(TESTS / "fixtures/rejected_native.rs"), "-o", str(root / (name + SUFFIX)))
    for selection, names in [
        (["--test", "shared_plugin_scoped_loader"], [
            "native_loader_rejections", "scoped_dynamic_loader_buffer_growth_executes_mutation_once",
            "scoped_dynamic_pending_call_retains_library_after_observers_drop",
            "dynamic_loader_evidence_mismatches_do_not_execute_mutation",
            "scoped_dynamic_runtime_spawn_timer_cancel_panic_and_wake",
            "scoped_dynamic_event_bus_publish_subscribe_and_release",
            "scoped_dynamic_host_services_async_route_and_subscriptions"]),
        (["--lib"], ["loader::scoped::tests::" + name for name in [
            "verified_receipt_binds_retained_bytes_metadata_runtime_and_instance",
            "mismatched_selected_metadata_cannot_issue_artifact_receipt",
            "bare_native_load_cannot_issue_verified_receipt",
            "host_loads_selected_artifact_repeatedly_and_survives_source_replacement"]]),
    ]:
        build = run("cargo", "test", "--locked", "-p", "bmux_plugin", *selection,
                    "--no-run", "--message-format=json-render-diagnostics", stdout=subprocess.PIPE)
        binary, = (m["executable"] for m in map(json.loads, build.stdout.splitlines())
                   if m.get("executable") and m["profile"]["test"])
        for name in names:
            result = run(binary, name, "--exact", "--ignored", env=env, stdout=subprocess.PIPE)
            print(result.stdout)
            if "1 passed; 0 failed" not in result.stdout:
                raise RuntimeError(f"{name} did not execute")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        main(Path(directory))
