#!/usr/bin/env python3
"""Smoke test of a staged Bterm bundle: open its window, type into it, resize it, close it.

    scripts/smoke-bterm.py --bundle dist/Bterm --out smoke-bterm

Runs bterm as a user would (no arguments) with private home, configuration, data and state
directories, on Linux (its own Xvfb, software Vulkan), Windows or macOS (the login desktop),
and drives it only through the operating system: XTEST, SendInput or System Events for keys,
the window system for screenshots, resizing and the close button. It checks that

1. the window opens and draws, and what it draws changes when a command is typed;
2. bterm started its bmux server, and that server a shell;
3. a typed command ran in that shell: its computed result is in a file and in the pane's
   text as a second client of the server (`bmux attach`) sees it;
4. a smaller window gives the shell fewer columns and rows;
5. the close button ends bterm with status 0, nothing panicked, and after
   `bmux server stop` no process is left.

Screenshots, logs and results.json go to --out. Exits 1 if a check fails; one that cannot be
made is reported as "NOT CHECKED: why", never as passed. It stops only processes it started.
Linux needs Xvfb, xdotool and Mesa's lavapipe. Do not run it on a desktop you are using
(Windows, macOS): it types into the focused window.
"""
import argparse
from array import array
import ctypes
import json
import operator
import os
from pathlib import Path
import secrets
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import traceback
import zlib

WINDOWS = sys.platform == "win32"
MACOS = sys.platform == "darwin"
SHELLS = {"bash", "zsh", "sh", "dash", "fish", "pwsh", "powershell", "cmd"}
# More pixels than a blinking cursor cell covers, fewer than a typed command.
CHANGED_PIXELS = 600


class Failed(Exception):
    """A check that did not hold."""


class NotChecked(Exception):
    """A check that cannot be made here, and why."""


def wait(what, probe, timeout, interval=0.1):
    """The first true value of `probe`, or Failed after `timeout` seconds."""
    deadline = time.monotonic() + timeout
    while True:
        value = probe()
        if value:
            return value
        if time.monotonic() > deadline:
            raise Failed(f"{what}: not within {timeout} s")
        time.sleep(interval)


def output_of(command, timeout=30, **options):
    """Standard output of a command that must succeed."""
    try:
        done = subprocess.run(
            command, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, **options
        )
    except subprocess.TimeoutExpired as error:
        said = b" ".join(filter(None, [error.stdout, error.stderr])).decode(errors="replace")
        raise Failed(f"{command[0]} did not finish in {timeout} s: {said[-2000:]}") from error
    text = done.stdout.decode(errors="replace")
    if done.returncode:
        said = (text + done.stderr.decode(errors="replace")).strip()
        raise Failed(f"{command[0]} exited with {done.returncode}: {said[-2000:]}")
    return text


class Image:
    """A screenshot: rows of 32-bit BGRX pixels, top first."""

    def __init__(self, width, height, bgrx):
        self.width, self.height = width, height
        self.pixels = array("I", bytes(bgrx))

    def crop(self, left, top, width, height):
        left, top = max(left, 0), max(top, 0)
        width, height = min(width, self.width - left), min(height, self.height - top)
        rows = (
            self.pixels[start : start + width]
            for start in range(top * self.width + left, (top + height) * self.width, self.width)
        )
        return Image(width, height, b"".join(row.tobytes() for row in rows))

    def colours(self):
        return len(set(self.pixels))

    def changed(self, other):
        if (self.width, self.height) != (other.width, other.height):
            return self.width * self.height
        return sum(map(operator.ne, self.pixels, other.pixels))

    def save(self, path):
        data = self.pixels.tobytes()
        rgb = bytearray(self.width * self.height * 3)
        rgb[0::3], rgb[1::3], rgb[2::3] = data[2::4], data[1::4], data[0::4]
        stride = self.width * 3
        rows = b"".join(b"\0" + rgb[y * stride : (y + 1) * stride] for y in range(self.height))
        chunks = b""
        header = struct.pack(">IIBBBBB", self.width, self.height, 8, 2, 0, 0, 0)
        for kind, body in ((b"IHDR", header), (b"IDAT", zlib.compress(rows, 6)), (b"IEND", b"")):
            chunks += struct.pack(">I", len(body)) + kind + body
            chunks += struct.pack(">I", zlib.crc32(kind + body))
        path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunks)


