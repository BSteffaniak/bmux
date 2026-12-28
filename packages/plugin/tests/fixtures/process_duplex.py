"""A process plugin that calls its host, for the host's tests.

``process_duplex.py DIRECTORY`` notes what happens to it in
``DIRECTORY/journal``, one line each. A command's first argument says what it
does.
"""

import os
import pathlib
import sys
import time

HERE = pathlib.Path(__file__).resolve()
sys.path.insert(0, str(HERE.parents[3] / "plugin-ui-python"))

from bmux_plugin import Cancelled, HostError, Plugin  # noqa: E402
from bmux_plugin import types as t  # noqa: E402
from bmux_ui import codec  # noqa: E402

DIRECTORY = pathlib.Path(sys.argv[1])
HOST = t.Interface(
    id="test-host/v1",
    kind="command",
    contract=bytes(32),
    capability="test.host",
    operations={
        "echo": t.Operation(params=(t.Field("value", t.U64),), result=t.U64),
        "hang": t.Operation(params=(), result=t.U64),
        "gate": t.Operation(params=(), result=t.U64),
        "big": t.Operation(params=(), result=t.U64),
        "call-back": t.Operation(params=(), result=t.U64),
        "count": t.Operation(params=(t.Field("to", t.U64),), result=t.U64, emits=t.U64),
    },
)

HANG = {
    "capability": "test.host",
    "kind": "command",
    "interface": HOST.id,
    "operation": "hang",
    "payload": HOST.frame(b""),
}

plugin = Plugin()


def note(line):
    with open(DIRECTORY / "journal", "a", encoding="utf-8") as journal:
        journal.write(f"{line}\n")


@plugin.on_activate
def activated(call):
    """Calls what ``DIRECTORY/activation`` names first."""
    asks = DIRECTORY / "activation"
    operation = asks.read_text() if asks.exists() else None
    if operation == "fail":
        sys.exit("it failed on purpose")
    if operation == "die-with-a-child":
        do_die_with_a_child(call)
    if operation == "gate-fail":
        call.invoke(HOST, "gate", {})
        sys.exit("it failed on purpose")
    if operation is not None:
        try:
            call.invoke(HOST, operation, {})
        except HostError as error:
            note(f"{error.code} {error}")
    note("activated")


@plugin.on_deactivate
def deactivated(call):
    note("deactivated")


@plugin.command("command")
def command(call, arguments):
    what, *rest = arguments
    note(what)
    try:
        return globals()[f"do_{what}"](call, *rest)
    except Cancelled:
        note("cancelled")
        raise


def do_answer(call, status="0"):
    return int(status)


def do_echo(call, value):
    return call.invoke(HOST, "echo", {"value": int(value)})


def do_undeclared(call):
    try:
        call.invoke(HOST, "echo", {"value": 1}, capability="test.undeclared")
    except HostError as error:
        note(f"{error.code} {error}")
        return 3


def do_fail(call):
    call.publish("test.duplex/undeclared", b"{}")
    raise RuntimeError("it failed on purpose")


def do_hang(call):
    return call.invoke(HOST, "hang", {})


def do_nest(call):
    return call.invoke(HOST, "call-back", {})


def do_background(call):
    return plugin.background.invoke(HOST, "echo", {"value": 9})


def do_die(call):
    """Ends during a call that its host serves."""
    next(iter(call.stream(HOST, "count", {"to": 1_000_000})))
    os._exit(3)


def do_die_at_once(call):
    """Ends when it has made a call, whether its host serves that yet or not."""
    call.stream(HOST, "count", {"to": 1_000_000})
    os._exit(3)


def do_die_with_a_child(call):
    """Ends while its host works, and leaves its pipes open in another process."""
    plugin._call(call, HANG, False, None)
    if os.fork() == 0:
        while DIRECTORY.exists():
            time.sleep(0.1)
    os._exit(3)


def do_follow(call, to):
    with call.stream(HOST, "count", {"to": int(to)}) as events:
        seen = list(events)
        assert seen == list(range(1, int(to) + 1)), seen
        return events.result


def do_leave(call):
    with call.stream(HOST, "count", {"to": 1_000_000}) as events:
        return next(iter(events))


def do_stream(call, to):
    for value in range(1, int(to) + 1):
        call._emit(codec.encode(codec.U64(value)))
    return 0


def do_flood(call):
    """More events than its caller made room for."""
    call._credit.release(1_000)
    return do_stream(call, "1000")


def do_oversize(call):
    call._emit(bytes(1024 * 1024 + 1))


def do_calls(call, count):
    """Opens so many calls at once; returns how many were refused for that."""
    for _ in range(int(count)):
        plugin._call(call, HANG, False, None)
    time.sleep(0.5)
    refused = 0
    for pending in list(plugin._asked.values()):
        if not pending.arrived.empty():
            _, answer = pending.arrived.get()
            assert "open calls" in answer["error"]["message"], answer
            refused += 1
    return refused


def do_deaf(call):
    """Works on, whoever waits."""
    time.sleep(600)


def do_work(call, seconds):
    time.sleep(float(seconds))


def do_sleep(call, seconds):
    call.sleep(float(seconds))


def do_idle(call):
    """A stream that waits as the SDK asks for."""
    call._emit(codec.encode(codec.U64(1)))
    call.sleep(600)


def do_greedy(call):
    """A stream that does not."""
    call._emit(codec.encode(codec.U64(1)))
    time.sleep(600)


def do_unread(call):
    """Asks on, while nothing it is sent is read."""
    plugin._take = lambda *_: time.sleep(600)
    request = {"capability": "test.host", "kind": "command", "interface": HOST.id, "operation": "big"}
    while True:
        plugin._call(call, {**request, "payload": HOST.frame(b"")}, False, None)


note(f"start {os.getpid()}")
plugin.run()
