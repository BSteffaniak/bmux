#!/usr/bin/env python3
"""Server memory per pane, on an isolated bmux runtime this script owns.

    scripts/perf-pane-memory.py --bmux $CARGO_TARGET_DIR/release/bmux \
        [--counts 1,10,50,100] [--churn-sessions 50] [--churn-splits 3] \
        [--settle 2] [--output result.json]

Starts its own server (`server start --foreground-internal`) with private config,
runtime, data, state and log directories under a fresh /tmp directory, then:

1. samples the idle server (no panes);
2. grows the runtime to each pane count in --counts (sessions of up to four panes,
   created with `bmux playbook run --target-server` against this private server),
   sampling after each;
3. churns: --churn-sessions times, opens a session, splits it --churn-splits times,
   runs a program in every pane that draws inside DEC 2026 synchronized updates and
   sends a kitty graphics image, then kills the session; samples after the churn and
   again after --settle seconds, so retained (leaked or cached) memory shows.

Each sample reads the server process only (/proc/PID/smaps_rollup and status): RSS,
PSS, swap, anonymous memory, thread count, and the number of 64 MiB glibc malloc
arenas (mappings of exactly 64 MiB reserved address space, which is how glibc sizes
each secondary arena; with another allocator this reads 0). With --malloc-stats the
server runs with MIMALLOC_SHOW_STATS=1 and its allocator statistics, printed when it
exits, are kept in the result (mimalloc only; glibc prints nothing).

Linux only (/proc). It never connects to, signals or reads any server it did not start:
every command carries the private BMUX_* directories and `--runtime default --target
local`. The private root is removed at exit unless --keep.
"""
import argparse
import base64
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

PANES_PER_SESSION = 4
ARENA_KIB = 64 * 1024


def read_kv(path):
    values = {}
    for line in Path(path).read_text().splitlines():
        if ":" not in line:
            continue
        key, rest = line.split(":", 1)
        fields = rest.split()
        if fields and fields[0].isdigit():
            values[key.strip()] = int(fields[0])
    return values


def arena_count(pid):
    """Count glibc's secondary malloc arenas: 64 MiB-aligned anonymous reservations.

    glibc reserves each arena heap as one 64 MiB-aligned 64 MiB mapping (HEAP_MAX_SIZE on
    64-bit) and makes only the part in use writable, so it shows as a read-write mapping
    starting on a 64 MiB boundary followed by an inaccessible remainder, together exactly
    64 MiB. Other allocators' regions rarely have that shape; with mimalloc this reads 0.
    """
    try:
        text = Path(f"/proc/{pid}/maps").read_text()
    except OSError:
        return None
    vmas = []
    for line in text.splitlines():
        fields = line.split()
        if len(fields) != 5:  # anonymous mappings have no path
            continue
        start, end = (int(part, 16) for part in fields[0].split("-"))
        vmas.append((start, end, fields[1]))
    arena = ARENA_KIB * 1024
    count = 0
    for index, (start, end, perms) in enumerate(vmas):
        if start % arena or not perms.startswith("rw"):
            continue
        covered = end
        following = index + 1
        while covered < start + arena and following < len(vmas) and vmas[following][0] == covered:
            covered = vmas[following][1]
            following += 1
        if covered == start + arena:
            count += 1
    return count


def sample(pid, label, panes):
    rollup = read_kv(f"/proc/{pid}/smaps_rollup")
    status = read_kv(f"/proc/{pid}/status")
    threads = 0
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("Threads:"):
            threads = int(line.split()[1])
    return {
        "label": label,
        "panes": panes,
        "rss_kib": rollup.get("Rss", 0),
        "pss_kib": rollup.get("Pss", 0),
        "anonymous_kib": rollup.get("Anonymous", 0),
        "swap_kib": rollup.get("Swap", 0),
        "swap_pss_kib": rollup.get("SwapPss", 0),
        "rss_plus_swap_kib": rollup.get("Rss", 0) + rollup.get("Swap", 0),
        "vm_hwm_kib": status.get("VmHWM", 0),
        "threads": threads,
        "glibc_arenas_64mib": arena_count(pid),
    }