def bmp_image(data):
    """An uncompressed 24- or 32-bit BMP (what macOS's sips writes)."""
    offset, _, width, height = struct.unpack_from("<IIii", data, 10)
    depth = struct.unpack_from("<H", data, 28)[0] // 8
    if depth not in (3, 4):
        raise RuntimeError(f"unexpected BMP depth {depth * 8}")
    stride = (width * depth + 3) & ~3
    order = range(abs(height)) if height < 0 else range(height - 1, -1, -1)
    rows = b"".join(data[offset + y * stride :][: width * depth] for y in order)
    bgrx = bytearray(width * abs(height) * 4)
    for channel in range(3):
        bgrx[channel::4] = rows[channel::depth]
    return Image(width, abs(height), bgrx)


class LinuxDesktop:
    """A private Xvfb, driven with xdotool (XTEST) and read through its frame buffer file."""

    def __init__(self, root, out):
        self.log = open(out / "xvfb.log", "wb")
        self.frames = root / "frames"
        self.frames.mkdir()
        read_end, write_end = os.pipe()
        self.server = subprocess.Popen(
            ["Xvfb", "-displayfd", str(write_end), "-screen", "0", "1400x900x24",
             "-nolisten", "tcp", "-noreset", "-fbdir", str(self.frames)],
            pass_fds=[write_end], stdin=subprocess.DEVNULL, stdout=self.log, stderr=self.log,
        )
        os.close(write_end)
        with os.fdopen(read_end) as display:
            number = display.readline().strip()  # ends when Xvfb exits, too
        if not number:
            raise RuntimeError("Xvfb did not start; see xvfb.log")
        self.display = f":{number}"
        icds = sorted(Path("/usr/share/vulkan/icd.d").glob("lvp_icd*.json"))
        if not icds:
            raise RuntimeError("no lavapipe (mesa-vulkan-drivers) installed")
        self.environment = {
            "DISPLAY": self.display,
            "WINIT_UNIX_BACKEND": "x11",
            "VK_DRIVER_FILES": str(icds[0]),
            "VK_ICD_FILENAMES": str(icds[0]),
            "__EGL_VENDOR_LIBRARY_FILENAMES": "/dev/null",
        }
        self.window = None

    def xdotool(self, *arguments):
        environment = {**os.environ, "DISPLAY": self.display}
        return output_of(["xdotool", *map(str, arguments)], env=environment)

    def find_window(self, pid):
        try:
            found = self.xdotool("search", "--onlyvisible", "--pid", pid).split()
        except Failed:  # xdotool's way to say that there is none
            return False
        self.window = found[-1] if found else None
        return bool(found)

    def focus(self):
        self.xdotool("windowfocus", "--sync", self.window)

    def rectangle(self):
        lines = self.xdotool("getwindowgeometry", "--shell", self.window).split()
        values = dict(line.split("=", 1) for line in lines)
        return tuple(int(values[key]) for key in ("X", "Y", "WIDTH", "HEIGHT"))

    def capture(self):
        data = (self.frames / "Xvfb_screen0").read_bytes()
        header = struct.unpack_from(">25I", data)
        width, height, bits, stride, colours = (header[i] for i in (4, 5, 11, 12, 19))
        if bits != 32 or stride != width * 4:
            raise RuntimeError(f"unexpected Xvfb frame buffer: {bits} bits, stride {stride}")
        pixels = data[header[0] + colours * 12 :][: stride * height]
        return Image(width, height, pixels).crop(*self.rectangle())

    def type_line(self, text):
        self.xdotool("type", "--delay", "15", text)
        self.xdotool("key", "Return")

    def resize(self, width, height):
        self.xdotool("windowsize", self.window, width, height)

    def close_window(self):
        """WM_DELETE_WINDOW, which a window manager sends for its close button."""
        x11 = ctypes.CDLL("libX11.so.6")
        x11.XOpenDisplay.restype = ctypes.c_void_p
        x11.XInternAtom.restype = ctypes.c_ulong
        x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
        x11.XSendEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long, ctypes.c_void_p
        ]
        x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        display = x11.XOpenDisplay(self.display.encode())
        protocols = x11.XInternAtom(display, b"WM_PROTOCOLS", 0)
        delete = x11.XInternAtom(display, b"WM_DELETE_WINDOW", 0)
        # XClientMessageEvent (type 33, format 32) inside the 24-long XEvent union.
        event = struct.pack("@iLiPLLi5l", 33, 0, 1, 0, int(self.window), protocols, 32, delete, 0, 0, 0, 0)
        x11.XSendEvent(display, int(self.window), 0, 0, event.ljust(24 * 8, b"\0"))
        x11.XCloseDisplay(display)  # flushes

    def finish(self):
        self.server.terminate()
        self.server.wait(20)
        self.log.close()


