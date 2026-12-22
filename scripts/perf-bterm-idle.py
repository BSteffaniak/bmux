#!/usr/bin/env python3
"""Idle cost of a bterm window and its companion server, on a runtime this script owns.

    scripts/headless-window.sh run -- scripts/perf-bterm-idle.py \
        --bterm $CARGO_TARGET_DIR/bterm-run/x86_64-unknown-linux-gnu/Bterm/bin/bterm \
        [--seconds 30] [--settle 15] [--theme performance,pulse-border] [--output idle.json]

Launches bterm with a private managed root (`--managed-root`, `--no-bmux-config`, a
private HOME and XDG config/data/state/cache) and `BTERM_RENDER_TELEMETRY=1`, waits
--settle seconds for the window, companion and shell to start and quiet down, then
observes, without input, for --seconds:

- per process (bterm, and every process whose command line names the private root: its
  companion server and the server's panes): CPU time used (utime+stime from
  /proc/PID/stat), voluntary and involuntary context switches (/proc/PID/status: a
  voluntary switch is a wait that ended, so voluntary switches per second count wakeups),
  and thread count;
- bterm's own `bterm_idle` lines (event-loop iterations, window events, wakes, redraws,
  dispatches, presents and replays per second; printed by the first event after each
  second, so an idle window prints few).

--theme selects a theme stack (`[plugins.settings."bmux.theme"] themes = [...]`), for
example `performance,pulse-border` to measure animated borders. --bmux-config adds a
whole BMUX configuration overlay instead. Run inside a display (scripts/headless-window.sh
gives a private headless one); never point it at a runtime you use: it reads and signals
only processes it started or whose command line names its own fresh /tmp root.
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

CLOCK_TICKS = os.sysconf("SC_CLK_TCK")


def proc_sample(pid):
    try:
        stat = Path(f"/proc/{pid}/stat").read_text()
        status = Path(f"/proc/{pid}/status").read_text()
    except OSError:
        return None
    # Fields after the parenthesized command name: utime and stime are 14th/15th overall.
    fields = stat.rsplit(")", 1)[1].split()
    utime, stime = int(fields[11]), int(fields[12])
    values = {}
    for line in status.splitlines():
        key, _, rest = line.partition(":")
        if key in ("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches", "Threads", "VmRSS"):
            values[key] = int(rest.split()[0])
    return {
        "cpu_s": (utime + stime) / CLOCK_TICKS,
        "voluntary": values.get("voluntary_ctxt_switches", 0),
        "involuntary": values.get("nonvoluntary_ctxt_switches", 0),
        "threads": values.get("Threads", 0),
        "rss_kib": values.get("VmRSS", 0),
    }


def thread_switches(pid):
    """Voluntary context switches summed over every thread of `pid`."""
    total = 0
    try:
        tasks = list(Path(f"/proc/{pid}/task").iterdir())
    except OSError:
        return 0
    for task in tasks:
        try:
            for line in (task / "status").read_text().splitlines():
                if line.startswith("voluntary_ctxt_switches:"):
                    total += int(line.split()[1])
        except OSError:
            continue
    return total


def owned_processes(root, bterm_pid):
    """bterm, and every process whose command line or environment names `root`."""
    owned = {bterm_pid: "bterm"}
    marker = str(root).encode()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == bterm_pid:
            continue
        try:
            cmdline = (entry / "cmdline").read_bytes()
            environ = (entry / "environ").read_bytes()
        except OSError:
            continue
        if marker in cmdline or marker in environ:
            name = cmdline.split(b"\0", 1)[0].decode(errors="replace")
            owned[pid] = Path(name).name or "?"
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
    parser.add_argument("--bterm", required=True, help="bterm executable inside a built bundle")
    parser.add_argument("--seconds", type=float, default=30.0)
    parser.add_argument("--settle", type=float, default=15.0)
    parser.add_argument("--theme", help="comma-separated theme stack, e.g. performance,pulse-border")
    parser.add_argument("--bmux-config", help="BMUX configuration overlay file")
    parser.add_argument("--output")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    if not sys.platform.startswith("linux"):
        parser.error("Linux only: reads /proc")
    if not (os.environ.get("WAYLAND_DISPLAY") or os.environ.get("DISPLAY")):
        parser.error("no display: run inside scripts/headless-window.sh run -- ...")
    root = Path(tempfile.mkdtemp(prefix="bterm-idle-", dir="/tmp"))
    root.chmod(0o700)
    for name in ["home", "config", "data", "state", "cache", "managed"]:
        (root / name).mkdir(mode=0o700)
    overlay = root / "bmux-overlay.toml"
    text = (
        "[general]\n"
        'default_shell = "/bin/sh"\n'
        "[behavior]\n"
        "restore_last_layout = false\n"
        "pane_shell_integration = false\n"
    )
    if args.theme:
        themes = ", ".join(json.dumps(name) for name in args.theme.split(",") if name)
        text += f'[plugins.settings."bmux.theme"]\nthemes = [{themes}]\n'
    if args.bmux_config:
        text += "\n" + Path(args.bmux_config).read_text()
    overlay.write_text(text)
    env = {
        key: value
        for key, value in os.environ.items()
        if key in ("PATH", "WAYLAND_DISPLAY", "DISPLAY", "XDG_RUNTIME_DIR", "WINIT_UNIX_BACKEND",
                   "VK_ICD_FILENAMES", "VK_DRIVER_FILES", "WGPU_BACKEND", "LD_LIBRARY_PATH",
                   "LANG", "LC_ALL")
    }
    env.update({
        "HOME": str(root / "home"),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "TERM": "xterm-256color",
        "BTERM_RENDER_TELEMETRY": "1",
        # Names the root in every child's environment, so the sampler can find them.
        "PERF_IDLE_ROOT": str(root),
    })
    stderr_path = root / "bterm.stderr"
    with open(stderr_path, "wb") as stderr:
        bterm = subprocess.Popen(
            [args.bterm, "--managed-root", str(root / "managed"), "--no-bmux-config",
             "--bmux-config", str(overlay)],
            env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=stderr, start_new_session=True,
        )
    failure = None
    result = {}
    try:
        time.sleep(args.settle)
        if bterm.poll() is not None:
            raise RuntimeError(f"bterm exited during settle ({bterm.returncode}); see {stderr_path}")
        processes = owned_processes(root, bterm.pid)
        before = {pid: (proc_sample(pid), thread_switches(pid)) for pid in processes}
        idle_lines_before = stderr_path.read_text(errors="replace").count("bterm_idle")
        started = time.monotonic()
        time.sleep(args.seconds)
        elapsed = time.monotonic() - started
        after = {pid: (proc_sample(pid), thread_switches(pid)) for pid in processes}
        per_process = []
        for pid, name in sorted(processes.items(), key=lambda item: item[1]):
            (first, first_threads), (last, last_threads) = before[pid], after[pid]
            if first is None or last is None:
                continue
            per_process.append({
                "pid": pid,
                "name": name,
                "cpu_percent": round(100 * (last["cpu_s"] - first["cpu_s"]) / elapsed, 3),
                "wakeups_per_s": round((last_threads - first_threads) / elapsed, 2),
                "process_voluntary_switches_per_s": round((last["voluntary"] - first["voluntary"]) / elapsed, 2),
                "involuntary_switches_per_s": round((last["involuntary"] - first["involuntary"]) / elapsed, 2),
                "threads": last["threads"],
                "rss_kib": last["rss_kib"],
            })
        idle_lines = [
            line for line in stderr_path.read_text(errors="replace").splitlines()
            if line.startswith("bterm_idle")
        ][idle_lines_before:]
        result = {
            "schema_version": 1,
            "bterm": str(Path(args.bterm).resolve()),
            "theme": args.theme,
            "settle_s": args.settle,
            "observed_s": round(elapsed, 3),
            "processes": per_process,
            "bterm_idle_lines": idle_lines,
        }
    except Exception as error:  # noqa: BLE001 - reported in the result
        failure = f"{type(error).__name__}: {error}"
    finally:
        processes = owned_processes(root, bterm.pid)
        runtimes = companion_runtime_dirs(set(processes))
        for pid in processes:
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and any(Path(f"/proc/{pid}").exists() for pid in processes):
            time.sleep(0.2)
        for pid in processes:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
        bterm.wait()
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
