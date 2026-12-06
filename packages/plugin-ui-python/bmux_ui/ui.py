"""Declarative attach UI for Python plugins, in the shape of `bmux_plugin_ui`.

An app has a ``view()`` that returns elements and an ``update(msg)`` that
changes its state. The runtime describes the view to attach clients, which lay
it out, paint it and take its input with the Rust runtime (`bmux_plugin_ui`'s
``described`` module: the element set is defined there, once); handlers that
fire come back here as the app's messages::

    class Counter:
        def __init__(self):
            self.clicks = 0

        def view(self):
            return column([
                text(f" clicked {self.clicks} times ", Style(bold=True)),
                text(" reset ", Style(reverse=True), on_click="reset"),
            ], on_click="increment")

        def update(self, msg):
            self.clicks = 0 if msg == "reset" else self.clicks + 1

    run(Counter(), layout=split("right", 24))
"""

from __future__ import annotations

import os
import sys
import threading
import time
import uuid
from dataclasses import dataclass
from typing import Any, Callable

from . import protocol
from .codec import I32, U8, U16, Some, Uuid, Variant, decode, encode

# ── Styles and colors ──────────────────────────────────────────────────────


def named(color: str) -> Variant:
    """A named terminal color: ``"Red"``, ``"BrightBlue"``, ..."""
    return Variant("Named", Variant(color))


def rgb(r: int, g: int, b: int) -> Variant:
    return Variant("Rgb", fields={"r": U8(r), "g": U8(g), "b": U8(b)})


def token(role: str) -> Variant:
    """A role in the host's theme (``"Accent"``, ``"Muted"``, ...): the host
    resolves it, so a theme change needs no republish."""
    return Variant("Token", Variant(role))


@dataclass(frozen=True)
class Style:
    fg: Variant | None = None
    bg: Variant | None = None
    bold: bool = False
    underline: bool = False
    italic: bool = False
    reverse: bool = False
    dim: bool = False

    def encoded(self) -> dict:
        return {
            "fg": None if self.fg is None else Some(self.fg),
            "bg": None if self.bg is None else Some(self.bg),
            "bold": self.bold,
            "underline": self.underline,
            "italic": self.italic,
            "reverse": self.reverse,
            "dim": self.dim,
        }


# ── Elements ───────────────────────────────────────────────────────────────


@dataclass
class Element:
    """One element: its kind's fields (``kind`` is a ``NodeKind`` variant of
    ``bmux_plugin_ui::described``), sizes and handlers."""

    kind: Variant
    on_click: Any = None
    # ``on_key(key) -> msg | None``: the element takes keyboard focus on a
    # click and gets the keys pressed while it has it.
    on_key: Callable[[str], Any] | None = None
    # ``on_scroll(delta) -> msg | None``: wheel steps over the element.
    on_scroll: Callable[[int], Any] | None = None
    key: str | None = None
    width: int | str | None = None
    height: int | str | None = None
    padding: tuple[int, int, int, int] | None = None
    background: Style | None = None


def text(
    content: str,
    style: Style | None = None,
    *,
    on_click: Any = None,
    on_key: Callable[[str], Any] | None = None,
    on_scroll: Callable[[int], Any] | None = None,
    key: str | None = None,
) -> Element:
    """One line of text; with ``on_click``, clicking it sends that message."""
    kind = Variant("Text", fields={"text": content, "style": (style or Style()).encoded()})
    return Element(kind, on_click=on_click, on_key=on_key, on_scroll=on_scroll, key=key)


def _container(name: str, children: list[Element], **handlers: Any) -> Element:
    return Element(Variant(name, children), **handlers)


def row(children: list[Element], **handlers: Any) -> Element:
    """Children left to right. Takes ``on_click``, ``on_key``, ``on_scroll``,
    ``key``, ``width``, ``height``, ``padding`` and ``background``."""
    return _container("Row", children, **handlers)


def column(children: list[Element], **handlers: Any) -> Element:
    """Children top to bottom (the same options as ``row``)."""
    return _container("Column", children, **handlers)


def stack(children: list[Element], **handlers: Any) -> Element:
    """Children over each other, later ones on top."""
    return _container("Stack", children, **handlers)


def spacer(width: int | str = "fill") -> Element:
    """Empty space: ``width`` cells, or a share of what is left (``"fill"``)."""
    return Element(Variant("Empty"), width=width)