class MacDesktop:
    """The login desktop, through System Events (keys, window) and screencapture."""

    environment = {}

    def __init__(self, root, _out):
        self.root = root
        self.pid = None

    def script(self, *lines):
        try:
            return output_of(["osascript", *(part for line in lines for part in ("-e", line))])
        except Failed as error:
            if any(code in str(error) for code in ("-1743", "-25211", "1002", "not allowed")):
                raise NotChecked(f"macOS refused System Events: {error}") from error
            raise

    def process(self, action):
        return self.script(
            'tell application "System Events" to tell '
            f"(first process whose unix id is {self.pid}) to {action}"
        ).strip()

    def find_window(self, pid):
        self.pid = pid
        try:
            return int(self.process("count windows")) > 0
        except Failed:  # not registered with the window server yet
            return False

    def focus(self):
        self.process("set frontmost to true")
        wait("bterm in front", lambda: self.process("get frontmost") == "true", 20)

    def rectangle(self):
        position = self.process("get {position, size} of window 1")
        return tuple(int(value) for value in position.split(","))

    def capture(self):
        picture, bitmap = self.root / "screen.png", self.root / "screen.bmp"
        try:
            output_of(["screencapture", "-x", str(picture)])
        except Failed as error:
            raise NotChecked(f"macOS refused a screenshot: {error}") from error
        output_of(["sips", "-s", "format", "bmp", str(picture), "--out", str(bitmap)])
        screen = bmp_image(bitmap.read_bytes())
        points = self.script(
            'tell application "Finder" to get bounds of window of desktop'
        ).split(",")
        scale = screen.width / int(points[2])
        x, y, width, height = self.rectangle()
        titlebar = 32  # the system's, not what bterm draws
        return screen.crop(
            *(round(value * scale) for value in (x, y + titlebar, width, height - titlebar))
        )

    def type_line(self, text):
        quoted = text.replace("\\", "\\\\").replace('"', '\\"')
        self.script(
            'tell application "System Events"', f'keystroke "{quoted}"', "key code 36", "end tell"
        )

    def resize(self, width, height):
        self.process(f"set size of window 1 to {{{width}, {height}}}")

    def close_window(self):
        self.process("click (first button of window 1 whose subrole is \"AXCloseButton\")")

    def finish(self):
        pass


