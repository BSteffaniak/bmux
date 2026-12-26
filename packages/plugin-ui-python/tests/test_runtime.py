"""The runtime's frames when several threads change the app.
Run with ``python3 -m unittest tests/test_runtime.py`` from
``packages/plugin-ui-python``."""

import io
import threading
import unittest

from bmux_ui import text
from bmux_ui import protocol
from bmux_ui.codec import decode
from bmux_ui.ui import Runtime


class Numbered:
    def __init__(self) -> None:
        self.number = 0

    def view(self):
        return text(str(self.number))


class InterruptedLock:
    """A lock after whose first release another thread runs ``interrupt`` to
    its end, before the releasing one goes on."""

    def __init__(self, lock, interrupt) -> None:
        self.lock = lock
        self.interrupt = interrupt
        self.depth = 0

    def __enter__(self):
        self.lock.acquire()
        self.depth += 1

    def __exit__(self, *_):
        self.depth -= 1
        outermost = self.depth == 0
        self.lock.release()
        if outermost and self.interrupt is not None:
            interrupt, self.interrupt = self.interrupt, None
            thread = threading.Thread(target=interrupt)
            thread.start()
            thread.join()


def shown(stdout: io.BytesIO) -> list[str]:
    """The number in each published description, in order."""
    stdout.seek(0)
    numbers = []
    while (payload := protocol.read_frame(stdout)) is not None:
        published = decode(payload)
        description = decode(bytes(published.fields["payload"]))
        numbers.append(description["surfaces"][0]["root"]["kind"].fields["text"])
    return numbers


def runtime() -> Runtime:
    made = Runtime(Numbered())
    made._stdout = io.BytesIO()
    return made


def set_number(number: int):
    return lambda app: setattr(app, "number", number)


class UpdatesTest(unittest.TestCase):
    def test_another_threads_newer_frame_is_published_last(self) -> None:
        made = runtime()
        made._lock = InterruptedLock(made._lock, lambda: made.update(set_number(2)))
        made.update(set_number(1))
        self.assertEqual(shown(made._stdout), ["1", "2"])

    def test_two_threads_leave_the_newest_frame_last(self) -> None:
        made = runtime()

        def count() -> None:
            for _ in range(200):
                made.update(lambda app: setattr(app, "number", app.number + 1))

        threads = [threading.Thread(target=count) for _ in range(2)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        self.assertEqual(shown(made._stdout), [str(number) for number in range(1, 401)])

    def test_a_change_may_write_itself(self) -> None:
        made = runtime()
        made.update(lambda app: made.update(set_number(3)))
        self.assertEqual(shown(made._stdout), ["3"])


if __name__ == "__main__":
    unittest.main()
