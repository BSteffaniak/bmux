"""The description the Python runtime publishes and the input it takes,
checked against the fixtures the Rust side decodes and runs
(`packages/plugin-ui/src/tests.rs`, `a_python_description_runs_as_a_rust_ui`).
Run with ``python3 -m unittest tests/test_description.py`` from
``packages/plugin-ui-python``; ``BMUX_UPDATE_FIXTURES=1`` rewrites them."""

import os
import pathlib
import unittest
import uuid

from bmux_ui import DescribedUi, Style, column, embed, named, split, text
from bmux_ui.codec import Variant, decode, encode

FIXTURES = pathlib.Path(__file__).parent / "fixtures"


class Counter:
    def __init__(self) -> None:
        self.clicks = 0

    def view(self):
        return column(
            [
                text(f" clicked {self.clicks} ", Style(fg=named("Green"), bold=True)),
                text(" + ", Style(reverse=True), on_click="increment"),
                embed(uuid.UUID(int=42), 20, 3),
            ]
        )

    def update(self, msg) -> None:
        if msg == "increment":
            self.clicks += 1


def click() -> bytes:
    """What an attach client sends when " + " is clicked."""
    return encode(Variant("Click", fields={"id": "/1"}))


class DescriptionTests(unittest.TestCase):
    def test_frames_match_the_fixtures_rust_decodes(self) -> None:
        ui = DescribedUi(Counter(), "example.python-ui", "main", split("right", 20))
        for name, frame in {"description.bin": ui.description(), "click.bin": click()}.items():
            path = FIXTURES / name
            if os.environ.get("BMUX_UPDATE_FIXTURES"):
                path.write_bytes(frame)
            self.assertEqual(frame, path.read_bytes(), name)

    def test_a_click_redescribes_the_ui(self) -> None:
        ui = DescribedUi(Counter(), "example.python-ui", "main", split("right", 20))
        ui.description()
        changed = ui.input(click())
        self.assertIsNotNone(changed)
        root = decode(changed)["root"]["kind"]
        self.assertEqual(root.value[0]["kind"].fields["text"], " clicked 1 ")
        # Firing nothing the app handles changes nothing.
        self.assertIsNone(ui.input(encode(Variant("Click", fields={"id": "/0"}))))


if __name__ == "__main__":
    unittest.main()
