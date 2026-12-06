"""Attach UI for bmux plugins written in Python.

See ``bmux_ui.ui`` for the app model (``view``/``update``) and ``run``.
"""

from .ui import (
    DescribedUi,
    Runtime,
    Style,
    column,
    embed,
    named,
    rgb,
    row,
    run,
    spacer,
    split,
    stack,
    terminal,
    text,
    token,
)

__all__ = [
    "DescribedUi",
    "Runtime",
    "Style",
    "column",
    "embed",
    "named",
    "rgb",
    "row",
    "run",
    "spacer",
    "split",
    "stack",
    "terminal",
    "text",
    "token",
]
