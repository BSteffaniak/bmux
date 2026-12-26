"""A process plugin's long-running worker for the host's tests.

``process_worker.py DIRECTORY`` notes what happens to it in
``DIRECTORY/journal``, one line each, and does what a command's first argument
says. Files in the directory change it:

- ``broken``: it exits as soon as it starts.
- ``hang-activation``: it does not answer when it is activated.
- ``before``, ``after``: written to stdout as they are, around each answer.
"""

import os
import pathlib
import sys
import time

HERE = pathlib.Path(__file__).resolve()
sys.path.insert(0, str(HERE.parents[3] / "plugin-ui-python"))

from bmux_ui import protocol  # noqa: E402

DIRECTORY = pathlib.Path(sys.argv[1])
STDOUT = sys.stdout.buffer


def note(line):
    with open(DIRECTORY / "journal", "a", encoding="utf-8") as journal:
        journal.write(line + "\n")


def raw(name):
    path = DIRECTORY / name
    if path.exists():
        STDOUT.write(path.read_bytes())
        STDOUT.flush()


def answer(invocation_id, status=0):
    raw("before")
    protocol.write_frame(STDOUT, protocol.command_response(invocation_id, status))
    raw("after")


def command(invocation_id, what="answer", *rest):
    note(what)
    if what == "answer":
        answer(invocation_id, int(rest[0]) if rest else 0)
    elif what == "answer-late":
        time.sleep(float(rest[0]))
        answer(invocation_id, 7)
    elif what == "answer-another-first":
        protocol.write_frame(STDOUT, protocol.command_response("another", 7))
        answer(invocation_id)
    elif what == "crash":
        protocol.log("about to crash")
        os._exit(3)
    elif what == "answer-and-leave":
        answer(invocation_id)
        os._exit(0)
    elif what == "answer-and-close-stdin":
        os.close(0)
        answer(invocation_id)
        time.sleep(600)
    elif what == "answer-and-stop-reading":
        answer(invocation_id)
        time.sleep(600)
    elif what == "chatter":
        for line in range(20_000):
            protocol.log(f"line {line} of a plugin that says much")
        time.sleep(600)
    elif what == "garbage":
        protocol.write_frame(STDOUT, b"\xff\xff")


def main():
    note(f"start {os.getpid()}")
    if (DIRECTORY / "broken").exists():
        os._exit(1)
    while (payload := protocol.read_frame(sys.stdin.buffer)) is not None:
        request = protocol.decode_request(payload)
        invocation_id = request.fields["invocation_id"]
        if request.name == "Lifecycle":
            symbol = request.fields["symbol"]
            note(symbol)
            if "deactivate" not in symbol and (DIRECTORY / "hang-activation").exists():
                time.sleep(600)
            protocol.write_frame(STDOUT, protocol.lifecycle_response(invocation_id))
        else:
            command(invocation_id, *request.fields["arguments"])


main()
