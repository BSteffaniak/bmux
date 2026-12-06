"""Declarative attach UI for Python plugins, in the shape of `bmux_plugin_ui`.

An app has a ``view()`` that returns elements and an ``update(msg)`` that
changes its state. The runtime paints the view, publishes the whole UI when
an attach client asks for it and only what changed otherwise, and turns
clicks on elements into the app's messages::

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
import unicodedata
import uuid
from dataclasses import dataclass, field
from typing import Any, Callable

from . import protocol
from .codec import I16, I32, U8, U16, U64, Some, Uuid, Variant, decode, encode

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
    kind: str
    content: str = ""
    style: Style = field(default_factory=Style)
    children: list[Element] = field(default_factory=list)
    on_click: Any = None
    # ``on_key(key) -> msg | None``: the element takes keyboard focus on a
    # click and gets the keys pressed while it has it.
    on_key: Callable[[str], Any] | None = None
    # ``on_scroll(delta) -> msg | None``: wheel steps over the element.
    on_scroll: Callable[[int], Any] | None = None
    key: str | None = None
    width: int | None = None
    height: int | None = None
    pane: uuid.UUID | None = None
    interactive: bool = False


Handlers = dict  # on_click, on_key and on_scroll, as given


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
    return Element(
        "text", content, style or Style(), on_click=on_click, on_key=on_key, on_scroll=on_scroll, key=key
    )


def row(
    children: list[Element],
    *,
    on_click: Any = None,
    on_key: Callable[[str], Any] | None = None,
    on_scroll: Callable[[int], Any] | None = None,
    key: str | None = None,
) -> Element:
    """Children left to right."""
    return Element(
        "row", children=children, on_click=on_click, on_key=on_key, on_scroll=on_scroll, key=key
    )


def column(
    children: list[Element],
    *,
    on_click: Any = None,
    on_key: Callable[[str], Any] | None = None,
    on_scroll: Callable[[int], Any] | None = None,
    key: str | None = None,
) -> Element:
    """Children top to bottom."""
    return Element(
        "column", children=children, on_click=on_click, on_key=on_key, on_scroll=on_scroll, key=key
    )


def spacer(width: int) -> Element:
    return Element("text", " " * width)


def embed(
    content: uuid.UUID | str,
    width: int,
    height: int,
    *,
    interactive: bool = False,
    key: str | None = None,
) -> Element:
    """Live terminal content (a pane's, by its id) shown in `width` x
    `height` cells: the host composes it as it composes panes. The content
    keeps its own size, so whoever runs it sizes it to the element. With
    ``interactive``, a click focuses it and keys reach it (its owner must share
    its input)."""
    pane = content if isinstance(content, uuid.UUID) else uuid.UUID(content)
    return Element("embed", key=key, width=width, height=height, pane=pane, interactive=interactive)


def text_width(value: str) -> int:
    return sum(2 if unicodedata.east_asian_width(char) in "WF" else 1 for char in value)


def _size(element: Element) -> tuple[int, int]:
    if element.kind == "text":
        return text_width(element.content), 1
    if element.kind == "embed":
        return element.width or 0, element.height or 0
    sizes = [_size(child) for child in element.children]
    if element.kind == "row":
        return sum(w for w, _ in sizes), max((h for _, h in sizes), default=0)
    return max((w for w, _ in sizes), default=0), sum(h for _, h in sizes)


@dataclass
class Painted:
    """Items keyed by element path (in paint order) and clickable regions."""

    items: list[tuple[str, Variant]] = field(default_factory=list)
    regions: list[tuple[str, tuple[int, int, int, int], Handlers]] = field(default_factory=list)


def _paint(element: Element, x: int, y: int, width: int, path: str, out: Painted) -> None:
    w, h = _size(element)
    handlers = {
        name: handler
        for name, handler in (
            ("click", element.on_click),
            ("key", element.on_key),
            ("scroll", element.on_scroll),
        )
        if handler is not None
    }
    if handlers:
        out.regions.append((path, (x, y, max(width, w), h), handlers))
    if element.kind == "embed":
        rect = {"x": U16(x), "y": U16(y), "w": U16(w), "h": U16(h)}
        fields = {"rect": rect, "content": Uuid(element.pane.bytes)}
        if element.interactive:
            fields["interactive"] = True
        out.items.append((f"{path}#embed", Variant("Embed", fields)))
        return
    if element.kind == "text":
        if element.content:
            run = Variant(
                "TextRun",
                fields={
                    "x": U16(x),
                    "y": U16(y),
                    "text": element.content,
                    "style": element.style.encoded(),
                },
            )
            out.items.append((f"{path}#0", Variant("Op", run)))
        return
    offset = 0
    for index, child in enumerate(element.children):
        child_path = f"{path}/{child.key if child.key is not None else index}"
        cw, ch = _size(child)
        if element.kind == "row":
            _paint(child, x + offset, y, cw, child_path, out)
            offset += cw
        else:
            _paint(child, x, y + offset, width, child_path, out)
            offset += ch


# ── Layout ─────────────────────────────────────────────────────────────────


def split(edge: str, cells: int, *, order: int = 0) -> dict:
    """A split of `cells` off the ``"left"``, ``"right"``, ``"top"`` or
    ``"bottom"`` edge of the attach view, for the UI's surface."""
    return {"edge": edge.capitalize(), "cells": cells, "order": order}


# ── The streamed runtime ───────────────────────────────────────────────────


class StreamedUi:
    """An app published as a presentation stream: frames to publish on
    ``<plugin id>/presentation-stream``."""

    def __init__(
        self, app: Any, plugin_id: str, surface: str, layout: dict, *, epoch: int | None = None
    ) -> None:
        self.app = app
        self.plugin_id = plugin_id
        self.surface = surface
        self.layout = layout
        # New each run, so clients that followed an earlier run start again.
        self.epoch = time.time_ns() if epoch is None else epoch
        self.sequence = 0
        self.items: dict[str, dict] = {}
        self.regions: list = []
        self.handlers: dict[str, Handlers] = {}
        # The space the host allocated, once it says (``allocation`` events).
        self.size: tuple[int, int] | None = None
        # Each embedded pane's size as last laid out.
        self.embed_sizes: dict[uuid.UUID, tuple[int, int]] = {}
        self.endpoint = {
            "capability": f"{plugin_id}.input",
            "interface_id": "presentation-input",
            "operation": "handle-input",
        }

    def _layout_id(self) -> dict:
        return {"owner_plugin_id": self.plugin_id, "local_id": self.surface}

    def _layouts(self) -> list:
        return [
            {
                "id": self._layout_id(),
                "order": I32(self.layout["order"]),
                "operation": Variant(
                    "Split",
                    fields={
                        "edge": Variant(self.layout["edge"]),
                        "extent": Variant("Cells", U16(self.layout["cells"])),
                    },
                ),
            }
        ]

    def _render(self) -> tuple[dict[str, dict], list]:
        painted = Painted()
        natural, _ = _size(view := self.app.view())
        width = self.size[0] if self.size else max(natural, self.layout["cells"])
        _paint(view, 0, 0, width, "", painted)
        # Embedded panes laid out at a new size: the app resizes what shows them.
        sizes = {
            uuid.UUID(bytes=item.value["content"].raw): (
                int(item.value["rect"]["w"]),
                int(item.value["rect"]["h"]),
            )
            for _, item in painted.items
            if item.name == "Embed"
        }
        resized = [(pane, size) for pane, size in sizes.items() if self.embed_sizes.get(pane) != size]
        self.embed_sizes = sizes
        on_resize = getattr(self.app, "embed_resized", None)
        messages = [on_resize(pane, *size) for pane, size in resized] if on_resize else []
        messages = [msg for msg in messages if msg is not None]
        if messages:
            for msg in messages:
                self.app.update(msg)
            return self._render()
        items = {
            f"{order:06}{key}": {
                "key": f"{order:06}{key}",
                "z": I16(0),
                "item": item,
            }
            for order, (key, item) in enumerate(painted.items)
        }
        self.handlers = {path or "/": handlers for path, _, handlers in painted.regions}
        regions = [
            {
                "local_id": path or "/",
                "rect": {"x": U16(x), "y": U16(y), "w": U16(w), "h": U16(h)},
                "focusable": "key" in handlers,
                "cursor": Variant("Pointer" if "click" in handlers else "Default"),
                "endpoint": Some(self.endpoint),
                "key": None,
            }
            for path, (x, y, w, h), handlers in painted.regions
        ]
        return items, regions

    def _frame(self, body: Variant) -> bytes:
        self.sequence += 1
        return encode({"epoch": U64(self.epoch), "sequence": U64(self.sequence), "body": body})

    def snapshot(self) -> bytes:
        """The whole UI: what a joining client starts from."""
        self.items, self.regions = self._render()
        revision = U64(self.sequence + 1)
        surface = {
            "id": {
                "owner_plugin_id": self.plugin_id,
                "local_id": self.surface,
                "retained_id": Uuid(
                    uuid.uuid5(uuid.NAMESPACE_URL, f"bmux:{self.plugin_id}/{self.surface}").bytes
                ),
            },
            "revision": revision,
            "target": Variant("Layout", self._layout_id()),
            "interactive_regions": self.regions,
            "accepts_input": True,
            "opaque": True,
            "items": list(self.items.values()),
        }
        return self._frame(
            Variant(
                "Snapshot",
                {
                    "revision": revision,
                    "layouts": self._layouts(),
                    "surfaces": [surface],
                    # Where the host sends the space it allocates.
                    "input": Some(self.endpoint),
                },
            )
        )

    def changes(self) -> bytes | None:
        """What changed since the last frame, or ``None``."""
        items, regions = self._render()
        changes = [Variant("Remove", key) for key in self.items if key not in items]
        changes += [Variant("Upsert", item) for key, item in items.items() if self.items.get(key) != item]
        regions_changed = regions != self.regions
        self.items, self.regions = items, regions
        if not changes and not regions_changed:
            return None
        patch = {
            "local_id": self.surface,
            "ops": None,
            "items": changes,
            "interactive_regions": Some(regions) if regions_changed else None,
            "metadata": None,
            "visible": None,
        }
        return self._frame(
            Variant(
                "Changes",
                fields={"layouts": None, "publication": {"changes": [Variant("Patch", patch)]}},
            )
        )

    def input(self, event: dict) -> tuple[dict, bytes | None]:
        """An input event the host forwarded: the ``AttachInputResult`` to
        answer with, and the frame to publish when the UI changed."""
        target = event.get("target") or {}
        region = target.get("region") if isinstance(target, dict) else None
        handlers = self.handlers.get(region, {})
        kind, phase = event.get("event_kind"), event.get("phase")
        allocation = event.get("allocation")
        msg = None
        if allocation:
            # The host gave the UI this space: draw at it.
            self.size = (allocation["w"], allocation["h"])
            result = {
                "consumed": True,
                "capture_pointer": False,
                "capture_keyboard": [],
                "release_capture": False,
                "dirty": False,
            }
            return result, self.changes()
        if kind == "pointer" and phase == "down":
            msg = handlers.get("click")
        elif kind == "pointer" and phase == "wheel" and "scroll" in handlers:
            msg = handlers["scroll"](event.get("wheel_delta", 0))
        elif kind == "key" and phase in ("press", "repeat") and event.get("key"):
            on_key = handlers.get("key") or getattr(self.app, "key", None)
            msg = on_key(event["key"]) if on_key else None
        result = {
            "consumed": msg is not None,
            "capture_pointer": False,
            "capture_keyboard": [],
            "release_capture": False,
            "dirty": False,
        }
        if msg is None:
            return result, None
        self.app.update(msg)
        return result, self.changes()


# ── The event loop ─────────────────────────────────────────────────────────


class Runtime:
    """A long-running process plugin showing one app. Run it with
    ``process_persistent_worker = true`` in the plugin's manifest."""

    ACTIVATE = "bmux_plugin_activate_v1"

    def __init__(self, app: Any, layout: dict, *, surface: str = "main") -> None:
        self.plugin_id = os.environ.get("BMUX_PLUGIN_ID", "example.python-ui")
        self.ui = StreamedUi(app, self.plugin_id, surface, layout)
        self.stream_kind = f"{self.plugin_id}/presentation-stream"
        self._stdout = sys.stdout.buffer
        self._lock = threading.Lock()

    def _publish(self, frame: bytes | None) -> None:
        if frame is not None:
            self._write(protocol.publish(self.stream_kind, frame))

    def _write(self, payload: bytes) -> None:
        with self._lock:
            protocol.write_frame(self._stdout, payload)

    def update(self, change: Callable[[Any], None]) -> None:
        """Change the app from another thread (a timer, data arriving) and
        publish what changed."""
        with self._lock:
            change(self.ui.app)
            frame = self.ui.changes()
        self._publish(frame)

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
                    frame = self.ui.snapshot()
                self._publish(frame)
            self._write(protocol.lifecycle_response(invocation_id))
        elif name == "Event":
            kind = fields.get("event", {}).get("kind", "")
            if kind == f"{self.stream_kind}/resync":
                with self._lock:
                    frame = self.ui.snapshot()
                self._publish(frame)
            self._write(protocol.event_response(invocation_id))
        elif name == "Service":
            request = fields["context"]["request"]
            event = decode(request["payload"])
            with self._lock:
                result, frame = self.ui.input(event)
            self._publish(frame)
            self._write(protocol.service_response(invocation_id, encode(result)))
        else:
            self._write(protocol.command_response(invocation_id))


def run(app: Any, *, layout: dict, surface: str = "main") -> None:
    """Serve `app` as this plugin's attach UI until the host stops it."""
    raise SystemExit(Runtime(app, layout, surface=surface).serve())