def embed(
    content: uuid.UUID | str,
    width: int | str,
    height: int | str,
    *,
    interactive: bool = False,
    key: str | None = None,
) -> Element:
    """Live terminal content (a pane's, by its id) shown in `width` x
    `height` cells: the host composes it as it composes panes. The content
    keeps its own size, so whoever runs it sizes it to the element. With
    ``interactive``, a click focuses it and keys reach it (its owner must share
    its input)."""
    return _embed(content, "Pane", width, height, interactive, key)


def terminal(
    content: uuid.UUID | str,
    width: int | str,
    height: int | str,
    *,
    interactive: bool = False,
    key: str | None = None,
) -> Element:
    """A terminal this plugin drives itself: write its output with
    ``Runtime.write_terminal(content, data)`` and the host emulates it, as it
    does panes. With ``interactive``, keys typed into it reach the app's
    ``terminal_input(content, data)``."""
    return _embed(content, "Output", width, height, interactive, key)


def _embed(content, source, width, height, interactive, key) -> Element:
    content = content if isinstance(content, uuid.UUID) else uuid.UUID(content)
    kind = Variant(
        "Embed",
        fields={"content": Uuid(content.bytes), "interactive": interactive, "source": Variant(source)},
    )
    return Element(kind, key=key, width=width, height=height)


# ── Describing a view ──────────────────────────────────────────────────────


def _size(size: int | str | None) -> Any:
    if size is None:
        return None
    if size == "fill":
        return Some(Variant("Fill"))
    return Some(Variant("Cells", U16(size)))


def _node(element: Element, path: str, handlers: dict[str, dict]) -> dict:
    """``element`` as a ``Node``; its handlers are kept in ``handlers`` under
    the node's id (its key, or its path in the view)."""
    kind = element.kind
    if kind.name in ("Row", "Column", "Stack"):
        kind = Variant(
            kind.name,
            [
                _node(child, f"{path}/{child.key if child.key is not None else index}", handlers)
                for index, child in enumerate(kind.value)
            ],
        )
    node_id = element.key if element.key is not None else (path or "/")
    own = {
        name: handler
        for name, handler in (
            ("click", element.on_click),
            ("key", element.on_key),
            ("scroll", element.on_scroll),
        )
        if handler is not None
    }
    if own:
        handlers[node_id] = own
    padding = element.padding
    return {
        "kind": kind,
        "id": Some(node_id) if own or element.key is not None else None,
        "width": _size(element.width),
        "height": _size(element.height),
        "padding": None
        if padding is None
        else Some(dict(zip(("top", "right", "bottom", "left"), map(U16, padding)))),
        "background": None if element.background is None else Some(element.background.encoded()),
        "click": "click" in own,
        "keys": "key" in own,
        "scroll": "scroll" in own,
    }


def split(edge: str, cells: int, *, order: int = 0) -> dict:
    """A split of `cells` off the ``"left"``, ``"right"``, ``"top"`` or
    ``"bottom"`` edge of the attach view, for the UI's surface."""
    return {"edge": edge.capitalize(), "cells": cells, "order": order}


class DescribedUi:
    """An app described to attach clients: ``Description`` frames to publish
    on ``<plugin id>/ui``, and the handler firings they send back."""

    def __init__(self, app: Any, plugin_id: str, surface: str, layout: dict) -> None:
        self.app = app
        self.plugin_id = plugin_id
        self.surface = surface
        self.layout = layout
        self.handlers: dict[str, dict] = {}
        self.sent: bytes | None = None

    def _layout(self) -> dict:
        return {
            "id": {"owner_plugin_id": self.plugin_id, "local_id": self.surface},
            "order": I32(self.layout["order"]),
            "operation": Variant(
                "Split",
                fields={
                    "edge": Variant(self.layout["edge"]),
                    "extent": Variant("Cells", U16(self.layout["cells"])),
                },
            ),
        }

    def description(self) -> bytes:
        """The whole UI, as it is now."""
        handlers: dict[str, dict] = {}
        root = _node(self.app.view(), "", handlers)
        self.handlers = handlers
        self.sent = encode(
            {"layout": self._layout(), "root": root, "keys": hasattr(self.app, "key")}
        )
        return self.sent

    def changed(self) -> bytes | None:
        """The UI if it changed since it was last described, or ``None``."""
        previous = self.sent
        current = self.description()
        return None if current == previous else current

    def message(self, fired: Variant) -> Any:
        """The app's message for a handler firing (a ``DescribedInput``)."""
        fields = fired.fields or {}
        handlers = self.handlers.get(fields.get("id") or "", {})
        if fired.name == "Click":
            return handlers.get("click")
        if fired.name == "Key":
            on_key = handlers.get("key") or getattr(self.app, "key", None)
            return on_key(fields["key"]) if on_key else None
        if fired.name == "Scroll":
            on_scroll = handlers.get("scroll")
            return on_scroll(fields["delta"]) if on_scroll else None
        if fired.name == "EmbedResized":
            on_resize = getattr(self.app, "embed_resized", None)
            content = uuid.UUID(bytes=bytes(fields["content"]))
            return on_resize(content, fields["width"], fields["height"]) if on_resize else None
        return None

    def input(self, payload: bytes) -> bytes | None:
        """A handler firing an attach client sent: the description to publish
        when the app changed."""
        msg = self.message(decode(payload))
        if msg is None:
            return None
        self.app.update(msg)
        return self.changed()


