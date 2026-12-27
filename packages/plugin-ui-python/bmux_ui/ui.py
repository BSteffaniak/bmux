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

An app showing more than one surface (a panel and a popup, say) has a
``surfaces()`` that returns ``surface(name, element, layout=...)`` values
instead of a ``view()``.
"""

from __future__ import annotations

import os
import sys
import threading
import uuid
from dataclasses import dataclass, field
from typing import Any, Callable

from . import protocol
from .codec import I16, I32, U8, U16, U32, U64, Some, Uuid, Variant, decode, encode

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


class _EncodedStyle(dict):
    """A ``RenderStyle``, and the link its ``link`` key names: the element that
    paints with it carries that link once (``Node.links``)."""

    target: tuple[str, str | None] | None = None


def _link_key(uri: str, link_id: str | None) -> int:
    """The key styles name a link by (``bmux_presentation_scene``'s
    ``RenderLinkKey``: 32-bit FNV-1a, 0 becoming 1)."""
    marker = b"\0" if link_id is None else b"\1" + link_id.encode()
    value = 0x811C9DC5
    for byte in marker + b"\xff" + uri.encode():
        value = ((value ^ byte) * 0x01000193) & 0xFFFFFFFF
    return value or 1


@dataclass(frozen=True)
class Style:
    """How cells look.

    ``underline_style`` is ``"Double"``, ``"Curly"``, ``"Dotted"`` or
    ``"Dashed"``, and ``underline_color`` a color; either underlines the text.
    ``link`` makes the text a hyperlink to a URI: ``http``, ``https``,
    ``mailto`` or ``file``, at most 2083 bytes, without control characters
    (the host shows any other one as plain text). Parts of one link in several
    places share a ``link_id``. A terminal without these shows a plain
    underline, and the link's text. A ``hover`` (or other state) style can
    change the underline, not the link."""

    fg: Variant | None = None
    bg: Variant | None = None
    bold: bool = False
    underline: bool = False
    italic: bool = False
    reverse: bool = False
    dim: bool = False
    underline_style: str | None = None
    underline_color: Variant | None = None
    link: str | None = None
    link_id: str | None = None

    def _underlined(self) -> bool:
        return self.underline or self.underline_style is not None or self.underline_color is not None

    def _underline(self) -> dict:
        """The underline's kind and color, left out while unset: a host older
        than them reads the same bytes as ever."""
        fields = {}
        if self.underline_style is not None:
            fields["underline_style"] = Some(Variant(self.underline_style))
        if self.underline_color is not None:
            fields["underline_color"] = Some(self.underline_color)
        return fields

    def encoded(self) -> dict:
        style = _EncodedStyle({
            "fg": None if self.fg is None else Some(self.fg),
            "bg": None if self.bg is None else Some(self.bg),
            "bold": self.bold,
            "underline": self._underlined(),
            "italic": self.italic,
            "reverse": self.reverse,
            "dim": self.dim,
            **self._underline(),
        })
        if self.link:
            style.target = (self.link, self.link_id or None)
            style["link"] = Some(U32(_link_key(*style.target)))
        return style

    def patch(self) -> dict:
        """This style as a change to another: its colors and the attributes it
        turns on."""
        flag = lambda on: Some(True) if on else None  # noqa: E731
        return {
            "fg": None if self.fg is None else Some(self.fg),
            "bg": None if self.bg is None else Some(self.bg),
            "bold": flag(self.bold),
            "underline": flag(self._underlined()),
            "italic": flag(self.italic),
            "reverse": flag(self.reverse),
            "dim": flag(self.dim),
            "strikethrough": None,
            **self._underline(),
        }


def state(patch: Style, *, only: Style | None = None) -> dict:
    """How painting changes while an element is hovered, pressed or focused:
    text and fills styled ``only`` (any, without it) take ``patch``."""
    return {"only": None if only is None else Some(only.encoded()), "patch": patch.patch()}


# ── Elements ───────────────────────────────────────────────────────────────

# Element options every constructor takes (``**options``):
#
# - ``key``: a stable identity (and the id its handlers fire with);
#   otherwise its place in the view names it.
# - ``width``, ``height``: cells, or ``"fill"`` for a share of what is left.
# - ``padding``: ``(top, right, bottom, left)``; ``background``: a ``Style``.
# - Handlers: ``on_click``, ``on_activate`` (a button's press-and-release),
#   ``on_double_click``, ``on_right_click`` and ``on_focus_lost`` are
#   messages; ``on_key(key)``, ``on_scroll(delta)``, ``on_paste(text)`` and
#   ``on_pointer(event)`` return one (or ``None``). ``event`` is a dict with
#   ``phase``, ``button``, ``x``, ``y`` (in the element) and ``clicks``.
# - ``focusable``, ``focus_on_hover``; ``hover``, ``pressed``, ``focused``:
#   a ``Style`` (or a list of ``state(...)``) the host paints in that state;
#   ``tooltip``; ``cursor`` (``"Pointer"``, ``"Text"``, ...); ``role``;
#   ``caret``: ``(x, y)``, where the terminal cursor shows while it has focus.

_MESSAGES = {
    "on_click": "Click",
    "on_activate": "Activate",
    "on_double_click": "DoubleClick",
    "on_right_click": "RightClick",
    "on_focus_lost": "FocusLost",
}
_CALLBACKS = {"on_key": "Key", "on_scroll": "Scroll", "on_paste": "Paste", "on_pointer": "Pointer"}


@dataclass
class Element:
    """One element: its kind (a ``NodeKind`` variant of
    ``bmux_plugin_ui::described``) and its options."""

    kind: Variant
    options: dict = field(default_factory=dict)

    @property
    def key(self) -> str | None:
        return self.options.get("key")


def _element(kind: Variant, options: dict) -> Element:
    unknown = set(options) - _OPTIONS
    if unknown:
        raise TypeError(f"unknown element options: {sorted(unknown)}")
    return Element(kind, options)


_OPTIONS = {
    "key", "width", "height", "padding", "background", "focusable", "focus_on_hover",
    "hover", "pressed", "focused", "tooltip", "cursor", "role", "caret",
    *_MESSAGES, *_CALLBACKS,
}  # fmt: skip


def text(content: str, style: Style | None = None, **options: Any) -> Element:
    """One line of text in one style."""
    kind = Variant("Text", fields={"text": content, "style": (style or Style()).encoded()})
    return _element(kind, options)


def spans(parts: list[tuple[str, Style]], **options: Any) -> Element:
    """One line of differently styled parts."""
    encoded = [{"text": part, "style": style.encoded()} for part, style in parts]
    return _element(Variant("Spans", encoded), options)


def row(children: list[Element], **options: Any) -> Element:
    """Children left to right."""
    return _element(Variant("Row", children), options)


def column(children: list[Element], **options: Any) -> Element:
    """Children top to bottom."""
    return _element(Variant("Column", children), options)


def stack(children: list[Element], **options: Any) -> Element:
    """Children over each other, later ones on top."""
    return _element(Variant("Stack", children), options)


def spacer(width: int | str = "fill", **options: Any) -> Element:
    """Empty space: ``width`` cells, or a share of what is left (``"fill"``)."""
    return _element(Variant("Empty"), {"width": width, **options})


def canvas(ops: list[Variant], **options: Any) -> Element:
    """Custom drawing in the element's own cells: ``op_text``, ``op_fill`` and
    ``op_clear`` operations, clipped to the element."""
    return _element(Variant("Canvas", ops), options)


def place(children: list[tuple[int, int, int, int, Element]], **options: Any) -> Element:
    """Children at fixed cells ``(x, y, width, height, child)`` of the element."""
    placed = [{"rect": _rect(x, y, w, h), "node": child} for x, y, w, h, child in children]
    return _element(Variant("Place", placed), options)


def layer(
    child: Element,
    key: str,
    *,
    anchor: str = "Center",
    area: str = "Remaining",
    margin: tuple[int, int, int, int] = (0, 0, 0, 0),
    attach_to: str | None = None,
    side: str = "Below",
    align: str = "Start",
    flip: bool = True,
    size: tuple[int, int] | None = None,
    z: int = 100,
    level: int = 0,
    modal: bool = False,
    opaque: bool = True,
    **options: Any,
) -> Element:
    """``child`` shown as its own surface over the others: a menu, a popover,
    a modal dialog. It takes no space where it appears in the view.

    It is anchored in an area of the terminal (``anchor``: ``"TopLeft"`` ...
    ``"BottomRight"``, ``"Center"``; ``area``: ``"Remaining"``, the space
    layouts leave, or ``"Viewport"``), or beside the element whose key is
    ``attach_to`` in the same surface (``side``: ``"Above"``, ``"Below"``,
    ``"Left"``, ``"Right"``; ``align``: ``"Start"``, ``"Center"``, ``"End"``;
    ``flip`` to the other side when it does not fit). A ``modal`` layer takes
    all input while it shows."""
    if attach_to is not None:
        placement = Variant(
            "Attached",
            fields={"region": attach_to, "side": Variant(side), "align": Variant(align), "flip": flip},
        )
    else:
        top, right, bottom, left = margin
        placement = Variant(
            "Anchored",
            fields={
                "area": Variant(area),
                "anchor": Variant(anchor),
                "margin": {"top": U16(top), "right": U16(right), "bottom": U16(bottom), "left": U16(left)},
            },
        )
    spec = {
        "key": key,
        "size": None if size is None else Some([U16(size[0]), U16(size[1])]),
        "placement": placement,
        "layer": I16(level),
        "z": I32(z),
        "opaque": opaque,
        "modal": modal,
    }
    return _element(Variant("Layer", fields={"layer": spec, "child": child}), options)


def virtual_list(
    count: int,
    row_height: int,
    offset: int,
    build: Callable[[int], Element],
    *,
    window: int = 100,
    **options: Any,
) -> Element:
    """``count`` rows of ``row_height`` cells scrolled down ``offset`` rows.
    ``build(index)`` runs only for the ``window`` rows from ``offset`` (make it
    at least as many as can show), so a list of any length costs what those
    rows cost."""
    rows = [build(index) for index in range(offset, min(count, offset + window))]
    kind = Variant(
        "VirtualList",
        fields={"count": U64(count), "row_height": U16(row_height), "offset": U64(offset), "rows": rows},
    )
    return _element(kind, options)


def embed(
    content: uuid.UUID | str,
    width: int | str,
    height: int | str,
    *,
    interactive: bool = False,
    **options: Any,
) -> Element:
    """Live terminal content (a pane's, by its id) shown in `width` x
    `height` cells: the host composes it as it composes panes. The content
    keeps its own size, so whoever runs it sizes it to the element. With
    ``interactive``, a click focuses it and keys reach it (its owner must share
    its input)."""
    return _embed(content, "Pane", width, height, interactive, options)


def terminal(
    content: uuid.UUID | str,
    width: int | str,
    height: int | str,
    *,
    interactive: bool = False,
    **options: Any,
) -> Element:
    """A terminal this plugin drives itself: write its output with
    ``Runtime.write_terminal(content, data)`` and the host emulates it, as it
    does panes. With ``interactive``, keys typed into it reach the app's
    ``terminal_input(content, data)``."""
    return _embed(content, "Output", width, height, interactive, options)


def _embed(content, source, width, height, interactive, options) -> Element:
    content = content if isinstance(content, uuid.UUID) else uuid.UUID(content)
    kind = Variant(
        "Embed",
        fields={"content": Uuid(content.bytes), "interactive": interactive, "source": Variant(source)},
    )
    return _element(kind, {"width": width, "height": height, **options})


# ── Drawing operations (for ``canvas``) ────────────────────────────────────


def _rect(x: int, y: int, w: int, h: int) -> dict:
    return {"x": U16(x), "y": U16(y), "w": U16(w), "h": U16(h)}


def op_text(x: int, y: int, content: str, style: Style | None = None) -> Variant:
    """Text at cell (x, y)."""
    fields = {"x": U16(x), "y": U16(y), "text": content, "style": (style or Style()).encoded()}
    return Variant("TextRun", fields=fields)


def op_fill(x: int, y: int, w: int, h: int, char: str = " ", style: Style | None = None) -> Variant:
    """A rectangle filled with ``char``."""
    fields = {"rect": _rect(x, y, w, h), "ch": char, "style": (style or Style()).encoded()}
    return Variant("FillRect", fields=fields)


def op_clear(x: int, y: int, w: int, h: int, style: Style | None = None) -> Variant:
    """A rectangle cleared to spaces in ``style``."""
    return Variant("ClearRect", fields={"rect": _rect(x, y, w, h), "style": (style or Style()).encoded()})


# ── Surfaces and describing them ───────────────────────────────────────────


def split(edge: str, cells: int, *, order: int = 0) -> dict:
    """A split of `cells` off the ``"left"``, ``"right"``, ``"top"`` or
    ``"bottom"`` edge of the attach view, for a surface."""
    return {"edge": edge.capitalize(), "cells": cells, "order": order}


@dataclass
class Surface:
    name: str
    root: Element
    layout: dict | None = None
    on_key: Callable[[str], Any] | None = None
    on_paste: Callable[[str], Any] | None = None


def surface(
    name: str,
    root: Element,
    *,
    layout: dict | None = None,
    on_key: Callable[[str], Any] | None = None,
    on_paste: Callable[[str], Any] | None = None,
) -> Surface:
    """One of the app's surfaces. With a ``layout`` (``split(...)``) it takes
    that space; without one only its layers show (a plugin showing only a
    popup or toasts). ``on_key``/``on_paste`` take what no focused element
    does."""
    return Surface(name, root, layout, on_key, on_paste)


def _size(size: int | str | None) -> Any:
    if size is None:
        return None
    if size == "fill":
        return Some(Variant("Fill"))
    return Some(Variant("Cells", U16(size)))


def _states(value: Any) -> list:
    if value is None:
        return []
    if isinstance(value, Style):
        return [state(value)]
    return list(value)


def _links(value: Any) -> dict[tuple[str, str | None], None]:
    """The links the styles in ``value`` name, each once, in order."""
    if isinstance(value, _EncodedStyle):
        return {} if value.target is None else {value.target: None}
    if isinstance(value, Variant):
        return _links([value.value, value.fields])
    if isinstance(value, dict):
        value = list(value.values())
    found: dict[tuple[str, str | None], None] = {}
    if isinstance(value, list):
        for part in value:
            found.update(_links(part))
    return found


def _node(element: Element, path: str, handlers: dict[str, dict]) -> dict:
    """``element`` as a ``Node``; its handlers are kept in ``handlers`` under
    the node's id (its key, or its path in the view)."""
    kind = element.kind
    # A container's children carry their own.
    painted = kind if kind.name in ("Text", "Spans", "Canvas") else None
    child_path = lambda child, index: f"{path}/{child.key if child.key is not None else index}"  # noqa: E731
    if kind.name in ("Row", "Column", "Stack"):
        kind = Variant(
            kind.name, [_node(child, child_path(child, i), handlers) for i, child in enumerate(kind.value)]
        )
    elif kind.name == "Place":
        kind = Variant(
            "Place",
            [
                {"rect": placed["rect"], "node": _node(placed["node"], child_path(placed["node"], i), handlers)}
                for i, placed in enumerate(kind.value)
            ],
        )
    elif kind.name == "Layer":
        child = kind.fields["child"]
        kind = Variant(
            "Layer",
            fields={"layer": kind.fields["layer"], "child": _node(child, child_path(child, 0), handlers)},
        )
    elif kind.name == "VirtualList":
        offset = int(kind.fields["offset"])
        rows = [
            _node(child, child_path(child, offset + i), handlers)
            for i, child in enumerate(kind.fields["rows"])
        ]
        kind = Variant("VirtualList", fields={**kind.fields, "rows": rows})
    options = element.options
    node_id = options.get("key") if options.get("key") is not None else (path or "/")
    own = {name: options[name] for name in (*_MESSAGES, *_CALLBACKS) if options.get(name) is not None}
    if own:
        handlers[node_id] = own
    styled = any(options.get(name) for name in ("hover", "pressed", "focused", "tooltip", "cursor"))
    named = own or styled or options.get("focusable") or options.get("focus_on_hover")
    padding = options.get("padding")
    caret = options.get("caret")
    background = options.get("background")
    cursor = options.get("cursor")
    encoded_background = None if background is None else background.encoded()
    links = [
        {"uri": uri} if link_id is None else {"uri": uri, "id": Some(link_id)}
        for uri, link_id in _links([painted, encoded_background])
    ]
    return {
        "kind": kind,
        "id": Some(node_id) if named or options.get("key") is not None else None,
        "width": _size(options.get("width")),
        "height": _size(options.get("height")),
        "padding": None
        if padding is None
        else Some(dict(zip(("top", "right", "bottom", "left"), map(U16, padding)))),
        "background": None if background is None else Some(encoded_background),
        "handlers": [Variant(_MESSAGES.get(name) or _CALLBACKS[name]) for name in own],
        "focusable": bool(options.get("focusable")),
        "focus_on_hover": bool(options.get("focus_on_hover")),
        "hover": _states(options.get("hover")),
        "pressed": _states(options.get("pressed")),
        "focused": _states(options.get("focused")),
        "tooltip": None if options.get("tooltip") is None else Some(options["tooltip"]),
        "cursor": None if cursor is None else Some(Variant(cursor)),
        "role": None if options.get("role") is None else Some(options["role"]),
        "caret": None if caret is None else Some([U16(caret[0]), U16(caret[1])]),
        **({"links": links} if links else {}),
    }


def _layout(plugin_id: str, name: str, layout: dict) -> dict:
    return {
        "id": {"owner_plugin_id": plugin_id, "local_id": name},
        "order": I32(layout["order"]),
        "operation": Variant(
            "Split",
            fields={
                "edge": Variant(layout["edge"]),
                "extent": Variant("Cells", U16(layout["cells"])),
            },
        ),
    }


class DescribedUi:
    """An app described to attach clients: ``Description`` frames to publish
    on ``<plugin id>/ui``, and the handler firings they send back."""

    def __init__(self, app: Any, plugin_id: str, surface: str = "main", layout: dict | None = None) -> None:
        self.app = app
        self.plugin_id = plugin_id
        self.surface = surface
        self.layout = layout
        # Per surface: element id to its handlers, and the surface itself.
        self.handlers: dict[str, dict[str, dict]] = {}
        self.surfaces: dict[str, Surface] = {}
        self.sent: bytes | None = None

    def _surfaces(self) -> list[Surface]:
        if hasattr(self.app, "surfaces"):
            return list(self.app.surfaces())
        return [
            Surface(
                self.surface,
                self.app.view(),
                self.layout,
                getattr(self.app, "key", None),
                getattr(self.app, "paste", None),
            )
        ]

    def description(self) -> bytes:
        """The whole UI, as it is now."""
        described = []
        self.handlers, self.surfaces = {}, {}
        for shown in self._surfaces():
            handlers: dict[str, dict] = {}
            root = _node(shown.root, "", handlers)
            self.handlers[shown.name] = handlers
            self.surfaces[shown.name] = shown
            described.append(
                {
                    "name": shown.name,
                    "layout": None
                    if shown.layout is None
                    else Some(_layout(self.plugin_id, shown.name, shown.layout)),
                    "root": root,
                    "keys": shown.on_key is not None,
                    "paste": shown.on_paste is not None,
                }
            )
        self.sent = encode({"surfaces": described})
        return self.sent

    def changed(self) -> bytes | None:
        """The UI if it changed since it was last described, or ``None``."""
        previous = self.sent
        current = self.description()
        return None if current == previous else current

    def message(self, fired: dict) -> Any:
        """The app's message for a handler firing (a ``Fired``)."""
        name = fired["surface"]
        surface = self.surfaces.get(name)
        input_ = fired["input"]
        fields = input_.fields or {}
        handlers = self.handlers.get(name, {}).get(fields.get("id") or "", {})
        kind = input_.name
        if kind in _MESSAGES.values():
            option = next(option for option, variant in _MESSAGES.items() if variant == kind)
            return handlers.get(option)
        if kind == "Key":
            on_key = handlers.get("on_key") or (surface.on_key if surface else None)
            return on_key(fields["key"]) if on_key else None
        if kind == "Paste":
            on_paste = handlers.get("on_paste") or (surface.on_paste if surface else None)
            return on_paste(fields["text"]) if on_paste else None
        if kind == "Scroll":
            on_scroll = handlers.get("on_scroll")
            return on_scroll(fields["delta"]) if on_scroll else None
        if kind == "Pointer":
            on_pointer = handlers.get("on_pointer")
            event = {name: fields[name] for name in ("phase", "button", "x", "y", "clicks")}
            return on_pointer(event) if on_pointer else None
        if kind == "EmbedResized":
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

    def __init__(self, app: Any, layout: dict | None = None, *, surface: str = "main") -> None:
        self.plugin_id = os.environ.get("BMUX_PLUGIN_ID", "example.python-ui")
        self.ui = DescribedUi(app, self.plugin_id, surface, layout)
        self.stream_kind = f"{self.plugin_id}/ui"
        self.terminal_kind = f"{self.plugin_id}/terminal-output"
        self._stdout = sys.stdout.buffer
        # Held from changing the app until what it shows is written: the last
        # description a client gets is the newest. The app may write from
        # within its own change.
        self._lock = threading.RLock()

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
            self._publish(self.stream_kind, self.ui.changed())

    def write_terminal(self, content: uuid.UUID, data: bytes) -> None:
        """Output for the ``terminal(content, ...)`` this plugin drives: what
        its program would write to a tty."""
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

    def activated(self) -> None:
        """The plugin became active: show the app."""
        with self._lock:
            self._publish(self.stream_kind, self.ui.description())

    def received(self, kind: str, payload: Any) -> None:
        """An event for the plugin. The app takes those on its own streams."""
        if kind == f"{self.stream_kind}/resync":
            self.activated()
        elif kind == f"{self.stream_kind}/input":
            with self._lock:
                self._publish(self.stream_kind, self.ui.input(bytes(payload or [])))
        elif kind == f"{self.terminal_kind}/resync":
            redraw = getattr(self.ui.app, "redraw_terminals", None)
            if redraw:
                redraw(self)
        elif kind == f"{self.terminal_kind}/input":
            typed = decode(bytes(payload or []))
            on_input = getattr(self.ui.app, "terminal_input", None)
            if on_input:
                on_input(uuid.UUID(bytes=bytes(typed["content"])), bytes(typed["data"]))

    def _handle(self, name: str, fields: dict, invocation_id: str) -> None:
        if name == "Lifecycle":
            if fields.get("symbol") == self.ACTIVATE:
                self.activated()
            self._write(protocol.lifecycle_response(invocation_id))
        elif name == "Event":
            event = fields.get("event", {})
            self.received(event.get("kind", ""), event.get("payload"))
            self._write(protocol.event_response(invocation_id))
        else:
            self._write(protocol.command_response(invocation_id))


def run(app: Any, *, layout: dict | None = None, surface: str = "main") -> None:
    """Serve `app` as this plugin's attach UI until the host stops it.
    ``layout`` places a ``view()`` app's one surface; a ``surfaces()`` app
    gives each surface its own."""
    raise SystemExit(Runtime(app, layout, surface=surface).serve())
