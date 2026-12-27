"""`tabs-commands` of the BPDL package `bmux.tabs`. Generated: do not edit."""

from __future__ import annotations

import dataclasses
import enum
import uuid

from bmux_plugin import Call
from bmux_plugin import types as t


class FocusError:
    """One of the classes derived from it."""


@dataclasses.dataclass(kw_only=True)
class FocusErrorPaneNotFound(FocusError):
    pass


@dataclasses.dataclass(kw_only=True)
class FocusErrorFocusDenied(FocusError):
    reason: str


class CloseError:
    """One of the classes derived from it."""


@dataclasses.dataclass(kw_only=True)
class CloseErrorPaneNotFound(CloseError):
    pass


@dataclasses.dataclass(kw_only=True)
class CloseErrorCloseDenied(CloseError):
    reason: str


@dataclasses.dataclass(kw_only=True)
class Selector:
    id: uuid.UUID | None = None
    name: str | None = None
    index: int | None = None


@dataclasses.dataclass(kw_only=True)
class PaneAck:
    ok: bool
    pane_id: uuid.UUID | None = None


class PaneMutationError:
    """One of the classes derived from it."""


@dataclasses.dataclass(kw_only=True)
class PaneMutationErrorPaneNotFound(PaneMutationError):
    pass


@dataclasses.dataclass(kw_only=True)
class PaneMutationErrorSessionNotFound(PaneMutationError):
    pass


@dataclasses.dataclass(kw_only=True)
class PaneMutationErrorInvalidArgument(PaneMutationError):
    reason: str


@dataclasses.dataclass(kw_only=True)
class PaneMutationErrorDenied(PaneMutationError):
    reason: str


@dataclasses.dataclass(kw_only=True)
class PaneMutationErrorFailed(PaneMutationError):
    reason: str


class PaneDirection(enum.Enum):
    HORIZONTAL = "horizontal"
    VERTICAL = "vertical"
    LEFT = "left"
    RIGHT = "right"
    UP = "up"
    DOWN = "down"


class PaneResizeDirection(enum.Enum):
    INCREASE = "increase"
    DECREASE = "decrease"
    LEFT = "left"
    RIGHT = "right"
    UP = "up"
    DOWN = "down"


@dataclasses.dataclass(kw_only=True)
class PaneZoomAck:
    pane_id: uuid.UUID
    zoomed: bool


class FloatingPaneMoveDirection(enum.Enum):
    RIGHT = "right"
    LEFT = "left"
    UP = "up"
    DOWN = "down"


@dataclasses.dataclass(kw_only=True)
class TabAck:
    ok: bool
    id: str | None = None


class TabError:
    """One of the classes derived from it."""


@dataclasses.dataclass(kw_only=True)
class TabErrorNotFound(TabError):
    pass


@dataclasses.dataclass(kw_only=True)
class TabErrorDenied(TabError):
    reason: str


@dataclasses.dataclass(kw_only=True)
class TabErrorFailed(TabError):
    reason: str


class TabMovePlacement(enum.Enum):
    BEFORE = "before"
    AFTER = "after"


FocusError.__bmux__ = t.Variant(
    FocusError,
    t.Case("pane_not_found", FocusErrorPaneNotFound),
    t.Case("focus_denied", FocusErrorFocusDenied, t.Field("reason", t.STRING)),
)

CloseError.__bmux__ = t.Variant(
    CloseError,
    t.Case("pane_not_found", CloseErrorPaneNotFound),
    t.Case("close_denied", CloseErrorCloseDenied, t.Field("reason", t.STRING)),
)

Selector.__bmux__ = t.Record(
    Selector,
    t.Field("id", t.Option(t.UUID), omit=True),
    t.Field("name", t.Option(t.STRING), omit=True),
    t.Field("index", t.Option(t.U32), omit=True),
)

PaneAck.__bmux__ = t.Record(
    PaneAck,
    t.Field("ok", t.BOOL),
    t.Field("pane_id", t.Option(t.UUID), omit=True),
)

PaneMutationError.__bmux__ = t.Variant(
    PaneMutationError,
    t.Case("pane_not_found", PaneMutationErrorPaneNotFound),
    t.Case("session_not_found", PaneMutationErrorSessionNotFound),
    t.Case("invalid_argument", PaneMutationErrorInvalidArgument, t.Field("reason", t.STRING)),
    t.Case("denied", PaneMutationErrorDenied, t.Field("reason", t.STRING)),
    t.Case("failed", PaneMutationErrorFailed, t.Field("reason", t.STRING)),
)

