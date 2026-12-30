#!/usr/bin/env python3
"""Keystroke latency of a real bterm window, from sending the key to present, on X11.

    cargo xtask bterm build --profile release
    cargo build --release -p bmux_perf_tools
    scripts/perf-bterm-keys.py [--bterm EXECUTABLE] \
        --perf-tools "$CARGO_TARGET_DIR/release/bmux-perf-tools" \
        [--keys 60] [--interval 0.15] [--settle 15] \
        [--load none|flood|repaint|picture] \
        [--size 3840x2160] [--bterm-config FILE] [--vulkan-driver ICD.json] [--running-display N] [--output keys.json]

(inside `nix develop`). --bterm is by default the bundle built last (bterm-run/<host>/latest.json
in the Cargo target directory).

Starts a private X server (Xvfb, its own display number) with Mesa's software Vulkan
(lavapipe), launches bterm on a private managed root with latency tracing on
(`BMUX_LATENCY_TRACE=1`; its companion inherits it and writes its marks to its runtime
directory's `companion-startup.log`), types --keys characters into the window (XTEST), one
about every --interval seconds so each echoes before the next, then joins both processes'
marks with `bmux-perf-tools report-key-latency`: sending the key to its arrival, PTY write,
accepted frame, main-thread receipt, surface acquisition and present, per stage.

Times count from just before the X server is given the key, not from when bterm sees it: a
busy window sees it late, and `key_to_input` is that wait. The run fails unless every key
sent arrived at the window and at the program.

--load has a second pane beside the one typed into draw all the while: `flood` prints lines
as fast as it can, `repaint` rewrites all of its cells, and `picture` shows a new 4096x4096
PNG every second. The marks of frames do not say whose cells they show, so under load the
stages from `frame` on are those of the first frame after the echo was applied.

--size is the window's, in pixels. --vulkan-driver names the driver manifest to draw with in place
of lavapipe's; a GPU cannot show anything on Xvfb, so --running-display then names a private X
server that can, such as a rootful Xwayland. It must have no window manager. Never name the
display you work on: keys are typed into whatever has the focus.

Marks are written as they happen (not buffered), since bterm is stopped with a signal.
Timings on lavapipe include software rendering; compare runs only with each other. It
reads and signals only processes it started or whose command line or environment names its
own fresh /tmp root. xdotool and Xvfb come from PATH, libX11 and libXtst from LD_LIBRARY_PATH,
else from Nix (nixpkgs#xdotool, nixpkgs#xorg.xorgserver, nixpkgs#xorg.libX11,
nixpkgs#xorg.libXtst).
"""
import argparse
import base64
import ctypes
import json
import os
from pathlib import Path
import random
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import zlib


def latest_bterm():
    """bterm in the bundle `cargo xtask bterm build` published last."""
    target = Path(os.environ.get("CARGO_TARGET_DIR") or Path(__file__).resolve().parent.parent / "target")
    built = sorted(target.glob("bterm-run/*/latest.json"), key=lambda path: path.stat().st_mtime)
    if not built:
        raise SystemExit(f"no bundle in {target}/bterm-run: run `cargo xtask bterm build --profile release`")
    return str(Path(json.loads(built[-1].read_text())["bundle"]) / "bterm")


def tool(name, attribute):
    return shutil.which(name) or from_nix("bin", name, attribute)


def library(name, attribute):
    for folder in filter(None, os.environ.get("LD_LIBRARY_PATH", "").split(":")):
        if (Path(folder) / name).exists():
            return ctypes.CDLL(str(Path(folder) / name))
    return ctypes.CDLL(from_nix("lib", name, attribute))


def from_nix(folder, name, attribute):
    out = subprocess.run(
        ["nix", "build", "--no-link", "--print-out-paths", f"nixpkgs#{attribute}"],
        capture_output=True, text=True, check=True,
    ).stdout.split()
    for path in out:
        candidate = Path(path) / folder / name
        if candidate.exists():
            return str(candidate)
    raise RuntimeError(f"{name} not found (nixpkgs#{attribute})")


class Keyboard:
    """Presses keys on a display through XTEST, noting when each press was sent."""

    def __init__(self, display):
        self.x = library("libX11.so.6", "xorg.libX11")
        self.test = library("libXtst.so.6", "xorg.libXtst")
        self.x.XOpenDisplay.restype = ctypes.c_void_p
        self.x.XStringToKeysym.restype = ctypes.c_ulong
        self.x.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x.XKeysymToKeycode.restype = ctypes.c_ubyte
        self.display = ctypes.c_void_p(self.x.XOpenDisplay(display.encode()))
        if not self.display:
            raise RuntimeError(f"cannot open display {display}")
        self.sent = []

    def press(self, name, setup=False):
        code = self.x.XKeysymToKeycode(self.display, self.x.XStringToKeysym(name.encode()))
        if not code:
            raise RuntimeError(f"no key for {name}")
        # The marks' clock (bmux_perf_telemetry::trace::clock_ns) is the system's too.
        self.sent.append({"phase": "latency.key.sent", "t_ns": time.time_ns(), "setup": setup})
        for down in (1, 0):
            self.test.XTestFakeKeyEvent(self.display, code, down, ctypes.c_ulong(0))
            self.x.XSync(self.display, 0)


