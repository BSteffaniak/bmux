#!/usr/bin/env python3
"""Keystroke latency of a real bterm window, from key arrival to present, on X11.

    cargo xtask bterm build --profile release
    cargo build --release -p bmux_perf_tools
    scripts/perf-bterm-keys.py [--bterm EXECUTABLE] \
        --perf-tools "$CARGO_TARGET_DIR/release/bmux-perf-tools" \
        [--keys 60] [--interval 0.15] [--settle 15] [--output keys.json]

(inside `nix develop`). --bterm is by default the bundle built last (bterm-run/<host>/latest.json
in the Cargo target directory).

Starts a private X server (Xvfb, its own display number) with Mesa's software Vulkan
(lavapipe), launches bterm on a private managed root with latency tracing on
(`BMUX_LATENCY_TRACE=1`; its companion inherits it and writes its marks to its runtime
directory's `companion-startup.log`), types --keys characters into the window with xdotool (XTEST),
one every --interval seconds so each echoes before the next, then joins both processes'
marks with `bmux-perf-tools report-key-latency`: key arrival to PTY write, accepted frame,
main-thread receipt, surface acquisition and present, per stage.

Marks are written as they happen (not buffered), since bterm is stopped with a signal.
Timings on lavapipe include software rendering; compare runs only with each other. It
reads and signals only processes it started or whose command line or environment names its
own fresh /tmp root. xdotool and Xvfb come from PATH, else from Nix (nixpkgs#xdotool,
nixpkgs#xorg.xorgserver).
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def latest_bterm():
    """bterm in the bundle `cargo xtask bterm build` published last."""
    target = Path(os.environ.get("CARGO_TARGET_DIR") or Path(__file__).resolve().parent.parent / "target")
    built = sorted(target.glob("bterm-run/*/latest.json"), key=lambda path: path.stat().st_mtime)
    if not built:
        raise SystemExit(f"no bundle in {target}/bterm-run: run `cargo xtask bterm build --profile release`")
    return str(Path(json.loads(built[-1].read_text())["bundle"]) / "bterm")


def tool(name, attribute):
    found = shutil.which(name)
    if found:
        return found
    out = subprocess.run(
        ["nix", "build", "--no-link", "--print-out-paths", f"nixpkgs#{attribute}"],
        capture_output=True, text=True, check=True,
    ).stdout.split()
    for path in out:
        candidate = Path(path) / "bin" / name
        if candidate.exists():
            return str(candidate)
    raise RuntimeError(f"{name} not found (nixpkgs#{attribute})")


def lavapipe_icd():
    for candidate in sorted(Path("/run/opengl-driver/share/vulkan/icd.d").glob("lvp_icd.*.json")) + sorted(
        Path("/usr/share/vulkan/icd.d").glob("lvp_icd.*.json")
    ):
        return str(candidate)
    raise RuntimeError("no lavapipe ICD found")


def owned_processes(root, keep):
    owned = set(keep)
    marker = str(root).encode()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if marker in (entry / "cmdline").read_bytes() or marker in (entry / "environ").read_bytes():
                owned.add(int(entry.name))
        except OSError:
            continue
    return owned


def companion_runtime_dirs(pids):
    """Runtime directories of managed companions among `pids`: a managed companion's
    runtime lives outside the managed root, in a short per-user directory
    (`/tmp/bt-<uid>/<hash>`, for the socket path), named by its `server.pid`."""
    found = []
    for base in {Path(f"/tmp/bt-{os.getuid()}"), Path(tempfile.gettempdir()) / f"bt-{os.getuid()}"}:
        if not base.is_dir():
            continue
        for directory in base.iterdir():
            try:
                pid = int((directory / "server.pid").read_text().split()[0])
            except (OSError, ValueError, IndexError):
                continue
            if pid in pids and directory not in found:
                found.append(directory)
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bterm", help="bterm executable inside a built bundle (default: the one built last)")
    parser.add_argument("--perf-tools", required=True, help="bmux-perf-tools executable")
    parser.add_argument("--keys", type=int, default=60)
    parser.add_argument("--interval", type=float, default=0.15)
    parser.add_argument("--settle", type=float, default=15.0)
    parser.add_argument("--display", type=int, default=0, help="X display number (default: free one)")
    parser.add_argument("--output")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    args.bterm = args.bterm or latest_bterm()
    if not sys.platform.startswith("linux"):
        parser.error("Linux only")
    xvfb, xdotool = tool("Xvfb", "xorg.xorgserver"), tool("xdotool", "xdotool")
    display = args.display or next(n for n in range(140, 400) if not Path(f"/tmp/.X11-unix/X{n}").exists())
    root = Path(tempfile.mkdtemp(prefix="bterm-keys-", dir="/tmp"))
    root.chmod(0o700)
    for name in ["home", "config", "data", "state", "cache", "managed", "xdg"]:
        (root / name).mkdir(mode=0o700)
    overlay = root / "bmux-overlay.toml"
    overlay.write_text(
        "[general]\n"
        'default_shell = "/bin/sh"\n'
        "[behavior]\n"
        "restore_last_layout = false\n"
        "pane_shell_integration = false\n"
    )
    icd = lavapipe_icd()
    env = {key: value for key, value in os.environ.items() if key in ("PATH", "LD_LIBRARY_PATH", "LANG", "LC_ALL")}
    env.update({
        "DISPLAY": f":{display}",
        "WINIT_UNIX_BACKEND": "x11",
        "XDG_RUNTIME_DIR": str(root / "xdg"),
        "VK_ICD_FILENAMES": icd,
        "VK_DRIVER_FILES": icd,
        "HOME": str(root / "home"),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "TERM": "xterm-256color",
        "BMUX_LATENCY_TRACE": "1",
        "BMUX_PHASE_TIMING_MODE": "stderr",
        "PERF_KEYS_ROOT": str(root),
    })
    server = subprocess.Popen(
        [xvfb, f":{display}", "-screen", "0", "1280x800x24", "-nolisten", "tcp"],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(root / "xvfb.log", "wb"),
        start_new_session=True,
    )
    bterm = None
    failure = None
    result = {}
    try:
        deadline = time.monotonic() + 20
        while not Path(f"/tmp/.X11-unix/X{display}").exists():
            if server.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f"Xvfb did not start; see {root / 'xvfb.log'}")
            time.sleep(0.1)
        bterm = subprocess.Popen(
            [args.bterm, "--managed-root", str(root / "managed"), "--no-bmux-config", "--bmux-config", str(overlay)],
            env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=open(root / "bterm.stderr", "wb"), start_new_session=True,
        )
        time.sleep(args.settle)
        if bterm.poll() is not None:
            raise RuntimeError(f"bterm exited ({bterm.returncode}); see {root / 'bterm.stderr'}")
        xenv = {"DISPLAY": f":{display}", "PATH": env["PATH"]}
        windows = subprocess.run(
            [xdotool, "search", "--pid", str(bterm.pid)], env=xenv, capture_output=True, text=True,
        ).stdout.split()
        if not windows:
            raise RuntimeError("bterm window not found")
        window = windows[-1]
        subprocess.run([xdotool, "windowfocus", "--sync", window], env=xenv, check=False, timeout=10)
        for index in range(args.keys):
            key = chr(ord("a") + index % 26)
            subprocess.run([xdotool, "key", "--window", window, key], env=xenv, check=True, timeout=10)
            time.sleep(args.interval)
        time.sleep(1.0)
        runtimes = companion_runtime_dirs(owned_processes(root, [bterm.pid]))
        companion_logs = [path / "companion-startup.log" for path in runtimes]
        if not companion_logs:
            raise RuntimeError("the companion's runtime directory (its marks) was not found")
        inputs = [str(root / "bterm.stderr"), *map(str, companion_logs)]
        report = root / "keys.json"
        command = [args.perf_tools, "report-key-latency", "--scenario", "bterm-x11", "--out-json", str(report)]
        for path in inputs:
            command += ["--input", path]
        printed = subprocess.run(command, capture_output=True, text=True, check=True).stdout
        print(printed, end="")
        result = json.loads(report.read_text())
        result.pop("events", None)
        result["inputs"] = [Path(path).name for path in inputs]
        result["keys_typed"] = args.keys
    except Exception as error:  # noqa: BLE001 - reported in the result
        failure = f"{type(error).__name__}: {error}"
    finally:
        pids = owned_processes(root, [bterm.pid] if bterm else [])
        runtimes = companion_runtime_dirs(pids)
        for pid in pids:
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
        time.sleep(2)
        for pid in pids:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
        if bterm:
            bterm.wait()
        os.killpg(server.pid, signal.SIGTERM)
        server.wait()
        for runtime in runtimes:
            shutil.rmtree(runtime, ignore_errors=True)
    result["failure"] = failure
    encoded = json.dumps(result, indent=2)
    if args.output:
        Path(args.output).write_text(encoded + "\n")
    print(encoded)
    if args.keep or failure:
        print(f"private root kept: {root}", file=sys.stderr)
    else:
        shutil.rmtree(root, ignore_errors=True)
    return 1 if failure else 0


if __name__ == "__main__":
    sys.exit(main())
