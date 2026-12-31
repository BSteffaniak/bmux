"""Plugins of `bmux_plugin`, run as the host runs them, against a stand-in for
it. Run with ``python3 -m unittest tests/test_plugin.py`` from
``packages/plugin-ui-python``."""

import os
import pathlib
import subprocess
import sys
import threading
import unittest

from bmux_plugin import ContractError, protocol
from bmux_plugin import types as t
from bmux_ui import codec
from bmux_ui.codec import Variant, decode

PANEL = """
from bmux_plugin import Plugin
from bmux_ui import split, text

class App:
    def view(self):
        return text("shown")

plugin = Plugin()
plugin.show(App(), layout=split("right", 22))
plugin.run()
"""

COMMANDS = """
import argparse, subprocess, sys, threading, time
from bmux_plugin import Plugin
from bmux_plugin import types as t
from bmux_ui import codec

HOST = t.Interface(id="host/v1", kind="command", contract=bytes(32), capability="host", operations={
    "count": t.Operation(params=(), result=t.U64, emits=t.U64),
})
plugin = Plugin()

@plugin.command("child")
def child(call, arguments):
    return len(subprocess.run(["cat"], stdout=subprocess.PIPE, timeout=10).stdout)

@plugin.command("leave")
def leave(call, arguments):
    sys.exit(eval(arguments[0]))

@plugin.command("parse")
def parse(call, arguments):
    argparse.ArgumentParser().parse_args(arguments)

@plugin.command("huge")
def huge(call, arguments):
    return 1 << 40

@plugin.command("left")
def left(call, arguments):
    events = call.stream(HOST, "count", {})
    threading.Timer(0.2, events.cancel).start()
    return 5 if events.result is None else 6

@plugin.command("bad")
def bad(call, arguments):
    for _ in call.stream(HOST, "count", {}):
        pass

@plugin.command("work")
def work(call, arguments):
    time.sleep(0.5)

@plugin.on_event("leaves")
def leaves(call, event):
    sys.exit("enough")

plugin.run()
"""


class Host:
    """What a plugin under test is run by."""

    def __init__(self, script: str) -> None:
        self.plugin = subprocess.Popen(
            [sys.executable, "-B", "-c", script],
            cwd=pathlib.Path(__file__).parents[1],
            env={**os.environ, "BMUX_PLUGIN_ID": "test.plugin", "BMUX_PLUGIN_RUNTIME_PROTOCOL": protocol.TRANSPORT},
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        # Ends a test that would wait for ever.
        self.guard = threading.Timer(30, self.plugin.kill)
        self.guard.start()

    def __enter__(self) -> "Host":
        return self

    def __exit__(self, *_) -> None:
        self.guard.cancel()
        self.plugin.kill()
        self.plugin.communicate()

    def send(self, name: str, **fields) -> None:
        self.plugin.stdin.write(protocol.frame(Variant(name, fields=fields)))
        self.plugin.stdin.flush()

    def invoke(self, kind: str, invocation_id: str, **fields) -> None:
        request = Variant(kind, fields={"invocation_id": invocation_id, **fields})
        self.send("Invoke", request=request, streaming=False)

    def command(self, invocation_id: str, name: str, *arguments: str) -> None:
        self.invoke("Command", invocation_id, command_name=name, arguments=list(arguments))

    def next(self) -> Variant:
        payload = protocol.read_frame(self.plugin.stdout)
        assert payload is not None, "the plugin ended"
        return decode(payload)

    def answer(self) -> tuple[str, dict]:
        """The next answer, past what else the plugin says."""
        while (frame := self.next()).name != "Answer":
            pass
        return frame.value.name, frame.value.fields


class RunPlugins(unittest.TestCase):
    def test_activation_publishes_the_app_before_its_answer(self) -> None:
        with Host(PANEL) as host:
            host.invoke("Lifecycle", "a", symbol="bmux_plugin_activate_v1", context={})
            published, answer = host.next().value, host.next().value
        self.assertEqual((published.name, published.fields["kind"]), ("Publish", "test.plugin/ui"))
        self.assertIn(b"shown", bytes(published.fields["payload"]))
        self.assertEqual((answer.name, answer.fields["status"]), ("Lifecycle", 0))

    def test_a_child_process_does_not_take_the_hosts_frames(self) -> None:
        with Host(COMMANDS) as host:
            host.command("a", "child")
            host.command("b", "leave", "3")
            # The two arrive almost together, so either may begin first.
            answers = [host.answer()[1] for _ in range(2)]
            self.assertEqual({one["invocation_id"]: one["status"] for one in answers}, {"a": 0, "b": 3})

    def test_a_handler_that_exits_is_answered(self) -> None:
        with Host(COMMANDS) as host:
            for arguments, status, message in [
                (("leave", "4"), 4, None),
                (("leave", "None"), 0, None),
                (("leave", "'no good'"), 1, "no good"),
                (("parse", "--unknown"), 2, None),
            ]:
                host.command("a", *arguments)
                name, answer = host.answer()
                self.assertEqual((name, answer["status"]), ("Command", status))
                self.assertEqual(answer["outcome"]["error_message"], message)
            host.invoke("Event", "b", event={"kind": "leaves"})
            name, answer = host.answer()
            self.assertEqual(name, "Error")
            self.assertIn("enough", answer["details"])
            host.command("c", "huge")
            self.assertEqual(host.answer()[0], "Error")

    def test_a_stream_ends_for_its_reader_when_another_thread_cancels_it(self) -> None:
        with Host(COMMANDS) as host:
            host.command("a", "left")
            self.assertEqual(host.answer()[1]["status"], 5)

    def test_an_event_that_does_not_decode_ends_the_call(self) -> None:
        with Host(COMMANDS) as host:
            host.command("a", "bad")
            call = host.next().value["call"]
            host.send("HostEvent", call=codec.U64(call), payload=codec.encode("no number"))
            cancelled = host.next()
            self.assertEqual((cancelled.name, cancelled.fields["call"]), ("Cancel", call))
            self.assertEqual(host.answer()[0], "Error")

    def test_the_host_hears_who_queues_and_a_cancelled_one_does_not_begin(self) -> None:
        with Host(COMMANDS) as host:
            for name in "abc":
                host.command(name, "work")
            said = [host.next() for _ in range(2)]
            self.assertEqual({frame.fields["turn"].name for frame in said}, {"Queued"})
            second, third = (frame.fields["invocation_id"] for frame in said)
            host.send("Cancel", invocation_id=second)
            name, answer = host.answer()
            self.assertEqual((name, answer["invocation_id"], answer["details"]), ("Error", second, "cancelled"))
            self.assertEqual(host.answer()[0], "Command")
            runs = host.next()
            self.assertEqual((runs.fields["invocation_id"], runs.fields["turn"].name), (third, "Runs"))
            self.assertEqual(host.answer()[1]["invocation_id"], third)


class Floats(unittest.TestCase):
    def test_one_out_of_range_is_refused(self) -> None:
        for ty, value in [(t.F32, 1e300), (t.F32, 10**400), (t.F64, 10**400)]:
            with self.assertRaises(ContractError):
                ty.encode(value)
        self.assertEqual(t.F32.encode(float("inf")), float("inf"))


if __name__ == "__main__":
    unittest.main()
