"""The frames the Python runtime publishes, checked against the fixtures the
Rust side decodes (`packages/plugin/src/surface.rs`,
`python_frames_decode_and_apply`). Run with
``python3 -m unittest tests/test_frames.py`` from ``packages/plugin-ui-python``;
``BMUX_UPDATE_FIXTURES=1`` rewrites them."""

import os
import pathlib
import unittest
import uuid

from bmux_ui import StreamedUi, Style, column, embed, named, split, text
from bmux_ui.codec import I32, U8, U16, Map, Some, Variant, decode, encode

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


def frames() -> dict[str, bytes]:
    ui = StreamedUi(Counter(), "example.python-ui", "main", split("right", 20), epoch=7)
    snapshot = ui.snapshot()
    _, changes = ui.input(
        {"event_kind": "pointer", "phase": "down", "target": {"region": "/1"}}
    )
    return {"snapshot.bin": snapshot, "changes.bin": changes}


class FrameTests(unittest.TestCase):
    def test_frames_match_the_fixtures_rust_decodes(self) -> None:
        for name, frame in frames().items():
            path = FIXTURES / name
            if os.environ.get("BMUX_UPDATE_FIXTURES"):
                path.write_bytes(frame)
            self.assertEqual(frame, path.read_bytes(), name)

    def test_a_click_changes_only_the_count(self) -> None:
        changes = decode(frames()["changes.bin"])
        self.assertEqual(changes["sequence"], 2)
        patch = changes["body"].fields["publication"]["changes"][0].value
        self.assertEqual(len(patch["items"]), 1)
        self.assertIsNone(patch["interactive_regions"])


class CodecTests(unittest.TestCase):
    def test_values_round_trip(self) -> None:
        value = {
            "a": U16(300),
            "b": Variant("Rgb", fields={"r": U8(1), "g": U8(2), "b": U8(3)}),
            "c": Some(Variant("Named", Variant("Red"))),
            "d": None,
            "e": [I32(-3), I32(70000)],
            "f": "界",
            "g": Map({"k": True}),
        }
        decoded = decode(encode(value))
        self.assertEqual(decoded["a"], 300)
        self.assertEqual(decoded["b"].fields, {"r": 1, "g": 2, "b": 3})
        self.assertEqual(decoded["c"], Variant("Named", Variant("Red")))
        self.assertIsNone(decoded["d"])
        self.assertEqual(decoded["e"], [-3, 70000])
        self.assertEqual(decoded["f"], "界")
        self.assertEqual(decoded["g"], {"k": True})

    def test_unsized_integers_are_refused(self) -> None:
        with self.assertRaises(TypeError):
            encode({"x": 3})


if __name__ == "__main__":
    unittest.main()
