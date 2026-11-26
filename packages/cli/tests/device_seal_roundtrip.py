#!/usr/bin/env python3
"""Exercise two local bmux builds; never send a keychain load or store request."""
import argparse
import fcntl
import os
from pathlib import Path
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def exercise(binary, enabled):
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='bmseal-') as tmp:
        root = Path(tmp)
        env = dict(PATH='/usr/bin:/bin', TERM='xterm-256color', SHELL='/bin/sh',
                   BMUX_NO_BASE_CONFIG='1', BMUX_DEVICE_SEAL_SCOPE='client')
        for key in ('HOME', 'TMPDIR', 'BMUX_CONFIG_DIR', 'BMUX_STATE_DIR', 'BMUX_DATA_DIR',
                    'BMUX_RUNTIME_DIR', 'BMUX_LOG_DIR', 'XDG_DATA_HOME', 'XDG_CONFIG_HOME',
                    'XDG_STATE_HOME', 'XDG_RUNTIME_DIR', 'XDG_CACHE_HOME'):
            folder = root / key
            folder.mkdir(mode=0o700)
            env[key] = str(folder)
        cfg = root / 'bmux.toml'
        cfg.write_text('[general]\ndefault_shell = "/bin/sh"\n[keybindings]\ninitial_mode = "insert"\n')
        cmd = [str(binary), '--config', str(cfg)]
        opts = dict(env=env, cwd=root)
        help_text = subprocess.check_output(cmd + ['--help'], timeout=20, **opts)
        assert (b'device-seal-broker' in help_text) == enabled
        if not enabled:
            result = subprocess.run(cmd + ['device-seal-broker'], input=b'{', capture_output=True,
                                    timeout=10, **opts)
            assert result.returncode and not result.stdout and b'broker is disabled' in result.stderr, result
            assert not list((root / 'BMUX_RUNTIME_DIR').rglob('*.sock'))
            return

        master, slave = os.openpty()
        server = client = None
        with (root / 'server.log').open('wb') as log:
            try:
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 120, 0, 0))
                server = subprocess.Popen(cmd + ['server', 'start', '--foreground-internal'],
                                          stdin=subprocess.DEVNULL, stdout=log, stderr=log, **opts)
                until = time.monotonic() + 30
                while not list((root / 'BMUX_RUNTIME_DIR').rglob('*.sock')):
                    if server.poll() is not None or time.monotonic() >= until:
                        raise RuntimeError('owned server failed to start')
                    time.sleep(.05)
                client = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave,
                                          preexec_fn=controlling_terminal, **opts)
                # Consume frames so the client can receive and answer broker requests.
                def wait_for(predicate):
                    deadline = time.monotonic() + 45
                    while time.monotonic() < deadline and client.poll() is None and server.poll() is None:
                        if select.select([master], [], [], .05)[0]:
                            os.read(master, 65536)
                        if predicate():
                            return
                    raise RuntimeError(f'attach timeout: server={server.poll()} client={client.poll()}')

                wait_for(lambda: not termios.tcgetattr(slave)[3] & termios.ICANON)
                # Run the pane-provided broker. Malformed JSON reaches the real executor
                # and returns its error envelope without ever selecting a keychain target.
                os.write(master, f"printf '{{' | $SSHENV_DEVICE_SEAL_COMMAND >{root}/reply; echo $? >{root}/status\r".encode())
                wait_for(lambda: (root / 'status').exists() and (root / 'status').stat().st_size)
                assert (root / 'status').read_text() == '0\n'
                expected = ('device-seal broker request was not valid sshenv JSON' if sys.platform == 'darwin'
                            else 'macOS Keychain device seal broker is only supported on macOS')
                assert (root / 'reply').read_bytes() == ('{"error":"' + expected + '"}').encode()
            finally:
                stop(client)
                stop(server)
                os.close(master)
                os.close(slave)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('default', type=Path)
    parser.add_argument('disabled', type=Path)
    args = parser.parse_args()
    exercise(args.disabled.resolve(strict=True), False)
    print('PASS disabled help and fail-closed invocation', flush=True)
    exercise(args.default.resolve(strict=True), True)
    print('PASS default help and pane -> server -> attach -> pane broker roundtrip')
