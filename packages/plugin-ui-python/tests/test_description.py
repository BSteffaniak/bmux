"""The description the Python runtime publishes and the input it takes,
checked against the fixtures the Rust side decodes and runs
(`packages/plugin-ui/src/tests.rs`, `a_python_description_runs_as_a_rust_ui`).
Run with ``python3 -m unittest tests/test_description.py`` from
``packages/plugin-ui-python``; ``BMUX_UPDATE_FIXTURES=1`` rewrites them."""

import os
import pathlib
import unittest
import uuid

from bmux_ui import (
    DescribedUi,
    Style,
    canvas,
    column,
    embed,
    layer,
    named,
    op_text,
    place,
    spans,
    split,
    surface,
    text,
    virtual_list,
)
from bmux_ui.codec import Variant, decode, encode

FIXTURES = pathlib.Path(__file__).parent / "fixtures"


class Counter:
    """A panel using every kind of element, and a popup surface that shows
    only a modal layer."""

    def __init__(self) -> None:
        self.clicks = 0
        self.picked = False

    def surfaces(self):
        panel = column(
            [
                text(f" clicked {self.clicks} ", Style(fg=named("Green"), bold=True)),
                text(" + ", Style(reverse=True), on_click="increment", hover=Style(bold=True), tooltip="add one"),
                embed(uuid.UUID(int=42), 20, 3),
                canvas([op_text(0, 0, "drawn")], width=10, height=1),
                place([(2, 0, 6, 1, text("placed"))], height=1),
                virtual_list(100, 1, 10, lambda index: text(f"row {index}"), window=3, height=3),
            ]
        )
        menu = layer(
            column([text(" pick ", key="pick", on_activate="pick")]),
            "menu",
            anchor="Center",
            area="Viewport",
            modal=True,
        )
        return [
            surface("main", panel, layout=split("right", 20)),
            surface("popups", menu, on_key=lambda key: "close" if key == "esc" else None),
        ]

    def update(self, msg) -> None:
        if msg == "increment":
            self.clicks += 1
        elif msg == "pick":
            self.picked = True


class Links:
    """Text with links and styled underlines, in every element that paints."""

    def surfaces(self):
        return [
            surface(
                "main",
                column(
                    [
                        text("docs", Style(link="https://example.com/docs")),
                        spans([("typo", Style(underline_style="Curly", underline_color=named("Red")))]),
                        canvas(
                            [
                                op_text(0, 0, "two", Style(link="https://example.com/rows", link_id="a")),
                                op_text(0, 1, "rows", Style(link="https://example.com/rows", link_id="a")),
                            ],
                            width=10,
                            height=2,
                        ),
                        text("evil", Style(link="https://example.com/\x1b]0;owned\x07")),
                        text("script", Style(link="javascript:alert(1)")),
                    ]
                ),
                layout=split("right", 20),
            )
        ]

    def update(self, msg) -> None:
        pass


def fired(surface_name: str, name: str, **fields) -> bytes:
    """What an attach client sends when a handler fires."""
    return encode({"surface": surface_name, "input": Variant(name, fields=fields)})


def new_ui() -> DescribedUi:
    return DescribedUi(Counter(), "example.python-ui")


class DescriptionTests(unittest.TestCase):
    def test_frames_match_the_fixtures_rust_decodes(self) -> None:
        frames = {
            "description.bin": new_ui().description(),
            "links.bin": DescribedUi(Links(), "example.python-ui").description(),
            "click.bin": fired("main", "Click", id="/1"),
        }
        for name, frame in frames.items():
            path = FIXTURES / name
            if os.environ.get("BMUX_UPDATE_FIXTURES"):
                path.write_bytes(frame)
            self.assertEqual(frame, path.read_bytes(), name)

    def test_a_click_redescribes_the_ui(self) -> None:
        ui = new_ui()
        ui.description()
        changed = ui.input(fired("main", "Click", id="/1"))
        self.assertIsNotNone(changed)
        main = decode(changed)["surfaces"][0]["root"]["kind"]
        self.assertEqual(main.value[0]["kind"].fields["text"], " clicked 1 ")
        # Firing nothing the app handles changes nothing.
        self.assertIsNone(ui.input(fired("main", "Click", id="/0")))

    def test_handlers_are_found_by_surface(self) -> None:
        ui = new_ui()
        ui.description()
        ui.input(fired("popups", "Activate", id="pick"))
        self.assertTrue(ui.app.picked)
        # The same id in another surface is another element.
        self.assertIsNone(ui.message(decode(fired("main", "Activate", id="pick"))))
        self.assertEqual(ui.message(decode(fired("popups", "Key", id=None, key="esc"))), "close")

    def test_a_link_travels_once_and_unset_styles_send_nothing_new(self) -> None:
        nodes = decode(DescribedUi(Links(), "example.python-ui").description())["surfaces"][0]["root"]
        self.assertNotIn("links", nodes)
        docs, typo, rows = nodes["kind"].value[:3]
        self.assertEqual(docs["links"], [{"uri": "https://example.com/docs"}])
        self.assertNotIn("links", typo)
        self.assertTrue(typo["kind"].value[0]["style"]["underline"])
        self.assertEqual(rows["links"], [{"uri": "https://example.com/rows", "id": "a"}])
        plain = Style(underline=True).encoded()
        self.assertEqual(set(plain), {"fg", "bg", "bold", "underline", "italic", "reverse", "dim"})

    def test_unknown_options_are_refused(self) -> None:
        with self.assertRaises(TypeError):
            text("x", on_clik="typo")


if __name__ == "__main__":
    unittest.main()