class WindowsDesktop:
    """The login desktop, through user32 (SendInput, window messages) and GDI."""

    environment = {}

    def __init__(self, _root, _out):
        from ctypes import wintypes

        self.types = wintypes
        self.user = ctypes.WinDLL("user32", use_last_error=True)
        self.gdi = ctypes.WinDLL("gdi32", use_last_error=True)
        handle = ctypes.c_void_p
        for library, name, result, arguments in (
            (self.user, "GetDC", handle, [handle]),
            (self.user, "ReleaseDC", ctypes.c_int, [handle, handle]),
            (self.user, "GetForegroundWindow", handle, []),
            (self.user, "SetForegroundWindow", ctypes.c_int, [handle]),
            (self.user, "IsWindowVisible", ctypes.c_int, [handle]),
            (self.user, "GetWindowThreadProcessId", ctypes.c_uint, [handle, handle]),
            (self.user, "GetWindowRect", ctypes.c_int, [handle, handle]),
            (self.user, "GetClientRect", ctypes.c_int, [handle, handle]),
            (self.user, "ClientToScreen", ctypes.c_int, [handle, handle]),
            (self.user, "SetWindowPos", ctypes.c_int, [handle, handle] + [ctypes.c_int] * 4 + [ctypes.c_uint]),
            (self.user, "PostMessageW", ctypes.c_int, [handle, ctypes.c_uint, ctypes.c_size_t, ctypes.c_ssize_t]),
            (self.user, "VkKeyScanW", ctypes.c_short, [ctypes.c_wchar]),
            (self.user, "MapVirtualKeyW", ctypes.c_uint, [ctypes.c_uint, ctypes.c_uint]),
            (self.user, "SendInput", ctypes.c_uint, [ctypes.c_uint, handle, ctypes.c_int]),
            (self.gdi, "CreateCompatibleDC", handle, [handle]),
            (self.gdi, "CreateCompatibleBitmap", handle, [handle, ctypes.c_int, ctypes.c_int]),
            (self.gdi, "SelectObject", handle, [handle, handle]),
            (self.gdi, "BitBlt", ctypes.c_int, [handle] + [ctypes.c_int] * 4 + [handle, ctypes.c_int, ctypes.c_int, ctypes.c_uint]),
            (self.gdi, "GetDIBits", ctypes.c_int, [handle, handle, ctypes.c_uint, ctypes.c_uint, handle, handle, ctypes.c_uint]),
            (self.gdi, "DeleteObject", ctypes.c_int, [handle]),
            (self.gdi, "DeleteDC", ctypes.c_int, [handle]),
        ):
            function = getattr(library, name)
            function.restype, function.argtypes = result, arguments
        self.user.SetProcessDPIAware()
        self.window = None

    def find_window(self, pid):
        found = []

        @ctypes.WINFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
        def visit(window, _):
            owner = self.types.DWORD()
            self.user.GetWindowThreadProcessId(window, ctypes.byref(owner))
            if owner.value == pid and self.user.IsWindowVisible(window):
                area = self.types.RECT()
                self.user.GetClientRect(window, ctypes.byref(area))
                if area.right > 100 and area.bottom > 100:
                    found.append(window)
            return 1

        self.user.EnumWindows(visit, None)
        self.window = found[0] if found else None
        return bool(found)

    def send(self, inputs):
        """`inputs`: INPUT structures as (type, body)."""
        packed = b"".join(
            struct.pack("<I4x", kind) + body.ljust(32, b"\0") for kind, body in inputs
        )
        if self.user.SendInput(len(inputs), packed, 40) != len(inputs):
            raise NotChecked(f"SendInput was refused (error {ctypes.get_last_error()})")

    def key(self, virtual, up=False):
        scan = self.user.MapVirtualKeyW(virtual, 0)
        return 1, struct.pack("<HHIIQ", virtual, scan, 2 if up else 0, 0, 0)

    def focus(self):
        # A process that sent the last input may set the foreground window.
        self.send([self.key(0x12), self.key(0x12, up=True)])
        self.user.SetForegroundWindow(self.window)
        wait("bterm in front", lambda: self.user.GetForegroundWindow() == self.window, 20)

    def rectangle(self):
        area = self.types.RECT()
        self.user.GetWindowRect(self.window, ctypes.byref(area))
        return area.left, area.top, area.right - area.left, area.bottom - area.top

    def capture(self):
        area, origin = self.types.RECT(), self.types.POINT(0, 0)
        self.user.GetClientRect(self.window, ctypes.byref(area))
        self.user.ClientToScreen(self.window, ctypes.byref(origin))
        width, height = area.right, area.bottom
        screen = self.user.GetDC(None)
        memory = self.gdi.CreateCompatibleDC(screen)
        bitmap = self.gdi.CreateCompatibleBitmap(screen, width, height)
        previous = self.gdi.SelectObject(memory, bitmap)
        copied = self.gdi.BitBlt(memory, 0, 0, width, height, screen, origin.x, origin.y, 0x40CC0020)
        self.gdi.SelectObject(memory, previous)
        header = struct.pack("<IiiHHIIiiII", 40, width, -height, 1, 32, 0, 0, 0, 0, 0, 0)
        header = ctypes.create_string_buffer(header, 64)
        pixels = ctypes.create_string_buffer(width * height * 4)
        rows = self.gdi.GetDIBits(memory, bitmap, 0, height, pixels, header, 0)
        self.gdi.DeleteObject(bitmap)
        self.gdi.DeleteDC(memory)
        self.user.ReleaseDC(None, screen)
        if not copied or rows != height:
            raise NotChecked(f"Windows refused a screenshot (error {ctypes.get_last_error()})")
        return Image(width, height, pixels.raw)

    def type_line(self, text):
        for character in text + "\r":
            mapped = self.user.VkKeyScanW(character)
            if mapped == -1:
                raise RuntimeError(f"this keyboard layout has no {character!r}")
            held = [0x10] if mapped & 0x100 else []
            self.send(
                [self.key(code) for code in held]
                + [self.key(mapped & 0xFF), self.key(mapped & 0xFF, up=True)]
                + [self.key(code, up=True) for code in held]
            )

    def resize(self, width, height):
        self.user.SetWindowPos(self.window, None, 0, 0, width, height, 0x0016)  # no move, z-order, focus

    def close_window(self):
        self.user.PostMessageW(self.window, 0x0112, 0xF060, 0)  # WM_SYSCOMMAND, SC_CLOSE

    def finish(self):
        pass