PaneDirection.__bmux__ = t.Enum(PaneDirection)

PaneResizeDirection.__bmux__ = t.Enum(PaneResizeDirection)

PaneZoomAck.__bmux__ = t.Record(
    PaneZoomAck,
    t.Field("pane_id", t.UUID),
    t.Field("zoomed", t.BOOL),
)

FloatingPaneMoveDirection.__bmux__ = t.Enum(FloatingPaneMoveDirection)

TabAck.__bmux__ = t.Record(
    TabAck,
    t.Field("ok", t.BOOL),
    t.Field("id", t.Option(t.STRING), omit=True),
)

TabError.__bmux__ = t.Variant(
    TabError,
    t.Case("not_found", TabErrorNotFound),
    t.Case("denied", TabErrorDenied, t.Field("reason", t.STRING)),
    t.Case("failed", TabErrorFailed, t.Field("reason", t.STRING)),
)

TabMovePlacement.__bmux__ = t.Enum(TabMovePlacement)

#: The contract, which a client and a service name to each other.
INTERFACE = t.Interface(
    id="tabs-commands",
    kind="command",
    contract=bytes.fromhex("ad11e259a779db9c5f501bb4cf0942008c73bf0f1889154f0221a0342679f181"),
    capability="bmux.tabs.write",
    operations={
        "focus-pane": t.Operation(params=(t.Field("id", t.UUID),), result=t.Result(t.UNIT, FocusError)),
        "close-pane": t.Operation(params=(t.Field("id", t.UUID),), result=t.Result(t.UNIT, CloseError)),
        "focus-pane-by-selector": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector),), result=t.Result(PaneAck, PaneMutationError)),
        "close-pane-by-selector": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector),), result=t.Result(PaneAck, PaneMutationError)),
        "close-active-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "focus-pane-in-direction": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("direction", PaneDirection),), result=t.Result(PaneAck, PaneMutationError)),
        "split-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", t.Option(Selector), omit=True), t.Field("direction", PaneDirection), t.Field("ratio_pct", t.Option(t.U32), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "launch-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", t.Option(Selector), omit=True), t.Field("direction", PaneDirection), t.Field("name", t.Option(t.STRING), omit=True), t.Field("program", t.STRING), t.Field("args", t.List(t.STRING)),), result=t.Result(PaneAck, PaneMutationError)),
        "resize-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", t.Option(Selector), omit=True), t.Field("direction", PaneResizeDirection), t.Field("cells", t.U16),), result=t.Result(PaneAck, PaneMutationError)),
        "zoom-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True),), result=t.Result(PaneZoomAck, PaneMutationError)),
        "restart-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", t.Option(Selector), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "create-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", t.Option(Selector), omit=True), t.Field("x", t.Option(t.U16), omit=True), t.Field("y", t.Option(t.U16), omit=True), t.Field("w", t.Option(t.U16), omit=True), t.Field("h", t.Option(t.U16), omit=True), t.Field("z", t.Option(t.I32), omit=True), t.Field("layer", t.Option(t.STRING), omit=True), t.Field("scope", t.Option(t.STRING), omit=True), t.Field("program", t.Option(t.STRING), omit=True), t.Field("args", t.List(t.STRING)),), result=t.Result(PaneAck, PaneMutationError)),
        "move-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector), t.Field("x", t.U16), t.Field("y", t.U16),), result=t.Result(PaneAck, PaneMutationError)),
        "resize-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector), t.Field("w", t.U16), t.Field("h", t.U16),), result=t.Result(PaneAck, PaneMutationError)),
        "move-active-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("direction", FloatingPaneMoveDirection), t.Field("cells", t.U16),), result=t.Result(PaneAck, PaneMutationError)),
        "resize-active-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("direction", PaneResizeDirection), t.Field("cells", t.U16),), result=t.Result(PaneAck, PaneMutationError)),
        "focus-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector),), result=t.Result(PaneAck, PaneMutationError)),
        "raise-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector),), result=t.Result(PaneAck, PaneMutationError)),
        "lower-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector),), result=t.Result(PaneAck, PaneMutationError)),
        "close-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector),), result=t.Result(PaneAck, PaneMutationError)),
        "focus-next-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "raise-active-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "lower-active-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "close-active-floating-pane": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True),), result=t.Result(PaneAck, PaneMutationError)),
        "set-floating-pane-z": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector), t.Field("z", t.I32),), result=t.Result(PaneAck, PaneMutationError)),
        "set-floating-pane-layer": t.Operation(params=(t.Field("session", t.Option(Selector), omit=True), t.Field("target", Selector), t.Field("layer", t.STRING),), result=t.Result(PaneAck, PaneMutationError)),
        "new-tab": t.Operation(params=(t.Field("name", t.Option(t.STRING), omit=True),), result=t.Result(TabAck, TabError)),
        "rename-tab": t.Operation(params=(t.Field("name", t.STRING),), result=t.Result(TabAck, TabError)),
        "rename-tab-by-id": t.Operation(params=(t.Field("id", t.UUID), t.Field("name", t.STRING),), result=t.Result(TabAck, TabError)),
        "kill-tab": t.Operation(params=(t.Field("target", t.STRING), t.Field("force_local", t.BOOL),), result=t.Result(TabAck, TabError)),
        "kill-all-tabs": t.Operation(params=(t.Field("force_local", t.BOOL),), result=t.Result(TabAck, TabError)),
        "switch-tab": t.Operation(params=(t.Field("target", t.STRING),), result=t.Result(TabAck, TabError)),
        "move-tab": t.Operation(params=(t.Field("source", t.UUID), t.Field("target", t.UUID), t.Field("placement", TabMovePlacement),), result=t.Result(TabAck, TabError)),
    },
)


