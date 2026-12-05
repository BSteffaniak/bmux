"""Attach UI for bmux plugins written in Python.

See ``bmux_ui.ui`` for the app model (``view``/``update``) and ``run``.
"""

from .ui import (
    Runtime,
    StreamedUi,
    Style,
    column,
    embed,
    named,
    rgb,
    row,
    run,
    spacer,
    split,
    text,
    token,
)

__all__ = [
    "Runtime",
    "StreamedUi",
    "Style",
    "column",
    "embed",
    "named",
    "rgb",
    "row",
    "run",
    "spacer",
    "split",
    "text",
    "token",
]