def png(width, height, color):
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress((b"\0" + bytes(color) * width) * height, 1)) + chunk(b"IEND", b""))


def kitty(image):
    """Escapes that show the PNG `image` in 20 by 10 cells at the top left."""
    data = base64.b64encode(image)
    pieces = [data[at:at + 4096] for at in range(0, len(data), 4096)]
    out = b"\x1b[H"
    for index, piece in enumerate(pieces):
        first = b"a=T,f=100,q=2,C=1,c=20,r=10," if index == 0 else b""
        out += b"\x1b_G" + first + b"m=%d;" % (index + 1 < len(pieces)) + piece + b"\x1b\\"
    return out


def write_shell(root, load, seconds):
    """The panes' program. The first pane draws the load, if any, once `root/go` exists. The
    one typed into echoes each key itself and keeps them in `root/typed`: the terminal
    driver's own echo can be read before the key's write returns, and then goes unmatched."""
    if load == "repaint":
        frames = b"".join(
            b"".join(b"\x1b[%d;1H\x1b[3%dm" % (row + 1, (row + frame) % 8) + bytes([33 + (row + frame) % 94]) * 200
                     for row in range(100))
            for frame in range(94))
        (root / "frames").write_bytes(b"\x1b[?7l" + frames)
    elif load == "picture":
        # Every one is new: one shown before may still be decoded, or on the GPU.
        for number in range(seconds):
            color = (number * 7 % 256, number // 256, 128)
            (root / f"picture-{number:04}").write_bytes(kitty(png(4096, 4096, color)))
    draw = {
        "flood": "exec yes 'the quick brown fox jumps over the lazy dog'",
        "repaint": f"while :; do cat '{root}/frames'; done",
        "picture": f"for each in '{root}'/picture-*; do cat \"$each\"; sleep 1; done; sleep 1000",
    }
    script = root / "shell"
    script.write_text("#!/bin/sh\n" + (
        f"if mkdir '{root}/load' 2>/dev/null; then\n"
        f"while [ ! -e '{root}/go' ]; do sleep 0.1; done\n{draw[load]}\nfi\n" if load in draw else ""
    ) + f"echo ready; stty -icanon -echo; exec tee '{root}/typed'\n")
    script.chmod(0o755)
    return script


def wait_for(what, done, seconds=20):
    deadline = time.monotonic() + seconds
    while not done():
        if time.monotonic() > deadline:
            raise RuntimeError(f"timed out: {what}")
        time.sleep(0.05)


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
    parser.add_argument("--load", choices=["none", "flood", "repaint", "picture"], default="none",
                        help="what a second pane draws meanwhile")
    parser.add_argument("--size", default="960x640", help="the window's size in pixels")
    parser.add_argument("--bterm-config", help="bterm configuration file, e.g. with [bterm.shaders]")
    parser.add_argument("--vulkan-driver", help="driver manifest (default: lavapipe's)")
    parser.add_argument("--running-display", type=int, help="a private X server to use, not Xvfb")
    parser.add_argument("--display", type=int, default=0, help="X display number (default: free one)")
    parser.add_argument("--output")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    args.bterm = args.bterm or latest_bterm()
    if not sys.platform.startswith("linux"):
        parser.error("Linux only")
    if args.keys < 1:
        parser.error("--keys: at least 1")
    if not re.fullmatch(r"[1-9]\d*x[1-9]\d*", args.size):
        parser.error("--size: WIDTHxHEIGHT")
    width, height = args.size.split("x")
    xdotool = tool("xdotool", "xdotool")
    display = args.running_display if args.running_display is not None else args.display or next(n for n in range(140, 400) if not Path(f"/tmp/.X11-unix/X{n}").exists())
    root = Path(tempfile.mkdtemp(prefix="bterm-keys-", dir="/tmp"))
    root.chmod(0o700)
    for name in ["home", "config", "data", "state", "cache", "managed", "xdg"]:
        (root / name).mkdir(mode=0o700)
    # A session at once, not the start screen.
    (root / "managed" / "state").mkdir(mode=0o700)
    (root / "managed" / "state" / "start.json").write_text('{"on_launch": "continue"}')
    overlay = root / "bmux-overlay.toml"
    shell = write_shell(root, args.load, int(args.keys * args.interval * 1.5) + 20)
    overlay.write_text(
        "[general]\n"
        f'default_shell = "{shell}"\n'
        "[behavior]\n"
        "restore_last_layout = false\n"
        "pane_shell_integration = false\n"
        "[keybindings.global]\n"
        '"1" = "split_focused_vertical"\n'
    )
    icd = args.vulkan_driver or lavapipe_icd()
    env = {key: value for key, value in os.environ.items() if key in ("PATH", "LD_LIBRARY_PATH", "LANG", "LC_ALL")}
    env.update({
        "DISPLAY": f":{display}",
        "WINIT_UNIX_BACKEND": "x11",
        "XDG_RUNTIME_DIR": str(root / "xdg"),
        "VK_ICD_FILENAMES": icd,
        "VK_DRIVER_FILES": icd,
        # Nor may looking for adapters load another driver: no OpenGL, no implicit layers.
        "WGPU_BACKEND": "vulkan",
        "__EGL_VENDOR_LIBRARY_FILENAMES": "/dev/null",
        "VK_IMPLICIT_LAYER_PATH": str(root / "xdg"),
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
    server = None if args.running_display is not None else subprocess.Popen(
        [tool("Xvfb", "xorg.xorgserver"), f":{display}", "-screen", "0", f"{args.size}x24", "-nolisten", "tcp",
         "-extension", "GLX"],
        # Its OpenGL library loads every vendor's driver, whether GLX is on or not.
        env={"PATH": env["PATH"], "__GLX_VENDOR_LIBRARY_NAME": "mesa", "__EGL_VENDOR_LIBRARY_FILENAMES": "/dev/null"},
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(root / "xvfb.log", "wb"),
        start_new_session=True,
    )
    bterm = None
    failure = None
    result = {}
    try:
        deadline = time.monotonic() + 20
        while not Path(f"/tmp/.X11-unix/X{display}").exists():
            if (server and server.poll() is not None) or time.monotonic() > deadline:
                raise RuntimeError(f"no X server; see {root / 'xvfb.log'}")
            time.sleep(0.1)
        bterm = subprocess.Popen(
            [args.bterm, "--managed-root", str(root / "managed"), "--no-bmux-config", "--bmux-config", str(overlay),
             *(["--config", str(Path(args.bterm_config).resolve())] if args.bterm_config else [])],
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
        subprocess.run([xdotool, "windowmove", window, "0", "0"], env=xenv, check=True, timeout=10)
        subprocess.run([xdotool, "windowsize", window, width, height], env=xenv, check=True, timeout=10)
        time.sleep(2.0)
        shown = subprocess.run(
            [xdotool, "getwindowgeometry", "--shell", window], env=xenv, capture_output=True, text=True, check=True,
        ).stdout
        if f"WIDTH={width}\nHEIGHT={height}\n" not in shown:
            raise RuntimeError(f"the window is not {args.size}: {shown.split()}")
        subprocess.run([xdotool, "windowfocus", "--sync", window], env=xenv, check=False, timeout=10)
        keyboard = Keyboard(f":{display}")
        typed = root / "typed"
        # Let the window take the focus.
        time.sleep(1.0)
        if args.load != "none":
            keyboard.press("1", setup=True)
            wait_for("the second pane", typed.exists)
            time.sleep(1.0)
            (root / "go").touch()
        wait_for("the pane's program", typed.exists)
        time.sleep(2.0)
        # Uneven, so that keys fall anywhere in the load's own rhythm; the same every run.
        pause = random.Random(1)
        letters = "".join(chr(ord("a") + index % 26) for index in range(args.keys))
        for key in letters:
            keyboard.press(key)
            time.sleep(args.interval * pause.uniform(0.75, 1.25))
        keyboard.press("Return", setup=True)
        wait_for("the keys at the program", lambda: typed.read_text().endswith("\n"), 60)
        if typed.read_text() != letters + "\n":
            raise RuntimeError(f"the program got {typed.read_text()!r}, not {letters!r}")
        time.sleep(1.0)
        sent = root / "sent.json"
        sent.write_text(json.dumps(keyboard.sent))
        runtimes = companion_runtime_dirs(owned_processes(root, [bterm.pid]))
        companion_logs = [path / "companion-startup.log" for path in runtimes]
        if not companion_logs:
            raise RuntimeError("the companion's runtime directory (its marks) was not found")
        inputs = [str(sent), str(root / "bterm.stderr"), *map(str, companion_logs)]
        report = root / "keys.json"
        command = [args.perf_tools, "report-key-latency", "--scenario", f"bterm-x11-{args.load}", "--out-json", str(report)]
        for path in inputs:
            command += ["--input", path]
        printed = subprocess.run(command, capture_output=True, text=True, check=True).stdout
        print(printed, end="")
        result = json.loads(report.read_text())
        result.pop("events", None)
        result["inputs"] = [Path(path).name for path in inputs]
        result["keys_typed"] = args.keys
        # How often the window drew meanwhile: a short wait says little if that was seldom.
        span = [mark["t_ns"] for mark in keyboard.sent if not mark["setup"]]
        times = [int(at) for at in re.findall(r'"latency\.bterm\.presented".*?"t_ns":(\d+)', (root / "bterm.stderr").read_text())]
        shown = sum(span[0] <= at <= span[-1] for at in times)
        result["frames_per_s"] = round(shown / max(1, span[-1] - span[0]) * 1e9, 1)
        result["load"] = args.load
        result["size"] = args.size
        drawing = re.findall(r'^bterm: drawing with gpu="([^"]*)"', (root / "bterm.stderr").read_text(), re.M)
        result["gpu"] = drawing[-1] if drawing else None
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
        if server:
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
