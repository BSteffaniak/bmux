#!/usr/bin/env python3
"""Run against a lane_probe and/or a bmux binary, never against an inherited display."""
import argparse
import base64
import contextlib
import fcntl
import hashlib
import os
from pathlib import Path
import pty
import secrets
import select
import shutil
import signal
import struct
import subprocess as sp
import sys
import tempfile
import termios
import time

from PIL import Image


def digest(data):
    return hashlib.sha256(data).hexdigest()


@contextlib.contextmanager
def process(args, **kw):
    child = sp.Popen(args, start_new_session=True, **kw)
    try:
        yield child
    finally:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        child.wait(timeout=5)


def line(pipe):
    if not select.select([pipe], [], [], 10)[0]:
        raise TimeoutError('readiness timeout')
    return pipe.readline().strip()


@contextlib.contextmanager
def display(protocol, root):
    runtime = root / 'runtime'
    runtime.mkdir(mode=0o700)
    env = dict(HOME=str(root), XDG_RUNTIME_DIR=str(runtime), PATH=os.environ['PATH'],
               LANG='C.UTF-8', BMUX_CLIPBOARD_ISOLATED_TEST='1')
    if protocol == 'x11':
        auth = root / 'Xauthority'
        auth.touch(mode=0o600)
        env['XAUTHORITY'] = str(auth)
        cookie = os.urandom(16).hex()
        def authorize(name):
            sp.run(['xauth', 'add', name, '.', cookie], env=env, check=True, timeout=5)
        authorize(':65535')  # server loads the cookie, not a predetermined display
        with process(['Xvfb', '-auth', str(auth), '-nolisten', 'tcp', '-displayfd', '1'],
                     env=env, stdout=sp.PIPE) as server:
            env['DISPLAY'] = ':' + str(int(line(server.stdout)))
            authorize(env['DISPLAY'])
            yield env
    else:
        config = root / 'sway.conf'
        config.write_text('xwayland disable\nseat seat0 fallback true\n')
        env.update(WLR_BACKENDS='headless', WLR_RENDERER='pixman', WLR_LIBINPUT_NO_DEVICES='1')
        with process(['sway', '-c', str(config)], env=env) as server:
            for _ in range(200):
                sockets = [s for s in runtime.glob('wayland-*') if s.is_socket()]
                if sockets:
                    env['WAYLAND_DISPLAY'] = sockets[0].name
                    break
                if server.poll() is not None:
                    raise RuntimeError('headless sway exited')
                time.sleep(.05)
            else:
                raise TimeoutError('no private compositor socket')
            yield env


def case(probe, protocol, kind, env, root):
    source, replacement, result = (root / f for f in ('source', 'replacement', 'result'))
    mime = 'image/png' if kind == 'image' else (
        'UTF8_STRING' if protocol == 'x11' else 'text/plain;charset=utf-8')
    if kind == 'image':
        for file, color in [(source, (2, 3, 4, 128)), (replacement, (9, 7, 6, 200))]:
            Image.new('RGBA', (3, 2), color).save(file, 'PNG')
        def normalize(file):
            with Image.open(file) as img:
                assert img.size == (3, 2)
                return img.convert('RGBA').tobytes()
    else:
        for file in (source, replacement):
            file.write_bytes((file.name + ' 界\n').encode() * 60000)
        normalize = Path.read_bytes
    if protocol == 'x11':
        base = ['xclip', '-selection', 'clipboard', '-target', mime]
        read, write = base + ['-out'], base + ['-in', '-quiet']
    else:
        read = ['wl-paste', '--no-newline', '--type', mime]
        write = ['wl-copy', '--foreground', '--type', mime]
    # Independent commands retain their own PATH; product cannot find helpers.
    native = dict(env, PATH=str(root / 'no-helpers'))
    with process([probe, 'write-' + kind, source], env=native, stdin=sp.PIPE, stdout=sp.PIPE) as owner:
        if line(owner.stdout) != b'ready':
            raise RuntimeError('writer did not acquire selection')
        result.write_bytes(sp.check_output(read, env=env, timeout=12))
        if normalize(result) != normalize(source):
            raise ValueError('outbound payload mismatch')
        print(protocol, kind, 'outbound', digest(normalize(result)), flush=True)
        with replacement.open('rb') as stream, process(write, env=env, stdin=stream) as peer:
            # Wait for external ownership, then exit the superseded writer. It must
            # not reclaim or clear the new owner's selection during destruction.
            until = time.monotonic() + 12
            while time.monotonic() < until and peer.poll() is None:
                capture = sp.run(read, env=env, stdout=sp.PIPE, timeout=12)
                if capture.returncode == 0:
                    result.write_bytes(capture.stdout)
                    if normalize(result) == normalize(replacement):
                        break
                time.sleep(.05)
            else:
                raise RuntimeError('replacement did not acquire selection')
            owner.stdin.close()
            if owner.wait(timeout=10) != 0:
                raise RuntimeError('previous writer exit failed')
            result.unlink()
            sp.run([probe, 'read-' + kind, result], env=native, check=True, timeout=12)
            if normalize(result) != normalize(replacement):
                raise ValueError('inbound payload mismatch')
            print(protocol, kind, 'inbound-after-replacement', digest(normalize(result)), flush=True)
            if kind == 'text':
                os.kill(peer.pid, signal.SIGSTOP)
                try:
                    stalled = sp.run([probe, 'read-text', result], env=native, timeout=18)
                    if stalled.returncode == 0:
                        raise ValueError('stalled peer reported successful read')
                    print(protocol, 'stalled-peer bounded error', flush=True)
                finally:
                    os.kill(peer.pid, signal.SIGCONT)
    # No clipboard manager: measure whether an independent reader can paste the
    # writer's value after normal exit; don't assume reference persistence.
    with process([probe, 'write-' + kind, source], env=native, stdin=sp.PIPE, stdout=sp.PIPE) as owner:
        if line(owner.stdout) != b'ready':
            raise RuntimeError('second writer did not acquire selection')
        owner.stdin.close()
        if owner.wait(timeout=10) != 0:
            raise RuntimeError('owner exit failed')
        capture = sp.run(read, env=env, stdout=sp.PIPE, timeout=12)
        if capture.returncode == 0:
            result.write_bytes(capture.stdout)
            if normalize(result) != normalize(source):
                raise ValueError('post-exit paste returned different data')
        print(protocol, kind, 'post-exit-peer-status', capture.returncode, flush=True)