def kitty_image(width=64, height=64):
    """An RGB kitty graphics transmit-and-display escape, chunked as kitty requires."""
    raw = bytearray()
    for y in range(height):
        for x in range(width):
            raw += bytes((x * 4 % 256, y * 4 % 256, 128))
    payload = base64.b64encode(bytes(raw)).decode()
    chunks = [payload[i : i + 4096] for i in range(0, len(payload), 4096)]
    out = []
    for index, chunk in enumerate(chunks):
        more = 1 if index + 1 < len(chunks) else 0
        if index == 0:
            out.append(f"\033_Gf=24,s={width},v={height},a=T,m={more};{chunk}\033\\")
        else:
            out.append(f"\033_Gm={more};{chunk}\033\\")
    return "".join(out)


def churn_program(root):
    """A shell program: 20 synchronized-update repaints, then one kitty image."""
    image = root / "image.kitty"
    image.write_text(kitty_image())
    program = root / "churn.sh"
    program.write_text(
        "#!/bin/sh\n"
        "i=0\n"
        "while [ $i -lt 20 ]; do\n"
        "  printf '\\033[?2026h\\033[H\\033[2J'\n"
        "  j=0; while [ $j -lt 20 ]; do printf 'sync %s line %s ########################\\r\\n' $i $j; j=$((j+1)); done\n"
        "  printf '\\033[?2026l'\n"
        "  i=$((i+1))\n"
        "done\n"
        f"cat '{image}'\n"
        "printf '\\r\\nCHURN_DONE\\r\\n'\n"
    )
    program.chmod(0o700)
    return program


