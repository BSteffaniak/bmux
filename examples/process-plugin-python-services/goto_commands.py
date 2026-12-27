"""`goto-commands/v1` of the BPDL package `example.python-counter`. Generated: do not edit.

Switch tabs, remembering which one was asked for last.
"""

from __future__ import annotations

import dataclasses

from bmux_plugin import Call
from bmux_plugin import types as t


class GotoError:
    """Why a tab was not switched to.

    One of the classes derived from it.
    """


@dataclasses.dataclass(kw_only=True)
class GotoErrorUnknown(GotoError):
    """There is no such tab."""
    target: str


@dataclasses.dataclass(kw_only=True)
class GotoErrorFailed(GotoError):
    """The tabs plugin did not do it."""
    reason: str


GotoError.__bmux__ = t.Variant(
    GotoError,
    t.Case("unknown", GotoErrorUnknown, t.Field("target", t.STRING)),
    t.Case("failed", GotoErrorFailed, t.Field("reason", t.STRING)),
)

#: The contract, which a client and a service name to each other.
INTERFACE = t.Interface(
    id="goto-commands/v1",
    kind="command",
    contract=bytes.fromhex("fccd08c9f0df600024d3394ab60ee08f68d9617886d0e06165edeb2915e2a5ee"),
    capability="example.python-counter.goto",
    operations={
        "goto-tab": t.Operation(params=(t.Field("target", t.STRING),), result=t.Result(t.Option(t.STRING), GotoError)),
    },
)


class Client:
    """Calls the plugin that provides this interface."""

    def __init__(self, call: Call, *, capability: str | None = None) -> None:
        self._call, self._capability = call, capability

    def goto_tab(self, target: str, *, timeout: float | None = None) -> str | None:
        """Switch the calling client to a tab, by name or id. Returns the target
        of the switch before this one.

        Raises `Failed` with: GotoError.
        """
        arguments = {"target": target}
        return self._call.invoke(INTERFACE, "goto-tab", arguments, timeout=timeout, capability=self._capability)


class Service:
    """Derive from it and pass an instance to `Plugin.provide`."""

    INTERFACE = INTERFACE

    def goto_tab(self, call: Call, target: str) -> str | None:
        """Switch the calling client to a tab, by name or id. Returns the target
        of the switch before this one.
        """
        raise NotImplementedError
