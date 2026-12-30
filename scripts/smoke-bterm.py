#!/usr/bin/env python3
"""Does a staged Bterm open and work? A small check, not an integration suite.

    scripts/smoke-bterm.py --bundle dist/Bterm --out smoke-bterm

Starts bterm as a user would, with private home, configuration, data and state directories,
and drives it only through the operating system: its own Xvfb with software Vulkan on Linux,
the login desktop on macOS and Windows (don't run it there on a desktop you are using: it types
into the focused window). The window opens and draws; bterm's bmux server runs a shell; a typed
command runs in it (its computed result is in a file) and its output, a block of a colour the
typed text doesn't have, appears in the window; a smaller window gives the shell a smaller
size; the close button ends bterm with status 0; and after `bmux server stop` nothing is left.

Stops at the first failure and exits 1. What cannot be checked is reported as NOT CHECKED with
the reason, never as passed. Screenshots, logs and results.txt go to --out. It stops only
processes it started. Linux needs Xvfb, xdotool and Mesa's lavapipe, found in the system's Vulkan
driver directories or named by LAVAPIPE_ICD (its ICD file).
"""
import argparse
from array import array
from collections import Counter
import contextlib
import ctypes
import json
import operator
import os
from pathlib import Path
import secrets
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import zlib

WINDOWS = sys.platform == "win32"
MACOS = sys.platform == "darwin"
SHELLS = {"bash", "zsh", "sh", "dash", "fish", "pwsh", "powershell", "cmd", "nu"}
# What bterm says, in one line and nothing else, when it refuses to run on Windows. Nothing else
# is excused there.
UNSUPPORTED = (
    "bterm does not support this operating system yet",
    "bterm: boot-scoped managed runtimes require Linux or macOS",
    "bterm: run native window: native platform is unsupported on this operating system",
)


class Failed(Exception):
    """A check that did not hold."""


class NotChecked(Exception):
    """Why a check cannot be made here."""


def lavapipe_icd():
    """Mesa's software Vulkan driver, and never a graphics card's: LAVAPIPE_ICD, or the system's
    (NixOS keeps its drivers in /run/opengl-driver)."""
    if os.environ.get("LAVAPIPE_ICD"):
        return os.environ["LAVAPIPE_ICD"]
    for drivers in ("/run/opengl-driver/share", "/usr/share"):
        for icd in sorted(Path(drivers, "vulkan/icd.d").glob("lvp_icd*.json")):
            return str(icd)
    raise RuntimeError("no lavapipe (mesa-vulkan-drivers) installed; set LAVAPIPE_ICD")