class Runtime:
    def __init__(self, bmux, root, malloc_stats):
        self.bmux = bmux
        self.root = root
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(root / "home"),
            "TMPDIR": str(root / "tmp"),
            "TERM": "xterm-256color",
            "LC_ALL": "C",
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_RUNTIME_DIR": str(root / "runtime"),
            "XDG_DATA_HOME": str(root / "data"),
            "XDG_STATE_HOME": str(root / "state"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "BMUX_CONFIG_DIR": str(root / "config"),
            "BMUX_RUNTIME_DIR": str(root / "runtime"),
            "BMUX_DATA_DIR": str(root / "data"),
            "BMUX_STATE_DIR": str(root / "state"),
            "BMUX_LOG_DIR": str(root / "logs"),
            "BMUX_CONFIG": str(root / "config" / "bmux.toml"),
            "BMUX_NO_BASE_CONFIG": "1",
            "BMUX_RUNTIME_NAME": "default",
            "BMUX_TARGET": "local",
        }
        if malloc_stats:
            self.env["MIMALLOC_SHOW_STATS"] = "1"
        for name in ["home", "tmp", "config", "runtime", "data", "state", "cache", "logs"]:
            (root / name).mkdir(mode=0o700)
        (root / "config" / "bmux.toml").write_text(
            "[general]\n"
            'default_shell = "/bin/sh"\n'
            "[behavior]\n"
            "restore_last_layout = false\n"
            "pane_shell_integration = false\n"
        )
        self.server = None
        self.session_index = 0

    def command(self, *args):
        return [self.bmux, "--runtime", "default", "--target", "local", *args]

    def start(self, timeout=120):
        self.server_log = open(self.root / "server.stderr", "wb")
        self.server = subprocess.Popen(
            self.command("server", "start", "--foreground-internal"),
            env=self.env,
            cwd=self.root,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=self.server_log,
            start_new_session=True,
        )
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.server.poll() is not None:
                raise RuntimeError(f"server exited: see {self.root / 'server.stderr'}")
            status = subprocess.run(
                self.command("server", "status"),
                env=self.env,
                cwd=self.root,
                capture_output=True,
                timeout=30,
            )
            if status.returncode == 0 and b"running" in status.stdout.lower():
                return
            time.sleep(0.25)
        raise RuntimeError("server did not become ready")

    def playbook(self, text, timeout=300):
        result = subprocess.run(
            self.command("playbook", "run", "-", "--target-server", "--json"),
            env=self.env,
            cwd=self.root,
            input=text.encode(),
            capture_output=True,
            timeout=timeout,
        )
        if result.returncode != 0:
            raise RuntimeError(
                "playbook failed:\n" + text + "\nstdout:\n" + result.stdout.decode(errors="replace")[-4000:]
                + "\nstderr:\n" + result.stderr.decode(errors="replace")[-4000:]
            )
        return result

    def add_session(self, panes, program=None):
        self.session_index += 1
        name = f"pm{self.session_index}"
        lines = [f"new-session name={name}"]
        for _ in range(panes - 1):
            lines.append("split-pane direction=vertical" if len(lines) % 2 else "split-pane direction=horizontal")
        if program is not None:
            for pane in range(1, panes + 1):
                lines.append(f"send-keys keys='{program}\\r' pane={pane}")
            for pane in range(1, panes + 1):
                lines.append(f"wait-for pattern='CHURN_DONE' pane={pane} timeout=20000")
        self.playbook("\n".join(lines) + "\n")
        return name

    def kill_session(self, name):
        self.playbook(f"kill-session name={name}\n")

    def stop(self, timeout=60):
        if self.server is None:
            return None
        subprocess.run(
            self.command("server", "stop"),
            env=self.env,
            cwd=self.root,
            capture_output=True,
            timeout=timeout,
        )
        try:
            self.server.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            os.killpg(self.server.pid, signal.SIGKILL)
            self.server.wait()
        self.server_log.close()
        return self.server.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bmux", required=True, help="bmux executable (absolute path)")
    parser.add_argument("--counts", default="1,10,50,100")
    parser.add_argument("--churn-sessions", type=int, default=50)
    parser.add_argument("--churn-splits", type=int, default=3)
    parser.add_argument("--settle", type=float, default=2.0)
    parser.add_argument("--malloc-stats", action="store_true")
    parser.add_argument("--output")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    if not sys.platform.startswith("linux"):
        parser.error("Linux only: reads /proc")
    bmux = str(Path(args.bmux).resolve())
    counts = sorted({int(value) for value in args.counts.split(",") if value})
    # A short root: the server's socket path must fit in a socket address.
    root = Path(tempfile.mkdtemp(prefix="bmux-pm-", dir="/tmp"))
    root.chmod(0o700)
    runtime = Runtime(bmux, root, args.malloc_stats)
    samples = []
    failure = None
    try:
        runtime.start()
        pid = runtime.server.pid
        time.sleep(args.settle)
        samples.append(sample(pid, "idle", 0))
        panes = 0
        for target in counts:
            while panes < target:
                batch = min(PANES_PER_SESSION, target - panes)
                runtime.add_session(batch)
                panes += batch
            time.sleep(args.settle)
            samples.append(sample(pid, f"panes={target}", panes))
        if args.churn_sessions > 0:
            program = churn_program(root)
            for _ in range(args.churn_sessions):
                name = runtime.add_session(args.churn_splits + 1, program=str(program))
                runtime.kill_session(name)
            samples.append(sample(pid, f"after-churn sessions={args.churn_sessions}x{args.churn_splits + 1}", panes))
            time.sleep(max(args.settle, 5.0))
            samples.append(sample(pid, "after-churn settled", panes))
    except Exception as error:  # noqa: BLE001 - reported in the result
        failure = f"{type(error).__name__}: {error}"
    finally:
        exit_code = runtime.stop()
    malloc_stats = None
    if args.malloc_stats:
        text = (root / "server.stderr").read_text(errors="replace")
        lines = [line for line in text.splitlines() if "heap stats" in line or line.strip().startswith(("reserved", "committed", "reset", "purged", "touched", "segments", "pages", "process", "threads", "mmaps", "commits", "searches", "numa", "elapsed"))]
        malloc_stats = "\n".join(lines[-80:]) or None
    result = {
        "schema_version": 1,
        "bmux": bmux,
        "counts": counts,
        "samples": samples,
        "per_pane_kib": per_pane(samples),
        "server_exit_code": exit_code,
        "malloc_stats": malloc_stats,
        "failure": failure,
    }
    encoded = json.dumps(result, indent=2)
    if args.output:
        Path(args.output).write_text(encoded + "\n")
    print(encoded)
    if args.keep or failure:
        print(f"private root kept: {root}", file=sys.stderr)
    else:
        shutil.rmtree(root, ignore_errors=True)
    return 1 if failure else 0


def per_pane(samples):
    """Marginal RSS+swap per pane between the idle sample and each pane count."""
    idle = next((s for s in samples if s["panes"] == 0 and s["label"] == "idle"), None)
    if idle is None:
        return {}
    out = {}
    for item in samples:
        if item["label"].startswith("panes=") and item["panes"]:
            delta = item["rss_plus_swap_kib"] - idle["rss_plus_swap_kib"]
            out[str(item["panes"])] = round(delta / item["panes"], 1)
    return out


if __name__ == "__main__":
    sys.exit(main())
