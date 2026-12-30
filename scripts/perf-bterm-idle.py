#!/usr/bin/env python3
"""Idle cost of a bterm window and its companion server, on a runtime this script owns.

    cargo xtask bterm build --profile release
    scripts/headless-window.sh run -- scripts/perf-bterm-idle.py \
        [--bterm EXECUTABLE] [--seconds 30] [--settle 15] [--output idle.json] \
        [--theme performance,pulse-border] [--sleep-panes 10]

(inside `nix develop`). Without --profile release that builds a debug bundle, whose numbers
mean nothing here. --bterm is by default the bundle built last (bterm-run/<host>/latest.json in
the Cargo target directory).

Launches bterm with a private managed root (`--managed-root`, `--no-bmux-config`, a
private HOME and XDG config/data/state/cache) and `BTERM_RENDER_TELEMETRY=1`, waits
--settle seconds for the window, companion and shell to start and quiet down, then
observes, without input, for --seconds:

- per process (bterm, and every process whose command line names the private root: its
  companion server and the server's panes): CPU time used (utime+stime from
  /proc/PID/stat), voluntary and involuntary context switches (/proc/PID/status: a
  voluntary switch is a wait that ended, so voluntary switches per second count wakeups),
  thread count, and what it read (/proc/PID/io: read calls and bytes per second, which
  shows a server that keeps rescanning /proc);
- bterm's own `bterm_idle` lines (event-loop iterations, window events, wakes, redraws,
  dispatches, presents and replays per second; printed by the first event after each
  second, so an idle window prints few).

--theme selects a theme stack (`[plugins.settings."bmux.theme"] themes = [...]`), for
example `performance,pulse-border` to measure animated borders. --bmux-config adds a
whole BMUX configuration overlay instead, --bterm-config a bterm one. --sleep-panes N opens N more panes in the
companion, each running `sleep`: a job in the foreground is what makes the server watch
a pane's processes, which the window's own idle shell does not. Run inside a display
(scripts/headless-window.sh gives a private headless one); never point it at a runtime
you use: it reads and signals only processes it started or whose command line names its
own fresh /tmp root.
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


def latest_bterm():
    """bterm in the bundle `cargo xtask bterm build` published last."""
    target = Path(os.environ.get("CARGO_TARGET_DIR") or Path(__file__).resolve().parent.parent / "target")
    built = sorted(target.glob("bterm-run/*/latest.json"), key=lambda path: path.stat().st_mtime)
    if not built:
        raise SystemExit(f"no bundle in {target}/bterm-run: run `cargo xtask bterm build --profile release`")
    return str(Path(json.loads(built[-1].read_text())["bundle"]) / "bterm")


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
    reads = {}
    try:
        for line in Path(f"/proc/{pid}/io").read_text().splitlines():
            key, _, rest = line.partition(":")
            reads[key] = int(rest)
    except OSError:
        pass  # not ours to read
    return {
        "read_calls": reads.get("syscr", 0),
        "read_bytes": reads.get("rchar", 0),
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


def open_sleep_panes(bterm, arguments, env, root, count):
    """Open `count` panes, in sessions of up to four, in the companion of the running bterm,
    each running `sleep` in the foreground of its shell; return once all of them do."""
    explained = subprocess.run(
        [bterm, *arguments, "config", "explain"],
        env=env, cwd=root, capture_output=True, text=True, check=True, timeout=60,
    ).stdout
    execution = json.loads(explained)["execution"]
    directories = {
        f"BMUX_{name}_DIR": execution[f"{name.lower()}_dir"]
        for name in ("CONFIG", "RUNTIME", "DATA", "STATE")
    }
    for index, first in enumerate(range(0, count, 4)):
        panes = min(4, count - first)
        lines = [f"new-session name=sleepers{index}"]
        lines += [f"split-pane direction={('vertical', 'horizontal')[pane % 2]}" for pane in range(1, panes)]
        lines += [f"send-keys keys='sleep 86400\\r' pane={pane}" for pane in range(1, panes + 1)]
        played = subprocess.run(
            [str(Path(bterm).with_name("bmux")), "playbook", "run", "-", "--target-server", "--json"],
            env=env | directories, cwd=root, input="\n".join(lines) + "\n",
            capture_output=True, text=True, timeout=300,
        )
        if played.returncode:
            raise RuntimeError(f"playbook failed: {played.stdout[-2000:]}\n{played.stderr[-2000:]}")
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        sleeping = [name for name in owned_processes(root, os.getpid()).values() if name == "sleep"]
        if len(sleeping) == count:
            return
        time.sleep(0.2)
    raise RuntimeError(f"{len(sleeping)} of {count} panes run sleep")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bterm", help="bterm executable inside a built bundle (default: the one built last)")
    parser.add_argument("--seconds", type=float, default=30.0)
    parser.add_argument("--settle", type=float, default=15.0)
    parser.add_argument("--theme", help="comma-separated theme stack, e.g. performance,pulse-border")
    parser.add_argument("--bmux-config", help="BMUX configuration overlay file")
    parser.add_argument("--bterm-config", help="bterm configuration file, e.g. with [bterm.shaders]")
    parser.add_argument("--sleep-panes", type=int, default=0, metavar="N",
                        help="also run `sleep` in N panes of a session of their own")
    parser.add_argument("--output")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    args.bterm = args.bterm or latest_bterm()
    if not sys.platform.startswith("linux"):
        parser.error("Linux only: reads /proc")
    if not (os.environ.get("WAYLAND_DISPLAY") or os.environ.get("DISPLAY")):
        parser.error("no display: run inside scripts/headless-window.sh run -- ...")
    root = Path(tempfile.mkdtemp(prefix="bterm-idle-", dir="/tmp"))
    root.chmod(0o700)
    for name in ["home", "config", "data", "state", "cache", "managed"]:
        (root / name).mkdir(mode=0o700)
    # A session at once, not the start screen.
    (root / "managed" / "state").mkdir(mode=0o700)
    (root / "managed" / "state" / "start.json").write_text('{"on_launch": "continue"}')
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
    arguments = ["--managed-root", str(root / "managed"), "--no-bmux-config",
                 "--bmux-config", str(overlay)]
    if args.bterm_config:
        arguments += ["--config", str(Path(args.bterm_config).resolve())]
    stderr_path = root / "bterm.stderr"
    with open(stderr_path, "wb") as stderr:
        bterm = subprocess.Popen(
            [args.bterm, *arguments],
            env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=stderr, start_new_session=True,
        )
    failure = None
    result = {}
    try:
        time.sleep(args.settle)
        if bterm.poll() is not None:
            raise RuntimeError(f"bterm exited during settle ({bterm.returncode}); see {stderr_path}")
        if args.sleep_panes:
            open_sleep_panes(args.bterm, arguments, env, root, args.sleep_panes)
            time.sleep(args.settle)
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
                "read_calls_per_s": round((last["read_calls"] - first["read_calls"]) / elapsed, 1),
                "read_kib_per_s": round((last["read_bytes"] - first["read_bytes"]) / elapsed / 1024, 1),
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
            "sleep_panes": args.sleep_panes,
            "load_average": os.getloadavg(),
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