def keepers(root):
    """The clipboard keepers started from this root, by their environment."""
    found = []
    for entry in Path('/proc').iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if (b'__clipboard-keeper' in (entry / 'cmdline').read_bytes().split(b'\0')
                    and os.fsencode(root) in (entry / 'environ').read_bytes()):
                found.append(int(entry.name))
        except OSError:
            pass  # It ended, or belongs to someone else.
    return found


def wait_for(label, check, seconds=30):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        value = check()
        if value:
            return value
        time.sleep(.05)
    raise TimeoutError(label)


class Terminal:
    """A program on a terminal of its own, whose output is taken whenever it is waited on."""
    def __init__(self, args, env, cwd):
        self.output = b''
        self.status = None
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack('4H', 24, 80, 0, 0))
            os.chdir(cwd)
            os.execve(args[0], args, env)

    def pump(self):
        while select.select([self.fd], [], [], .02)[0]:
            try:
                chunk = os.read(self.fd, 65536)
            except OSError:  # Closed by the program's end.
                return
            if not chunk:
                return
            self.output += chunk
            if b'\x1b[c' in chunk or b'\x1b[0c' in chunk:
                os.write(self.fd, b'\x1b[?62;22c')
            if b'\x1b[6n' in chunk:
                os.write(self.fd, b'\x1b[1;1R')

    def exited(self):
        self.pump()
        if self.status is None:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = os.waitstatus_to_exitcode(status)
        return self.status is not None

    def close(self):
        if not self.exited():
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
        os.close(self.fd)


