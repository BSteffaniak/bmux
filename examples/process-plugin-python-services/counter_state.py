"""`counter-state/v1` of the BPDL package `example.counter`. Generated: do not edit.

Read the counter.
"""

from __future__ import annotations


from bmux_plugin import Call
from bmux_plugin import types as t

#: The contract, which a client and a service name to each other.
INTERFACE = t.Interface(
    id="counter-state/v1",
    kind="query",
    contract=bytes.fromhex("190812940e81c333b1e2943948998fc98852d55adbff56443afba94fe3109ea9"),
    capability="example.counter.read",
    operations={
        "get": t.Operation(params=(), result=t.U64),
    },
)


class Client:
    """Calls the plugin that provides this interface."""

    def __init__(self, call: Call, *, capability: str | None = None) -> None:
        self._call, self._capability = call, capability

    def get(self, *, timeout: float | None = None) -> int:
        """The current value."""
        arguments = {}
        return self._call.invoke(INTERFACE, "get", arguments, timeout=timeout, capability=self._capability)


class Service:
    """Derive from it and pass an instance to `Plugin.provide`."""

    INTERFACE = INTERFACE

    def get(self, call: Call) -> int:
        """The current value."""
        raise NotImplementedError