def is_refusal(said):
    one_line = said.startswith("bterm: ") and "\n" not in said
    return one_line and any(text in said for text in UNSUPPORTED)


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

    def still(self, other):
        """Whether the two differ by no more than a blinking cursor."""
        same_size = (self.width, self.height) == (other.width, other.height)
        return same_size and sum(map(operator.ne, self.pixels, other.pixels)) < 600

    def magenta(self):
        """The share of pixels near #ff00ff (macOS converts colours for its display)."""
        near = sum(
            count for pixel, count in Counter(self.pixels).items()
            if pixel >> 16 & 255 > 180 and pixel >> 8 & 255 < 100 and pixel & 255 > 180
        )
        return near / len(self.pixels)

    def count(self, colour):
        return sum(pixel & 0xFFFFFF == colour for pixel in self.pixels)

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
        icd = lavapipe_icd()
        self.environment = {
            "DISPLAY": self.display,
            "WINIT_UNIX_BACKEND": "x11",
            "VK_DRIVER_FILES": icd,
            "VK_ICD_FILENAMES": icd,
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

    @staticmethod
    def x11():
        x11 = ctypes.CDLL("libX11.so.6")
        x11.XOpenDisplay.restype = ctypes.c_void_p
        return x11

    def cover(self, colour):
        """Shows a window of `colour` over the middle of bterm's; returns what removes it."""
        x11 = self.x11()
        x11.XDefaultRootWindow.restype = x11.XCreateSimpleWindow.restype = ctypes.c_ulong
        x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        x11.XCreateSimpleWindow.argtypes = (
            [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int] * 2 + [ctypes.c_uint] * 3
            + [ctypes.c_ulong] * 2
        )
        x11.XMapRaised.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        display = x11.XOpenDisplay(self.display.encode())
        left, top, width, height = self.rectangle()
        window = x11.XCreateSimpleWindow(
            display, x11.XDefaultRootWindow(display), left + width // 4, top + height // 4,
            width // 2, height // 2, 0, 0, colour,
        )
        x11.XMapRaised(display, window)
        x11.XSync(display, 0)
        return lambda: x11.XCloseDisplay(display)  # which destroys its windows

    def close_window(self):
        """WM_DELETE_WINDOW, which a window manager sends for its close button."""
        x11 = self.x11()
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
    server = None

    def __init__(self, root, _out):
        self.root = root
        self.pid = self.window = None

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
            self.window = int(self.process("count windows")) or None
        except Failed:  # not registered with the window server yet
            self.window = None
        return self.window is not None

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
    server = None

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


class Smoke:
    def __init__(self, bundle, out):
        programs = bundle / "Contents" / "MacOS" if MACOS else bundle
        suffix = ".exe" if WINDOWS else ""
        self.bterm, self.bmux = programs / f"bterm{suffix}", programs / f"bmux{suffix}"
        self.out, self.log = out, out / "bterm.log"
        # Short, since it is typed; resolved, since macOS's /tmp is a link.
        self.root = Path(tempfile.mkdtemp(prefix="bsm", dir=None if WINDOWS else "/tmp")).resolve()
        self.environment = self.private_environment()
        self.known = {}  # every process of ours seen: pid -> name
        self.desktop = self.process = self.runtime = self.size = None

    def private_environment(self):
        """The runner's environment without its own and bmux's variables, and with a private home."""
        dropped = ("BMUX", "BTERM", "GITHUB_", "ACTIONS_", "RUNNER_", "XDG_")
        environment = {k: v for k, v in os.environ.items() if not k.upper().startswith(dropped)}
        homes = {"home": ["HOME", "USERPROFILE"], "tmp": ["TMPDIR", "TEMP", "TMP"],
                 "run": ["XDG_RUNTIME_DIR"], "roaming": ["APPDATA"], "local": ["LOCALAPPDATA"]}
        for name, variables in homes.items():
            (self.root / name).mkdir(mode=0o700)
            environment |= dict.fromkeys(variables, str(self.root / name))
        if not WINDOWS:
            import pwd

            # The user's login shell; without a .zshrc, zsh asks its new-user questions first.
            environment["SHELL"] = pwd.getpwuid(os.getuid()).pw_shell
            (self.root / "home" / ".zshrc").touch()
        # A session at once, not the start screen: what is checked here is the terminal.
        environment["BTERM_CONFIG_TOML"] = '[bterm.start]\non_launch = "continue"\n'
        return environment

    def ours(self):
        """bterm, whatever runs from the bundle or the private root, and their descendants."""
        listed = processes()
        excluded, ancestor = {self.desktop.server.pid} if self.desktop.server else set(), os.getpid()
        while ancestor in listed and ancestor not in excluded:
            excluded.add(ancestor)
            ancestor = listed[ancestor][0]
        marks = [str(self.root).lower(), str(self.bterm.parent).lower()]
        found = {
            pid for pid, (_, name, command) in listed.items()
            if self.known.get(pid) == name or any(mark in command.lower() for mark in marks)
        } - excluded
        while more := {p for p, (parent, _, _) in listed.items() if parent in found} - found - excluded:
            found |= more
        self.known |= {pid: listed[pid][1] for pid in found}
        return {pid: listed[pid] for pid in found}

    def said(self):
        return self.log.read_text(errors="replace").strip()[-1500:]

    def running(self):
        status = self.process.poll()
        if status is None:
            return True
        said = self.said()
        if WINDOWS and status == 1 and is_refusal(said):
            raise NotChecked(f"bterm does not run on Windows yet: {said}")
        raise Failed(f"bterm ended with status {status}")

    def picture(self, name):
        """Saves the window's picture once two in a row are the same."""
        last = [self.desktop.capture()]

        def still():
            self.running()
            previous, last[0] = last[0], self.desktop.capture()
            return last[0].still(previous)

        wait("a still picture", still, 30, interval=0.3)
        last[0].save(self.out / f"{name}.png")
        return last[0]

    def starts(self):
        started = time.monotonic()
        with open(self.log, "wb") as log:
            self.process = subprocess.Popen(
                [str(self.bterm)], cwd=self.root / "home",
                env=self.environment | self.desktop.environment,
                stdin=subprocess.DEVNULL, stdout=log, stderr=log,
            )
        # bterm hashes its whole bundle first: over a minute for a debug build on an Intel Mac.
        # Its own limit for the server's start (30 s) still applies, and fails this.
        wait("a window", lambda: self.running() and self.desktop.find_window(self.process.pid), 240)
        found = time.monotonic() - started
        self.desktop.focus()
        return found

    def opens(self):
        found = self.starts()
        wait("more than 8 colours in the window",
             lambda: self.running() and len(set(self.desktop.capture().pixels)) > 8, 60)
        width, height = self.desktop.rectangle()[2:]
        return f"{width}x{height}, {found:.1f} s after its start"

    def shell_starts(self):
        def shell():
            self.running()
            ours = self.ours()
            servers = {pid for pid, (_, name, _) in ours.items() if name.startswith("bmux")}
            return [f"{name} ({pid}) under bmux ({parent})"
                    for pid, (parent, name, _) in ours.items() if name in SHELLS and parent in servers]

        found = wait("a shell under a bmux server", shell, 60, interval=0.5)[0]
        self.picture("1-opened")
        return found

    def command_runs(self):
        """Types a command; returns the rows and columns it wrote after its computed result."""
        token, first, second = secrets.token_hex(4), secrets.randbelow(900) + 100, secrets.randbelow(900) + 100
        path = self.root / token
        if WINDOWS:
            line = (f'"{token}-$({first}*{second}) $([console]::WindowHeight) $([console]::WindowWidth)" > {path}; '
                    "\"$([char]27)[48;2;255;0;255m$(' '*900)$([char]27)[0m\"")
        elif Path(self.environment["SHELL"]).name == "nu":
            line = (f'$"{token}-({first} * {second}) (term size | get rows) (term size | get columns)" | save -f {path}; '
                    "print $\"(ansi --escape '48;2;255;0;255m')('x' | fill --width 900 --alignment right)(ansi reset)\"")
        else:
            line = (f"echo {token}-$(({first}*{second})) $(stty size) > {path}; "
                    "printf '\\033[48;2;255;0;255m%900s\\033[0m\\n' x")
        self.desktop.type_line(line)

        def answer():
            self.running()
            data = path.read_bytes() if path.exists() else b""  # Windows PowerShell writes UTF-16
            words = data.decode("utf-16" if data[:2] == b"\xff\xfe" else "utf-8").split()
            return words if len(words) == 3 else None

        result, rows, columns = wait(f"the file of the typed {line!r}", answer, 30)
        if result != f"{token}-{first * second}":
            raise Failed(f"{line!r} wrote {result}")
        return int(rows), int(columns)

    def typing(self):
        self.size = self.command_runs()
        wait("the output's colour in the window",
             lambda: self.running() and self.desktop.capture().magenta() > 0.02, 20)
        share = self.picture("2-typed").magenta()
        return f"the shell has {self.size[0]} rows, {self.size[1]} columns; output on {share:.0%} of the window"

    @contextlib.contextmanager
    def drawing(self, setup, words):
        """Meanwhile, the shell writes `words` (printf's) over and over, after `setup`."""
        end = self.root / secrets.token_hex(4)
        line = (f"printf '{setup}'; until [ -e {end} ]; do printf {words}; sleep 0.01; done; "
                f"printf '\\033[2 q\\033]112\\007'; rm {end}")
        if Path(self.environment["SHELL"]).name == "nu":
            line = f"^sh -c r#'{line}'#"
        self.desktop.type_line(line)
        try:
            yield
        finally:
            end.touch()
        wait("the end of the drawing", lambda: self.running() and not end.exists(), 20)

    def blinking(self):
        """The cursor blinks while output elsewhere, which leaves it alone, keeps coming."""
        colour, shown = 0x12FE9A, []  # which nothing else has

        def blinked():
            self.running()
            now = self.desktop.capture().count(colour) > 20
            if not shown or shown[-1] != now:
                shown.append(now)
            return len(shown) >= 6

        # Each change of the top line arrives whole, with the cursor back in its place.
        top_line = "'\\033[?2026h\\0337\\033[1;1H%s\\0338\\033[?2026l' $(date +%N)"
        with self.drawing("\\033]12;#12fe9a\\007\\033[1 q", top_line):
            wait("a cursor that blinks beside changing output", blinked, 20, interval=0.05)
        return "shown and hidden 3 times"

    def exposing(self):
        """What another window covered is drawn again, also when the frame that waits at that
        moment changes nothing: one in about 15 does here, so it takes some rounds."""
        blue, rounds = 0x0000FF, 80
        with self.drawing("\\033[2 q", "'\\033[?25l\\033[?25h'"):
            for _ in range(rounds):
                uncover = self.desktop.cover(blue)
                wait("the covering window",
                     lambda: self.desktop.capture().count(blue) > 1000, 10, interval=0.01)
                uncover()
                wait("bterm where a window covered it",
                     lambda: self.running() and not self.desktop.capture().count(blue), 10, interval=0.02)
        return f"{rounds} times"

    def scrolling(self):
        """Turns the wheel each way over a program that asked for the mouse."""
        program, heard = self.root / "wheel.py", self.root / "wheel"
        program.write_text(f"""import os, sys, termios, tty
before = termios.tcgetattr(0)
tty.setraw(0)
print("\\x1b[?1000h\\x1b[?1006h", end="", flush=True)
with open({str(heard)!r}, "wb", buffering=0) as file:
    while (data := os.read(0, 4096)) and b"q" not in data:
        file.write(data)
print("\\x1b[?1006l\\x1b[?1000l", end="", flush=True)
termios.tcsetattr(0, termios.TCSANOW, before)
os.unlink({str(heard)!r})
""")
        # This Python by its path: a login shell need not find one by name (on NixOS it does not).
        line = shlex.join([sys.executable, str(program)])
        if Path(self.environment["SHELL"]).name == "nu":
            line = f"^{line}"
        self.desktop.type_line(line)
        wait("the program that asks for the mouse", lambda: self.running() and heard.exists(), 20)
        _, _, width, height = self.desktop.rectangle()
        self.desktop.xdotool("mousemove", "--window", self.desktop.window, width // 2, height // 2)
        # The X11 button of each direction, and the SGR report a terminal gives for it.
        turns = {"up": (4, b"<64;"), "down": (5, b"<65;"), "left": (6, b"<66;"), "right": (7, b"<67;")}
        for way, (button, report) in turns.items():
            before = len(heard.read_bytes())

            def reported():
                self.running()
                return heard.read_bytes()[before:]

            # The window may show the program's request for the mouse only a moment later.
            for _ in range(20):
                self.desktop.xdotool("click", button)
                with contextlib.suppress(Failed):
                    wait("a wheel report", reported, 1)
                    break
            time.sleep(0.3)
            if report not in reported() or any(
                other in reported() for _, other in turns.values() if other != report
            ):
                raise Failed(f"a wheel turned {way} was reported as {reported()!r}")
        self.desktop.xdotool("key", "q")
        wait("the end of that program", lambda: self.running() and not heard.exists(), 10)
        return "up, down, left and right reach a program as such"

    def low_memory(self):
        """macOS suspends applications when memory runs out, unless they opt out of it."""
        info = (ctypes.c_uint32 * 34)()  # struct proc_bsdinfo, whose flags come first
        library = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
        got = library.proc_pidinfo(self.process.pid, 3, ctypes.c_uint64(0), info, ctypes.sizeof(info))
        if got != ctypes.sizeof(info):
            raise Failed(f"proc_pidinfo: {os.strerror(ctypes.get_errno())}")
        if info[0] & 0x600:  # PROC_FLAG_PC_MASK
            raise Failed(f"macOS would throttle, suspend or end it (flags {info[0]:#x})")
        return ""

    def blinding(self):
        """An effect that hides everything is kept in the Appearance panel, comes back with the
        next window, and leaves by a command typed blind, for the window after it too."""
        colour = 0x12FE9A
        shaders = self.root / "home" / ".config" / "bmux" / "shaders"
        shaders.mkdir(parents=True, exist_ok=True)
        (shaders / "blind.wgsl").write_text(
            '//! [shader]\n//! name = "blind"\n//! description = "Hides everything"\n//!\n'
            '//! [[pass]]\n//! source = "blind.wgsl"\n\n'
            "fn effect(pixel: FxPixel) -> vec4<f32> {\n"
            f"    return vec4<f32>({0x12} / 255.0, {0xFE} / 255.0, {0x9A} / 255.0, 1.0);\n}}\n")

        def is_blind(expected):
            def looks():
                self.running()
                image = self.desktop.capture()
                share = image.count(colour) / max(1, len(image.pixels))
                return share > 0.9 if expected else not share

            wait(f"a window that shows {'nothing' if expected else 'its text'}", looks, 60)

        def again():
            self.desktop.close_window()
            wait("bterm's end after its window closed", lambda: self.process.poll() is not None, 30)
            self.starts()

        self.desktop.type_line(f"{self.bmux} shaders panel")
        time.sleep(3)
        self.desktop.xdotool("type", "--delay", "60", "blind")
        self.desktop.xdotool("key", "Down")
        is_blind(True)
        self.desktop.xdotool("key", "Return")
        time.sleep(2)
        again()
        is_blind(True)
        self.desktop.type_line(f"{self.bmux} shaders off")
        is_blind(False)
        again()
        self.picture("4-off-after-restart")
        is_blind(False)
        self.desktop.type_line(f"{self.bmux} shaders on")
        is_blind(True)
        self.desktop.type_line(f"{self.bmux} shaders off")
        is_blind(False)
        return "kept, back after a restart, off, and off after another"

    def resizing(self):
        width, height = self.desktop.rectangle()[2:]
        self.desktop.resize(width * 2 // 3, height * 2 // 3)

        def smaller():
            size = self.command_runs()
            return size if size[0] < self.size[0] and size[1] < self.size[1] else None

        size = wait(f"a smaller shell than {self.size}", smaller, 20, interval=0.5)
        self.picture("3-resized")
        return "window {}x{} -> {}x{}, shell {} -> {}".format(
            width, height, *self.desktop.rectangle()[2:], self.size, size)

    def closing(self):
        explained = output_of([str(self.bterm), "config", "explain"], env=self.environment, cwd=self.root)
        execution = json.loads(explained)["execution"]
        self.runtime = Path(execution["runtime_dir"])
        paths = {f"BMUX_{name}_DIR": execution[f"{name.lower()}_dir"]
                 for name in ("CONFIG", "RUNTIME", "DATA", "STATE")}
        self.ours()
        self.desktop.close_window()
        wait("bterm's end after its window closed", lambda: self.process.poll() is not None, 30)
        if self.process.returncode:
            self.running()
        output_of([str(self.bmux), "server", "stop"], env=self.environment | paths, cwd=self.root)
        left = {}

        def gone():
            left.clear()
            left.update(self.ours())
            return not left

        try:
            wait("the end of every process", gone, 30, interval=0.5)
        except Failed as error:
            raise Failed(f"{error}; left: {left}") from None
        return f"status 0, and none of {len(self.known)} processes left"

    def keep_logs(self):
        """Copies the logs beside the screenshots; returns the panics in them."""
        for place in filter(None, (self.root, self.runtime)):
            for path in place.rglob("*.log"):
                if path.is_file():
                    shutil.copyfile(path, self.out / "-".join(path.relative_to(place).parts))
        return [f"{path.name}: {line}" for path in sorted(self.out.glob("*.log"))
                for line in path.read_text(errors="replace").splitlines() if "panicked at" in line]

    def no_panics(self):
        if panics := self.keep_logs():
            raise Failed("; ".join(panics[:5]))
        return ""

    def run(self):
        kind = WindowsDesktop if WINDOWS else MacDesktop if MACOS else LinuxDesktop
        self.desktop = kind(self.root, self.out)
        checks = [
            ("the window opens and draws", self.opens),
            ("the bmux server runs a shell", self.shell_starts),
            ("a typed command runs and its output is drawn", self.typing),
            *([("the cursor blinks beside changing output", self.blinking),
               ("a part that was covered is drawn again", self.exposing),
               ("the wheel scrolls the way it is turned", self.scrolling),
               ("an effect that hides everything has a way out", self.blinding)]
              if kind is LinuxDesktop else []),
            *([("bterm keeps running when memory runs out", self.low_memory)] if MACOS else []),
            ("a smaller window resizes the shell", self.resizing),
            ("closing the window and stopping the server leave nothing", self.closing),
            ("no log has a panic", self.no_panics),
        ]
        status = "passed"
        lines = []
        for name, action in checks:
            started = time.monotonic()
            try:
                detail = action() if status == "passed" else "not reached"
            except NotChecked as error:
                status, detail = "NOT CHECKED", str(error)
            except Exception as error:  # noqa: BLE001 - a broken check has not passed
                status, detail = "FAILED", str(error) if isinstance(error, Failed) else repr(error)
                if self.process and self.process.poll():  # the likelier reason
                    detail += f"; bterm exited with status {self.process.returncode}: {self.said()}"
            seconds = time.monotonic() - started
            lines.append(f"{status if detail != 'not reached' else 'NOT CHECKED'}: {name} ({seconds:.1f} s): {detail}")
            print(lines[-1], flush=True)
            if status != "passed" and detail != "not reached":
                level = "error" if status == "FAILED" else "warning"
                print(f"::{level} title=bterm smoke test::" + lines[-1].replace("%", "%25").replace("\n", "%0A"))
        (self.out / "results.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(summary, "a", encoding="utf-8") as file:
                file.writelines(f"- {' '.join(line.split())}\n" for line in lines)
        self.clean_up(status)
        return int(status == "FAILED")

    def clean_up(self, status):
        if status != "passed":
            try:
                if self.desktop.window:
                    self.desktop.capture().save(self.out / "problem.png")
            except Exception as error:  # noqa: BLE001 - bterm may have no window any more
                print(f"no screenshot: {error}")
            self.keep_logs()
        for pid, (_, name, _) in self.ours().items():
            print(f"stopping {name} ({pid})")
            try:
                os.kill(pid, signal.SIGTERM if WINDOWS else signal.SIGKILL)
            except OSError:  # it ended meanwhile
                pass
        self.desktop.finish()
        for directory in filter(None, (self.runtime, self.root)):
            shutil.rmtree(directory, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bundle", required=True, type=Path, help="the staged Bterm directory")
    parser.add_argument("--out", required=True, type=Path, help="directory for screenshots and logs")
    arguments = parser.parse_args()
    out = arguments.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    return Smoke(arguments.bundle.resolve(), out).run()


if __name__ == "__main__":
    sys.exit(main())