def detach(bmux, protocol, env, root):
    """Copy in an attach, detach, and paste: without a clipboard manager, the text must stay."""
    if protocol == 'x11':
        read = ['xclip', '-selection', 'clipboard', '-target', 'UTF8_STRING', '-out']
        write = ['xclip', '-selection', 'clipboard', '-in', '-quiet']
    else:
        read = ['wl-paste', '--no-newline']
        write = ['wl-copy', '--foreground']

    def paste():
        capture = sp.run(read, env=env, stdout=sp.PIPE, stderr=sp.DEVNULL, timeout=12)
        return capture.stdout if capture.returncode == 0 else None

    # The product finds no clipboard helper; its panes find what copies the text.
    programs = root / 'programs'
    programs.mkdir()
    for name in ('sh', 'base64', 'head', 'tr', 'cat', 'stty'):
        (programs / name).symlink_to(shutil.which(name))
    product = dict(env, PATH=str(programs), TERM='xterm-256color', BMUX_NO_BASE_CONFIG='1')
    for name in ('config', 'data', 'state', 'log'):
        (root / name).mkdir(mode=0o700)
        product[f'BMUX_{name.upper()}_DIR'] = str(root / name)
    product['BMUX_RUNTIME_DIR'] = str(root / 'runtime' / 'bmux')
    shell = root / 'shell'
    shell.write_text("#!/bin/sh\nunset ENV\nPS1='ready$ '\nexport PS1\nexec /bin/sh -i\n")
    shell.chmod(0o700)
    (root / 'config' / 'bmux.toml').write_text(f"""[general]
default_shell = "{shell}"
[behavior]
pane_shell_integration = false
[clipboard]
osc52 = "allow"
[keybindings.modes.insert]
label = "INSERT"
passthrough = true
[keybindings.modes.insert.bindings]
"ctrl+a" = "detach"
""")
    # Longer than one X11 property, and never spelled out in what the pane is typed or shows.
    secret = secrets.token_hex(16)
    text = secret.encode() + b'x' * 90000
    spelled = ''.join(f'\\{byte:03o}' for byte in secret.encode())
    copy = (f"printf '\\033]52;c;%s\\007' \"$( (printf '{spelled}'; "
            "head -c 90000 /dev/zero | tr '\\0' x) | base64 | tr -d '\\n')\"\r")
    log = (root / 'server-output').open('wb')
    with process([bmux, 'server', 'start'], env=product, cwd=root, stdin=sp.DEVNULL,
                 stdout=log, stderr=sp.STDOUT):
        def created():
            return sp.run([bmux, 'new-session', 'work'], env=product, cwd=root, stdout=sp.DEVNULL,
                          stderr=sp.DEVNULL, timeout=60).returncode == 0
        wait_for('no server', created)
        terminal = Terminal([str(bmux), 'attach', 'work'], product, root)
        try:
            wait_for('no prompt', lambda: terminal.exited() or b'ready$' in terminal.output)
            os.write(terminal.fd, copy.encode())
            wait_for('not copied', lambda: terminal.exited() or paste() == text)
            print(protocol, 'attached paste', digest(text), flush=True)
            started = time.monotonic()
            os.write(terminal.fd, b'\x01')
            wait_for('no detach', terminal.exited)
            print(protocol, f'detached in {time.monotonic() - started:.3f}s', flush=True)
            if terminal.status != 0:
                raise RuntimeError(f'attach ended with {terminal.status}')
            if b'\x1b]52;' in terminal.output:
                raise ValueError('copied through the terminal despite a clipboard')
        except Exception:
            print(protocol, 'terminal output ends', terminal.output[-2000:], file=sys.stderr)
            print((root / 'server-output').read_text(errors='replace')[-2000:], file=sys.stderr)
            raise
        finally:
            terminal.close()
        if paste() != text:
            raise ValueError('the detach lost the copied text')
        print(protocol, 'detached paste', digest(text), flush=True)
        if len(keepers(root)) != 1:
            raise RuntimeError(f'expected one keeper, found {keepers(root)}')
        needles = (secret.encode(), base64.b64encode(secret.encode())[:40])
        for file in root.rglob('*'):
            if file.is_file() and not file.is_symlink() and file.stat().st_size < 64 << 20:
                content = file.read_bytes()
                if any(needle in content for needle in needles):
                    raise ValueError(f'copied text left on disk: {file}')
        with process(write, env=env, stdin=sp.PIPE) as peer:
            peer.stdin.write(b'replacement')
            peer.stdin.close()
            wait_for('not replaced', lambda: paste() == b'replacement')
            wait_for('the keeper outlived its selection', lambda: not keepers(root), 5)
            if paste() != b'replacement':
                raise ValueError('the keeper cleared the new selection')
        print(protocol, 'keeper ended after replacement', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('probe', type=Path, nargs='?')
    parser.add_argument('--bmux', type=Path, help='also check a detach of this bmux')
    args = parser.parse_args()
    if not (args.probe or args.bmux):
        parser.error('nothing to check')
    checks = []
    if args.probe:
        probe = args.probe.resolve(strict=True)
        print('probe-sha256', digest(probe.read_bytes()), flush=True)
        checks += [(kind, probe) for kind in ('text', 'image')]
    if args.bmux:
        checks.append(('detach', args.bmux.resolve(strict=True)))
    failures = 0
    for protocol in ('x11', 'wayland'):
        for kind, binary in checks:
            try:
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    with display(protocol, root) as env:
                        if kind == 'detach':
                            detach(binary, protocol, env, root)
                        else:
                            case(binary, protocol, kind, env, root)
            except Exception as error:
                failures += 1
                print(protocol, kind, 'FAIL', error, file=sys.stderr, flush=True)
    return bool(failures)


if __name__ == '__main__':
    sys.exit(main())
