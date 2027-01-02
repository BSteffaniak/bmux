#!/usr/bin/env python3
"""Start the companion of a staged Bterm bundle without a window, use it again and stop it.

check-bterm-companion.py --bundle DIR

Runs `bterm managed-connect` twice, which starts and finds the companion as a window would,
then `bmux server stop`. Fails if the second run started another companion, or if the
companion is still there afterwards. Its directories are new and temporary.
"""

import argparse
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time

PATIENCE = 60


def running(pid):
    if os.name == "nt":
        listed = subprocess.run(
            ["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True, text=True, check=True
        )
        return str(pid) in listed.stdout
    return pathlib.Path(f"/proc/{pid}").exists()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", required=True, type=pathlib.Path)
    bundle = parser.parse_args().bundle.resolve()
    suffix = ".exe" if os.name == "nt" else ""
    environment = {
        name: value for name, value in os.environ.items() if not name.startswith(("BMUX_", "BTERM_"))
    }
    with tempfile.TemporaryDirectory(prefix="bterm-companion-", ignore_cleanup_errors=True) as root:
        root = pathlib.Path(root).resolve()

        def connect():
            started = time.monotonic()
            done = subprocess.run(
                [bundle / f"bterm{suffix}", "--managed-root", root, "--no-bmux-config", "managed-connect"],
                env=environment | {"BTERM_WINDOWS_PREVIEW": "1"},
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=360,
            )
            print(f"managed-connect ended with {done.returncode} after {time.monotonic() - started:.1f} s")
            if done.returncode != 0:
                print(done.stderr)
                for log in root.rglob("companion-startup.log"):
                    print(f"--- {log}\n{log.read_text(errors='replace')[-8000:]}")
                sys.exit("FAILED: the companion did not start")
            return json.loads(done.stdout)

        first, second = connect(), connect()
        pid, roots = first["process_id"], first["roots"]
        stopped = subprocess.run(
            [bundle / f"bmux{suffix}", "server", "stop"],
            env=environment
            | {f"BMUX_{name.upper()}": roots[name] for name in ("config_dir", "runtime_dir", "data_dir", "state_dir")},
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=120,
        )
        print(f"bmux server stop ended with {stopped.returncode}: {stopped.stdout.strip()} {stopped.stderr.strip()}")
        deadline = time.monotonic() + PATIENCE
        while running(pid) and time.monotonic() < deadline:
            time.sleep(0.2)
        left = running(pid)
        if (second["process_id"], second["instance"]) != (pid, first["instance"]):
            sys.exit(f"FAILED: the second start did not find the first's companion: {second}")
        if stopped.returncode != 0 or left:
            sys.exit(f"FAILED: the companion {pid} {'still runs' if left else 'was not stopped cleanly'}")
    print("passed: started, found again, stopped, nothing left")


if __name__ == "__main__":
    main()