class Client:
    """Calls the plugin that provides this interface."""

    def __init__(self, call: Call, *, capability: str | None = None) -> None:
        self._call, self._capability = call, capability

    def focus_pane(self, id: uuid.UUID, *, timeout: float | None = None) -> None:
        """Raises `Failed` with: FocusError."""
        arguments = {"id": id}
        return self._call.invoke(INTERFACE, "focus-pane", arguments, timeout=timeout, capability=self._capability)

    def close_pane(self, id: uuid.UUID, *, timeout: float | None = None) -> None:
        """Raises `Failed` with: CloseError."""
        arguments = {"id": id}
        return self._call.invoke(INTERFACE, "close-pane", arguments, timeout=timeout, capability=self._capability)

    def focus_pane_by_selector(self, *, session: Selector | None = None, target: Selector, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "focus-pane-by-selector", arguments, timeout=timeout, capability=self._capability)

    def close_pane_by_selector(self, *, session: Selector | None = None, target: Selector, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "close-pane-by-selector", arguments, timeout=timeout, capability=self._capability)

    def close_active_pane(self, *, session: Selector | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session}
        return self._call.invoke(INTERFACE, "close-active-pane", arguments, timeout=timeout, capability=self._capability)

    def focus_pane_in_direction(self, *, session: Selector | None = None, direction: PaneDirection, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "direction": direction}
        return self._call.invoke(INTERFACE, "focus-pane-in-direction", arguments, timeout=timeout, capability=self._capability)

    def split_pane(self, *, session: Selector | None = None, target: Selector | None = None, direction: PaneDirection, ratio_pct: int | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "direction": direction, "ratio_pct": ratio_pct}
        return self._call.invoke(INTERFACE, "split-pane", arguments, timeout=timeout, capability=self._capability)

    def launch_pane(self, *, session: Selector | None = None, target: Selector | None = None, direction: PaneDirection, name: str | None = None, program: str, args: list[str], timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "direction": direction, "name": name, "program": program, "args": args}
        return self._call.invoke(INTERFACE, "launch-pane", arguments, timeout=timeout, capability=self._capability)

    def resize_pane(self, *, session: Selector | None = None, target: Selector | None = None, direction: PaneResizeDirection, cells: int, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "direction": direction, "cells": cells}
        return self._call.invoke(INTERFACE, "resize-pane", arguments, timeout=timeout, capability=self._capability)

    def zoom_pane(self, *, session: Selector | None = None, timeout: float | None = None) -> PaneZoomAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session}
        return self._call.invoke(INTERFACE, "zoom-pane", arguments, timeout=timeout, capability=self._capability)

    def restart_pane(self, *, session: Selector | None = None, target: Selector | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "restart-pane", arguments, timeout=timeout, capability=self._capability)

    def create_floating_pane(self, *, session: Selector | None = None, target: Selector | None = None, x: int | None = None, y: int | None = None, w: int | None = None, h: int | None = None, z: int | None = None, layer: str | None = None, scope: str | None = None, program: str | None = None, args: list[str], timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "x": x, "y": y, "w": w, "h": h, "z": z, "layer": layer, "scope": scope, "program": program, "args": args}
        return self._call.invoke(INTERFACE, "create-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def move_floating_pane(self, *, session: Selector | None = None, target: Selector, x: int, y: int, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "x": x, "y": y}
        return self._call.invoke(INTERFACE, "move-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def resize_floating_pane(self, *, session: Selector | None = None, target: Selector, w: int, h: int, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "w": w, "h": h}
        return self._call.invoke(INTERFACE, "resize-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def move_active_floating_pane(self, *, session: Selector | None = None, direction: FloatingPaneMoveDirection, cells: int, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "direction": direction, "cells": cells}
        return self._call.invoke(INTERFACE, "move-active-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def resize_active_floating_pane(self, *, session: Selector | None = None, direction: PaneResizeDirection, cells: int, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "direction": direction, "cells": cells}
        return self._call.invoke(INTERFACE, "resize-active-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def focus_floating_pane(self, *, session: Selector | None = None, target: Selector, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "focus-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def raise_floating_pane(self, *, session: Selector | None = None, target: Selector, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "raise-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def lower_floating_pane(self, *, session: Selector | None = None, target: Selector, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "lower-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def close_floating_pane(self, *, session: Selector | None = None, target: Selector, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target}
        return self._call.invoke(INTERFACE, "close-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def focus_next_floating_pane(self, *, session: Selector | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session}
        return self._call.invoke(INTERFACE, "focus-next-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def raise_active_floating_pane(self, *, session: Selector | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session}
        return self._call.invoke(INTERFACE, "raise-active-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def lower_active_floating_pane(self, *, session: Selector | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session}
        return self._call.invoke(INTERFACE, "lower-active-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def close_active_floating_pane(self, *, session: Selector | None = None, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session}
        return self._call.invoke(INTERFACE, "close-active-floating-pane", arguments, timeout=timeout, capability=self._capability)

    def set_floating_pane_z(self, *, session: Selector | None = None, target: Selector, z: int, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "z": z}
        return self._call.invoke(INTERFACE, "set-floating-pane-z", arguments, timeout=timeout, capability=self._capability)

    def set_floating_pane_layer(self, *, session: Selector | None = None, target: Selector, layer: str, timeout: float | None = None) -> PaneAck:
        """Raises `Failed` with: PaneMutationError."""
        arguments = {"session": session, "target": target, "layer": layer}
        return self._call.invoke(INTERFACE, "set-floating-pane-layer", arguments, timeout=timeout, capability=self._capability)

    def new_tab(self, *, name: str | None = None, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"name": name}
        return self._call.invoke(INTERFACE, "new-tab", arguments, timeout=timeout, capability=self._capability)

    def rename_tab(self, name: str, *, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"name": name}
        return self._call.invoke(INTERFACE, "rename-tab", arguments, timeout=timeout, capability=self._capability)

    def rename_tab_by_id(self, id: uuid.UUID, name: str, *, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"id": id, "name": name}
        return self._call.invoke(INTERFACE, "rename-tab-by-id", arguments, timeout=timeout, capability=self._capability)

    def kill_tab(self, target: str, force_local: bool, *, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"target": target, "force_local": force_local}
        return self._call.invoke(INTERFACE, "kill-tab", arguments, timeout=timeout, capability=self._capability)

    def kill_all_tabs(self, force_local: bool, *, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"force_local": force_local}
        return self._call.invoke(INTERFACE, "kill-all-tabs", arguments, timeout=timeout, capability=self._capability)

    def switch_tab(self, target: str, *, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"target": target}
        return self._call.invoke(INTERFACE, "switch-tab", arguments, timeout=timeout, capability=self._capability)

    def move_tab(self, source: uuid.UUID, target: uuid.UUID, placement: TabMovePlacement, *, timeout: float | None = None) -> TabAck:
        """Raises `Failed` with: TabError."""
        arguments = {"source": source, "target": target, "placement": placement}
        return self._call.invoke(INTERFACE, "move-tab", arguments, timeout=timeout, capability=self._capability)


class Service:
    """Derive from it and pass an instance to `Plugin.provide`."""

    INTERFACE = INTERFACE

    def focus_pane(self, call: Call, id: uuid.UUID) -> None:
        raise NotImplementedError

    def close_pane(self, call: Call, id: uuid.UUID) -> None:
        raise NotImplementedError

    def focus_pane_by_selector(self, call: Call, session: Selector | None, target: Selector) -> PaneAck:
        raise NotImplementedError

    def close_pane_by_selector(self, call: Call, session: Selector | None, target: Selector) -> PaneAck:
        raise NotImplementedError

    def close_active_pane(self, call: Call, session: Selector | None) -> PaneAck:
        raise NotImplementedError

    def focus_pane_in_direction(self, call: Call, session: Selector | None, direction: PaneDirection) -> PaneAck:
        raise NotImplementedError

    def split_pane(self, call: Call, session: Selector | None, target: Selector | None, direction: PaneDirection, ratio_pct: int | None) -> PaneAck:
        raise NotImplementedError

    def launch_pane(self, call: Call, session: Selector | None, target: Selector | None, direction: PaneDirection, name: str | None, program: str, args: list[str]) -> PaneAck:
        raise NotImplementedError

    def resize_pane(self, call: Call, session: Selector | None, target: Selector | None, direction: PaneResizeDirection, cells: int) -> PaneAck:
        raise NotImplementedError

    def zoom_pane(self, call: Call, session: Selector | None) -> PaneZoomAck:
        raise NotImplementedError

    def restart_pane(self, call: Call, session: Selector | None, target: Selector | None) -> PaneAck:
        raise NotImplementedError

    def create_floating_pane(self, call: Call, session: Selector | None, target: Selector | None, x: int | None, y: int | None, w: int | None, h: int | None, z: int | None, layer: str | None, scope: str | None, program: str | None, args: list[str]) -> PaneAck:
        raise NotImplementedError

    def move_floating_pane(self, call: Call, session: Selector | None, target: Selector, x: int, y: int) -> PaneAck:
        raise NotImplementedError

    def resize_floating_pane(self, call: Call, session: Selector | None, target: Selector, w: int, h: int) -> PaneAck:
        raise NotImplementedError

    def move_active_floating_pane(self, call: Call, session: Selector | None, direction: FloatingPaneMoveDirection, cells: int) -> PaneAck:
        raise NotImplementedError

    def resize_active_floating_pane(self, call: Call, session: Selector | None, direction: PaneResizeDirection, cells: int) -> PaneAck:
        raise NotImplementedError

    def focus_floating_pane(self, call: Call, session: Selector | None, target: Selector) -> PaneAck:
        raise NotImplementedError

    def raise_floating_pane(self, call: Call, session: Selector | None, target: Selector) -> PaneAck:
        raise NotImplementedError

    def lower_floating_pane(self, call: Call, session: Selector | None, target: Selector) -> PaneAck:
        raise NotImplementedError

    def close_floating_pane(self, call: Call, session: Selector | None, target: Selector) -> PaneAck:
        raise NotImplementedError

    def focus_next_floating_pane(self, call: Call, session: Selector | None) -> PaneAck:
        raise NotImplementedError

    def raise_active_floating_pane(self, call: Call, session: Selector | None) -> PaneAck:
        raise NotImplementedError

    def lower_active_floating_pane(self, call: Call, session: Selector | None) -> PaneAck:
        raise NotImplementedError

    def close_active_floating_pane(self, call: Call, session: Selector | None) -> PaneAck:
        raise NotImplementedError

    def set_floating_pane_z(self, call: Call, session: Selector | None, target: Selector, z: int) -> PaneAck:
        raise NotImplementedError

    def set_floating_pane_layer(self, call: Call, session: Selector | None, target: Selector, layer: str) -> PaneAck:
        raise NotImplementedError

    def new_tab(self, call: Call, name: str | None) -> TabAck:
        raise NotImplementedError

    def rename_tab(self, call: Call, name: str) -> TabAck:
        raise NotImplementedError

    def rename_tab_by_id(self, call: Call, id: uuid.UUID, name: str) -> TabAck:
        raise NotImplementedError

    def kill_tab(self, call: Call, target: str, force_local: bool) -> TabAck:
        raise NotImplementedError

    def kill_all_tabs(self, call: Call, force_local: bool) -> TabAck:
        raise NotImplementedError

    def switch_tab(self, call: Call, target: str) -> TabAck:
        raise NotImplementedError

    def move_tab(self, call: Call, source: uuid.UUID, target: uuid.UUID, placement: TabMovePlacement) -> TabAck:
        raise NotImplementedError
