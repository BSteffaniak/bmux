#!/usr/bin/env python3
"""A counter panel on the right of the attach view, written with the Python
plugin UI SDK (`packages/plugin-ui-python`): a view of the state, an update
for each message, and the runtime does the rest."""

import pathlib
import sys

# The SDK next to this file (an installed plugin ships it), or the one in the
# bmux repository this example lives in.
_HERE = pathlib.Path(__file__).resolve().parent
if not (_HERE / "bmux_ui").is_dir():
    sys.path.insert(0, str(_HERE.parents[1] / "packages" / "plugin-ui-python"))

from bmux_ui import Style, column, named, run, split, text  # noqa: E402


class Counter:
    def __init__(self) -> None:
        self.clicks = 0

    def view(self):
        return column(
            [
                text(" Python UI ", Style(bold=True, fg=named("Cyan"))),
                text(f" clicked {self.clicks} times "),
                text(" [ + ] ", Style(reverse=True), on_click="increment"),
                text(" [ reset ] ", Style(dim=True), on_click="reset"),
            ]
        )

    def update(self, msg: str) -> None:
        self.clicks = 0 if msg == "reset" else self.clicks + 1


if __name__ == "__main__":
    run(Counter(), layout=split("right", 22))