# ── The event loop ─────────────────────────────────────────────────────────


class Runtime:
    """A long-running process plugin showing one app. Run it with
    ``process_persistent_worker = true`` in the plugin's manifest."""

    ACTIVATE = "bmux_plugin_activate_v1"

    def __init__(self, app: Any, layout: dict, *, surface: str = "main") -> None:
        self.plugin_id = os.environ.get("BMUX_PLUGIN_ID", "example.python-ui")
        self.ui = DescribedUi(app, self.plugin_id, surface, layout)
        self.stream_kind = f"{self.plugin_id}/ui"
        self.terminal_kind = f"{self.plugin_id}/terminal-output"
        self._stdout = sys.stdout.buffer
        self._lock = threading.Lock()

    def _publish(self, kind: str, frame: bytes | None) -> None:
        if frame is not None:
            self._write(protocol.publish(kind, frame))

    def _write(self, payload: bytes) -> None:
        with self._lock:
            protocol.write_frame(self._stdout, payload)

    def update(self, change: Callable[[Any], None]) -> None:
        """Change the app from another thread (a timer, data arriving) and
        publish the UI if it changed."""
        with self._lock:
            change(self.ui.app)
            frame = self.ui.changed()
        self._publish(self.stream_kind, frame)

    def write_terminal(self, content: uuid.UUID, data: bytes) -> None:
        """Output for the ``terminal(content, ...)`` this plugin drives: what
        its program would write to a tty. Publish ``terminal-output``."""
        frame = encode({"content": Uuid(content.bytes), "data": data})
        self._publish(self.terminal_kind, frame)

    def serve(self) -> int:
        stdin = sys.stdin.buffer
        while (payload := protocol.read_frame(stdin)) is not None:
            request = protocol.decode_request(payload)
            fields = request.fields or {}
            invocation_id = fields.get("invocation_id", "")
            try:
                self._handle(request.name, fields, invocation_id)
            except Exception as error:  # noqa: BLE001 - report every failure to the host
                protocol.log(f"{self.plugin_id}: {error!r}")
                self._write(protocol.error_response(invocation_id, str(error)))
        return 0

    def _handle(self, name: str, fields: dict, invocation_id: str) -> None:
        if name == "Lifecycle":
            if fields.get("symbol") == self.ACTIVATE:
                with self._lock:
                    frame = self.ui.description()
                self._publish(self.stream_kind, frame)
            self._write(protocol.lifecycle_response(invocation_id))
        elif name == "Event":
            event = fields.get("event", {})
            kind = event.get("kind", "")
            if kind == f"{self.stream_kind}/resync":
                with self._lock:
                    frame = self.ui.description()
                self._publish(self.stream_kind, frame)
            elif kind == f"{self.stream_kind}/input":
                with self._lock:
                    frame = self.ui.input(bytes(event.get("payload") or []))
                self._publish(self.stream_kind, frame)
            elif kind == f"{self.terminal_kind}/resync":
                redraw = getattr(self.ui.app, "redraw_terminals", None)
                if redraw:
                    redraw(self)
            elif kind == f"{self.terminal_kind}/input":
                typed = decode(bytes(event.get("payload") or []))
                on_input = getattr(self.ui.app, "terminal_input", None)
                if on_input:
                    on_input(uuid.UUID(bytes=bytes(typed["content"])), bytes(typed["data"]))
            self._write(protocol.event_response(invocation_id))
        else:
            self._write(protocol.command_response(invocation_id))


def run(app: Any, *, layout: dict, surface: str = "main") -> None:
    """Serve `app` as this plugin's attach UI until the host stops it."""
    raise SystemExit(Runtime(app, layout, surface=surface).serve())