def processes():
    """Every process: pid -> (parent, name without .exe, command line with executable path)."""
    found = {}
    if WINDOWS:
        listed = json.loads(output_of(
            ["powershell", "-NoProfile", "-Command",
             "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,"
             "ExecutablePath,CommandLine | ConvertTo-Json -Compress"], timeout=60))
        for entry in listed:
            name = entry["Name"].lower().removesuffix(".exe")
            command = f"{entry['ExecutablePath'] or ''} {entry['CommandLine'] or ''}"
            found[entry["ProcessId"]] = (entry["ParentProcessId"], name, command)
        return found
    for line in output_of(["ps", "-axww", "-o", "pid=,ppid=,stat=,command="]).splitlines():
        pid, parent, state, *command = line.split(None, 3)
        if command and not state.startswith("Z"):
            name = command[0].split()[0].rsplit("/", 1)[-1].lstrip("-")
            found[int(pid)] = (int(parent), name, command[0])
    return found


def text_of(path):
    """A file a shell wrote: Windows PowerShell redirects as UTF-16."""
    try:
        data = path.read_bytes()
    except OSError:
        return ""
    return data.decode("utf-16" if data[:2] == b"\xff\xfe" else "utf-8", errors="replace").strip()


class Smoke:
    def __init__(self, bundle, out):
        programs = bundle / "Contents" / "MacOS" if MACOS else bundle
        suffix = ".exe" if WINDOWS else ""
        self.bterm, self.bmux = programs / f"bterm{suffix}", programs / f"bmux{suffix}"
        self.out = out
        # Short, since it is typed; and real, since macOS's /tmp is a link.
        self.root = Path(tempfile.mkdtemp(prefix="bsm", dir=None if WINDOWS else "/tmp")).resolve()
        self.results = []
        self.owned = {}
        self.window_process = None
        self.server_environment = None
        self.desktop = None
        self.shell = None
        self.before = None
        self.environment = self.private_environment()

    def private_environment(self):
        """The runner's environment without its own and bmux's variables, and with a private home."""
        environment = {
            key: value for key, value in os.environ.items()
            if not key.upper().startswith(("BMUX", "BTERM", "GITHUB_", "ACTIONS_", "RUNNER_", "XDG_"))
        }
        names = {"home": ["HOME", "USERPROFILE"], "tmp": ["TMPDIR", "TEMP", "TMP"]}
        if WINDOWS:
            names |= {"roaming": ["APPDATA"], "local": ["LOCALAPPDATA"]}
        elif not MACOS:
            names |= {"run": ["XDG_RUNTIME_DIR"]}
        for name, variables in names.items():
            directory = self.root / name
            directory.mkdir(mode=0o700)
            environment |= dict.fromkeys(variables, str(directory))
        if not WINDOWS:
            import pwd

            # The user's login shell; without a .zshrc, zsh asks its new-user questions first.
            environment["SHELL"] = pwd.getpwuid(os.getuid()).pw_shell
            (self.root / "home" / ".zshrc").touch()
        return environment

    def check(self, name, action):
        """Run one check. Returns whether it passed."""
        started = time.monotonic()
        try:
            status, detail = "passed", action() or ""
        except NotChecked as error:
            status, detail = "NOT CHECKED", str(error)
        except Failed as error:
            status, detail = "FAILED", str(error)
        except Exception as error:  # noqa: BLE001 - a broken check has not passed
            traceback.print_exc()
            status, detail = "FAILED", f"{type(error).__name__}: {error}"
        seconds = round(time.monotonic() - started, 1)
        self.results.append({"check": name, "status": status, "detail": detail, "seconds": seconds})
        print(f"[{seconds:5.1f} s] {status}: {name}{': ' if detail else ''}{detail}", flush=True)
        if status != "passed" and self.desktop:
            try:
                self.desktop.capture().save(self.out / f"problem-{len(self.results)}.png")
            except Exception as error:  # noqa: BLE001 - best effort, there may be no window
                print(f"          no screenshot: {error}", flush=True)
        return status == "passed"

    def own_processes(self):
        """bterm, whatever runs from the bundle or the private root, and their descendants."""
        listed = processes()
        ours, ancestor = set(), os.getpid()
        while ancestor in listed and ancestor not in ours:
            ours.add(ancestor)
            ancestor = listed[ancestor][0]
        marks = [str(self.root).lower(), str(self.bterm.parent).lower()]
        owned = {
            pid for pid, (_, _, command) in listed.items()
            if pid not in ours and any(mark in command.lower() for mark in marks)
        }
        if self.window_process and self.window_process.pid in listed:
            owned.add(self.window_process.pid)
        # A process we knew that outlived its parent; its pid with the same name is not a new one.
        owned |= {pid for pid, name in self.owned.items() if pid in listed and listed[pid][1] == name}
        while True:
            children = {pid for pid, (parent, _, _) in listed.items() if parent in owned} - owned - ours
            if not children:
                break
            owned |= children
        self.owned |= {pid: listed[pid][1] for pid in owned}
        return {pid: listed[pid] for pid in owned}

    def alive(self):
        status = self.window_process.poll()
        if status is not None:
            said = (self.out / "bterm.log").read_text(errors="replace").strip()
            raise Failed(f"bterm exited with status {status}: {said[-1500:]}")
        return True

    def launch(self, *arguments):
        log = open(self.out / "bterm.log", "ab")
        self.window_process = subprocess.Popen(
            [str(self.bterm), *arguments], cwd=self.root / "home",
            env=self.environment | self.desktop.environment,
            stdin=subprocess.DEVNULL, stdout=log, stderr=log,
        )
        log.close()
        wait("a window", lambda: self.alive() and self.desktop.find_window(self.window_process.pid), 90)
        self.desktop.focus()
        width, height = self.desktop.rectangle()[2:]
        return f"{width}x{height}"

    def launch_with_own_server(self):
        """The window without bterm's own way to start a server, to test the rest of it."""
        root = self.root / "own"
        self.server_environment = self.server_paths(
            {f"{name}_dir": str(root / name) for name in ("config", "runtime", "data", "state")}
        )
        for name in ("config", "runtime", "data", "state"):
            (root / name).mkdir(parents=True)
        log = open(self.out / "own-server.log", "wb")
        server = subprocess.Popen(
            [str(self.bmux), "server", "start"], cwd=self.root / "home", env=self.server_environment,
            stdin=subprocess.DEVNULL, stdout=log, stderr=log,
        )
        log.close()
        self.owned[server.pid] = "bmux"

        def answers():
            if server.poll() is not None:
                raise Failed(f"bmux server start exited with {server.returncode}; see own-server.log")
            try:
                return self.bmux_command("server", "status")
            except Failed:
                return None

        wait("the server's answer", answers, 60)
        return self.launch("--runtime-root", str(root))

    def server_paths(self, execution):
        return self.environment | {
            f"BMUX_{name}_DIR": execution[f"{name.lower()}_dir"]
            for name in ("CONFIG", "RUNTIME", "DATA", "STATE")
        }

    def bmux_command(self, *arguments, timeout=60, **variables):
        return output_of(
            [str(self.bmux), *arguments], timeout=timeout, cwd=self.root / "home",
            env=self.server_environment | variables,
        )

    def draws(self):
        def drawn():
            self.alive()
            image = self.desktop.capture()
            return image if image.colours() > 8 else None

        self.before = wait("more than 8 colours in the window", drawn, 60)
        return f"{self.before.colours()} colours"

    def server_and_shell(self):
        def shell():
            self.alive()
            owned = self.own_processes()
            servers = {pid for pid, (_, name, _) in owned.items() if name.startswith("bmux")}
            shells = [
                (pid, name) for pid, (parent, name, _) in owned.items()
                if name in SHELLS and parent in servers
            ]
            return (servers, shells[0]) if shells else None

        servers, (pid, self.shell) = wait("a shell under a bmux server", shell, 60, interval=0.5)
        if self.server_environment is None:
            explained = output_of(
                [str(self.bterm), "config", "explain"], cwd=self.root / "home", env=self.environment
            )
            self.server_environment = self.server_paths(json.loads(explained)["execution"])
        sessions = self.bmux_command("list-sessions", "--json")
        return f"{self.shell} ({pid}) under bmux {sorted(servers)}; sessions {' '.join(sessions.split())[:300]}"

    def settled(self):
        """The window's picture once two in a row differ by no more than a blinking cursor."""
        last = [self.desktop.capture()]

        def same():
            self.alive()
            image = self.desktop.capture()
            still = image.changed(last[0]) < CHANGED_PIXELS
            last[0] = image
            return still

        wait("a still picture", same, 30, interval=0.3)
        return last[0]

    def typing(self):
        self.before = self.settled()
        self.before.save(self.out / "1-opened.png")
        token, first, second = secrets.token_hex(4), secrets.randbelow(900) + 100, secrets.randbelow(900) + 100
        expected = f"{token}-{first * second}"
        written = self.root / "a"
        if self.shell == "cmd":
            line = f"set /a x={first}*{second} >nul & call echo {token}-%^x% >{written} & type {written}"
        else:  # the same in PowerShell and in Unix shells
            line = f"echo {token}-$(({first}*{second})) | tee {written}"
        self.desktop.type_line(line)
        try:
            wait("the typed command's file", lambda: self.alive() and text_of(written) == expected, 30)
        except Failed as error:
            raise Failed(f"{error}; it holds {text_of(written)!r}, expected {expected!r}") from error
        self.expected = expected
        return f"{line} -> {expected}"

    def drawing_changes(self):
        def changed():
            self.alive()
            count = self.desktop.capture().changed(self.before)
            return count if count >= CHANGED_PIXELS else None

        wait("a changed picture", changed, 20)
        after = self.settled()
        after.save(self.out / "2-typed.png")
        return f"{after.changed(self.before)} pixels changed, {after.colours()} colours"

    def shell_size(self, name, differs_from=None):
        """The size the shell sees, asked by typing until it differs from `differs_from`."""
        size = "stty size" if not WINDOWS else "echo \"$([console]::WindowHeight) $([console]::WindowWidth)\""
        if self.shell == "cmd":
            size = "mode con"
        path = self.root / name

        def ask():
            path.unlink(missing_ok=True)
            self.desktop.type_line(f"{size} > {path}")
            wait("the shell's size", lambda: self.alive() and len(numbers(text_of(path))) >= 2, 20)
            answer = numbers(text_of(path))[:2]
            return answer if answer != differs_from else None

        def numbers(text):
            return [int(word) for word in text.split() if word.isdigit()]

        return wait(f"a size other than {differs_from}", ask, 30, interval=0.5)

    def resizing(self):
        before = self.shell_size("b")
        x, y, width, height = self.desktop.rectangle()
        smaller = (width * 2 // 3, height * 2 // 3)
        self.desktop.resize(*smaller)

        def resized():
            got = self.desktop.rectangle()[2:]
            return all(abs(have - want) <= 40 for have, want in zip(got, smaller))

        wait("a smaller window", resized, 20)
        self.settled()
        after = self.shell_size("c", differs_from=before)
        self.settled().save(self.out / "3-resized.png")
        if not (after[0] < before[0] and after[1] < before[1]):
            raise Failed(f"window {width}x{height} -> {smaller}, but the shell's size {before} -> {after}")
        return f"window {width}x{height} -> {smaller[0]}x{smaller[1]}, shell rows and columns {before} -> {after}"

    def server_text(self):
        """The pane's text from the server: a second client (`bmux attach`) in a driven terminal."""
        drive = {"BMUX_DRIVE_HOME": str(self.root / "d")}
        started = [f"--env={key}={value}" for key, value in self.server_environment.items() if key.startswith("BMUX_")]
        plain = {key: value for key, value in self.server_environment.items() if not key.startswith("BMUX_")}

        def run(*arguments):
            return output_of([str(self.bmux), "drive", *arguments], timeout=60, env=plain | drive, cwd=self.root / "home")

        try:
            run("start", "--name", "reader", "--size", "120x40", *started, "--", str(self.bmux), "attach")
            seen = run("wait", "--text", self.expected, "--timeout", "30")
        finally:
            try:
                stopped = run("stop")
            except Failed as error:
                stopped = str(error)
            (self.out / "server-side-pane.txt").write_text(stopped, encoding="utf-8")
        (self.out / "server-side-pane.txt").write_text(seen, encoding="utf-8")
        return "the result is in the pane's text; see server-side-pane.txt"

    def closing(self):
        self.own_processes()
        self.desktop.close_window()
        try:
            status = self.window_process.wait(30)
        except subprocess.TimeoutExpired:
            raise Failed("bterm still runs 30 s after its window was closed") from None
        if status:
            self.alive()
        return "status 0"

    def stopping(self):
        if self.server_environment is None:
            raise Failed("the server's directories are unknown (`bterm config explain` failed)")
        self.bmux_command("server", "stop")
        left = {}

        def gone():
            left.clear()
            left.update(self.own_processes())
            return not left

        try:
            wait("no process left", gone, 30, interval=0.5)
        except Failed:
            listed = "; ".join(f"{pid} {command}" for pid, (_, _, command) in left.items())
            raise Failed(f"left behind 30 s after `bmux server stop`: {listed}") from None
        return f"{len(self.owned)} processes seen, none left"

    def collect_logs(self):
        """Copy the logs beside the screenshots, and fail on a panic in any of them."""
        places = [self.root]
        if self.server_environment:
            places.append(Path(self.server_environment["BMUX_RUNTIME_DIR"]))
        for place in places:
            for path in place.rglob("*.log*") if place.is_dir() else ():
                if path.is_file():
                    name = "-".join(path.relative_to(place).parts)
                    shutil.copyfile(path, self.out / name)
        logs = sorted(path for path in self.out.glob("*.log*") if path.is_file())
        found = [
            f"{path.name}: {line}" for path in logs
            for line in path.read_text(errors="replace").splitlines() if "panicked at" in line
        ]
        if found:
            raise Failed("; ".join(found[:5]))
        return f"{len(logs)} logs"

    def run(self):
        desktop = LinuxDesktop if sys.platform.startswith("linux") else MacDesktop if MACOS else WindowsDesktop
        self.desktop = desktop(self.root, self.out)
        try:
            opened = self.check("bterm opens its window", self.launch)
            if not opened and self.window_process and self.window_process.poll() is not None:
                opened = self.check(
                    "bterm --runtime-root opens its window on a server this test started",
                    self.launch_with_own_server,
                )
            if opened:
                self.check("the window draws", self.draws)
                if self.check("a bmux server runs a shell in a pane", self.server_and_shell):
                    if self.check("a typed command runs", self.typing):
                        self.check("typing changes the picture", self.drawing_changes)
                        self.check("resizing the window resizes the shell", self.resizing)
                        self.check("the server has the command's output", self.server_text)
                self.check("closing the window ends bterm with status 0", self.closing)
                self.check("nothing outlives `bmux server stop`", self.stopping)
            self.check("no log has a panic", self.collect_logs)
        finally:
            self.clean_up()
        return self.report()

    def clean_up(self):
        for pid, (_, name, _) in self.own_processes().items():
            print(f"          stopping {name} ({pid})", flush=True)
            try:
                os.kill(pid, signal.SIGTERM if WINDOWS else signal.SIGKILL)
            except OSError:
                pass
        self.desktop.finish()
        if self.server_environment:
            shutil.rmtree(self.server_environment["BMUX_RUNTIME_DIR"], ignore_errors=True)
        shutil.rmtree(self.root, ignore_errors=True)

    def report(self):
        (self.out / "results.json").write_text(json.dumps(self.results, indent=2), encoding="utf-8")
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(summary, "a", encoding="utf-8") as file:
                file.write(f"### bterm window smoke test ({sys.platform})\n\n")
                for result in self.results:
                    detail = result["detail"].replace("\n", " ")[:600]
                    file.write(f"- **{result['status']}** {result['check']}: {detail}\n")
        for result in self.results:
            if result["status"] != "passed":
                level = "error" if result["status"] == "FAILED" else "warning"
                detail = result["detail"].replace("%", "%25").replace("\r", "").replace("\n", "%0A")
                print(f"::{level} title={result['status']}: {result['check']}::{detail}")
        return any(result["status"] == "FAILED" for result in self.results)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bundle", required=True, type=Path, help="the staged Bterm directory")
    parser.add_argument("--out", required=True, type=Path, help="directory for screenshots and logs")
    arguments = parser.parse_args()
    if WINDOWS:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    out = arguments.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    return int(Smoke(arguments.bundle.resolve(), out).run())


if __name__ == "__main__":
    sys.exit(main())
