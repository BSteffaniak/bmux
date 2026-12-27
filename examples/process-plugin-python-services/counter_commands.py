"""`counter-commands/v1` of the BPDL package `example.counter`. Generated: do not edit.

Change the counter.
"""

from __future__ import annotations

from typing import Generator

from bmux_plugin import Call, Stream
from bmux_plugin import types as t

#: The contract, which a client and a service name to each other.
INTERFACE = t.Interface(
    id="counter-commands/v1",
    kind="command",
    contract=bytes.fromhex("35f49960f31df6775e9e66b6e1a0786ea83945dc9a3e391a9986c9aad2efec42"),
    capability="example.counter.write",
    operations={
        "incr": t.Operation(params=(t.Field("by", t.U64),), result=t.U64),
        "count": t.Operation(params=(t.Field("to", t.U64),), result=t.U64, emits=t.U64),
    },
)


class Client:
    """Calls the plugin that provides this interface."""

    def __init__(self, call: Call, *, capability: str | None = None) -> None:
        self._call, self._capability = call, capability

    def incr(self, by: int, *, timeout: float | None = None) -> int:
        """Add `by` and return the new value."""
        arguments = {"by": by}
        return self._call.invoke(INTERFACE, "incr", arguments, timeout=timeout, capability=self._capability)

    def count(self, to: int, *, timeout: float | None = None) -> Stream:
        """Count up one at a time until the counter reaches `to`, streaming
        every new value; returns the final value.

        Streams: int. Its result: int.
        """
        arguments = {"to": to}
        return self._call.stream(INTERFACE, "count", arguments, timeout=timeout, capability=self._capability)


class Service:
    """Derive from it and pass an instance to `Plugin.provide`."""

    INTERFACE = INTERFACE

    def incr(self, call: Call, by: int) -> int:
        """Add `by` and return the new value."""
        raise NotImplementedError

    def count(self, call: Call, to: int) -> Generator[int, None, int]:
        """Count up one at a time until the counter reaches `to`, streaming
        every new value; returns the final value.
        """
        raise NotImplementedError
