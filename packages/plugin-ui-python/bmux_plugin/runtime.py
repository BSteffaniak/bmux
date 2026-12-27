"""A process plugin that calls bmux and is called: :class:`Plugin`."""

from __future__ import annotations

import collections
import contextlib
import inspect
import os
import queue
import sys
import threading
import traceback
from typing import Any, Callable, Iterator

from bmux_ui import codec
from bmux_ui.ui import Runtime

from . import protocol
from .types import I32, ContractError, Failed, Interface, Operation, Result, attribute, of

ACTIVATE = "bmux_plugin_activate_v1"
DEACTIVATE = "bmux_plugin_deactivate_v1"


class HostError(Exception):
    """The host refused a call, or it failed. `code` says how:

    - ``capability_denied``: the plugin's manifest does not declare the
      capability; the message names it.
    - ``not_dispatched``: refused before it had any effect.
    - ``deadline_exceeded``: it was not answered in time and may have taken
      effect.
    - ``failed``: everything else, such as what the called plugin says and
      what the calling client may not do.
    """

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


class Cancelled(Exception):
    """Nobody waits for this invocation any more. Let it pass: the handler
    ends, and what it asked the host for ends with it."""


class _HostCall:
    """A call the host has not answered yet."""

    def __init__(self, call: Call, number: int) -> None:
        self.call, self.number = call, number
        self.arrived: queue.SimpleQueue = queue.SimpleQueue()
        self.open = True

    def next(self) -> tuple[str, Any]:
        """The next event frame, the answer, or that the stream was left."""
        plugin = self.call._plugin
        # The host knows only of the calls an invocation makes itself.
        with plugin.turn.aside(plugin.call, waits=self.call is not plugin.call):
            kind, value = self.arrived.get()
        if kind == "event":
            return kind, value
        self.open = False
        if kind == "left":
            return kind, None
        if kind == "cancelled":
            raise Cancelled
        error = value.get("error")
        if error is not None:
            raise HostError(error["code"], error["message"])
        return kind, bytes(value["payload"])

    def finish(self) -> None:
        self.call._plugin._finished(self)


class Stream:
    """The events of a streaming call, in order. Iterate over it, then read
    :attr:`result`. Leaving a ``with`` block before the end cancels the call."""

    def __init__(self, pending: _HostCall, interface: Interface, operation: Operation) -> None:
        self._pending, self._interface, self._operation = pending, interface, operation
        self._result: Any = None

    def __iter__(self) -> Iterator[Any]:
        while self._pending.open:
            try:
                kind, payload = self._pending.next()
            finally:
                if not self._pending.open:
                    self._pending.finish()
            if kind == "event":
                try:
                    event = of(self._operation.emits).decode(codec.decode(payload))
                except Exception:
                    self.cancel()
                    raise
                self._pending.call._plugin._write(protocol.credit(self._pending.number, 1))
                yield event
            elif kind == "answer":
                accepted = self._interface.accepted(payload)
                self._result = of(self._operation.result).decode(codec.decode(accepted))

    @property
    def result(self) -> Any:
        """What the operation returned, after the events not read yet. `None`
        for a stream that was cancelled."""
        for _ in self:
            pass
        return self._result

    def cancel(self) -> None:
        """Leave the stream. A thread that reads it may still get one event
        that had already arrived."""
        if self._pending.open:
            self._pending.open = False
            self._pending.finish()
            self._pending.arrived.put(("left", None))
            self._pending.call._plugin._write(protocol.cancel(self._pending.number))

    def __enter__(self) -> Stream:
        return self

    def __exit__(self, *_: Any) -> None:
        self.cancel()


class Storage:
    """Bytes this plugin keeps across restarts, by key (letters, digits,
    ``.``, ``_`` and ``-``). Needs ``bmux.storage``."""

    def __init__(self, call: Call) -> None:
        self._call = call

    def get(self, key: str) -> bytes | None:
        value = self._call._builtin("bmux.storage", "query", "storage-query/v1", "get", {"key": key})["value"]
        return None if value is None else bytes(value)

    def set(self, key: str, value: bytes) -> None:
        request = {"key": key, "value": [codec.U8(byte) for byte in value]}
        self._call._builtin("bmux.storage", "command", "storage-command/v1", "set", request)


class Call:
    """One invocation, and what its handler asks the host for.

    What it calls runs with the rights this plugin's manifest declares and,
    when a client's request led here, that this client has. A generated client
    takes one: ``Client(call).operation(...)``.
    """

    def __init__(self, plugin: Plugin, invocation_id: str | None, context: dict | None = None) -> None:
        self._plugin, self._invocation_id = plugin, invocation_id
        self._cancelled = threading.Event()
        self._streaming = False
        self._credit = threading.Semaphore(protocol.STREAM_WINDOW)
        #: What the host sent along: a dict, whose ``settings`` are the plugin's.
        self.context = context or {}
        self.storage = Storage(self)

    @property
    def cancelled(self) -> bool:
        """Whether nobody waits for this invocation any more."""
        return self._cancelled.is_set()

    @contextlib.contextmanager
    def aside(self) -> Iterator[None]:
        """Let other handlers run during a ``with`` block that waits for
        something else than the host, such as a child process. The block must
        not touch what handlers share. Its time does not count as the
        handler's, so what bounds it is up to the block; but once the
        invocation is cancelled, a block that goes on for more than 30 seconds
        gets the plugin's process replaced."""
        with self._plugin.turn.aside(self, waits=True):
            yield

    def sleep(self, seconds: float) -> None:
        """Wait while other handlers run. Raises :class:`Cancelled` as soon as
        nobody waits for this invocation any more."""
        with self.aside():
            self._cancelled.wait(seconds)
        if self.cancelled:
            raise Cancelled

    @property
    def caller_plugin_id(self) -> str | None:
        """The plugin that called a service, as the host knows it."""
        return self.context.get("request", {}).get("caller_plugin_id")

    def log(self, message: str, level: str = "info") -> None:
        """Write to the host's log as this plugin. Needs ``bmux.logs.write``."""
        request = {"level": codec.Variant(level), "message": message, "target": None}
        self._builtin("bmux.logs.write", "command", "logging-command/v1", "write", request)

    def publish(self, kind: str, payload: bytes, *, state: bool = False) -> None:
        """Publish JSON on an event kind the manifest declares."""
        self._plugin._write(protocol.publish(kind, payload, state))

    def invoke(
        self, interface: Interface, operation: str, arguments: dict, *, timeout: float | None = None, capability: str | None = None
    ) -> Any:
        """Call `operation` and wait for what it returns. Generated clients
        call this."""
        spec = interface.operations[operation]
        pending = self._ask(interface, operation, spec, arguments, timeout, capability, streaming=False)
        try:
            _, payload = pending.next()
        finally:
            pending.finish()
        return of(spec.result).decode(codec.decode(interface.accepted(payload)))

    def stream(
        self, interface: Interface, operation: str, arguments: dict, *, timeout: float | None = None, capability: str | None = None
    ) -> Stream:
        """Call an operation that streams events."""
        spec = interface.operations[operation]
        pending = self._ask(interface, operation, spec, arguments, timeout, capability, streaming=True)
        return Stream(pending, interface, spec)

    def _ask(
        self,
        interface: Interface,
        operation: str,
        spec: Operation,
        arguments: dict,
        timeout: float | None,
        capability: str | None,
        *,
        streaming: bool,
    ) -> _HostCall:
        capability = capability or interface.capability
        if capability is None:
            raise ValueError(f"`{interface.id}` has a capability for each provider: say which")
        request = {
            "capability": capability,
            "kind": interface.kind,
            "interface": interface.id,
            "operation": operation,
            "payload": interface.frame(spec.encode_request(arguments)),
        }
        return self._plugin._call(self, request, streaming, timeout)

    def _builtin(self, capability: str, kind: str, interface: str, operation: str, request: dict) -> Any:
        """What the host itself serves, whose requests are plain values."""
        pending = self._plugin._call(
            self,
            {
                "capability": capability,
                "kind": kind,
                "interface": interface,
                "operation": operation,
                "payload": codec.encode(request),
            },
            False,
            None,
        )
        try:
            _, payload = pending.next()
        finally:
            pending.finish()
        return codec.decode(payload)

    def _tell(self, turn: str) -> None:
        """Tell the host how this invocation stands to the plugin's turn."""
        if self._invocation_id is not None:
            self._plugin._write(protocol.turn(self._invocation_id, turn))

    def _emit(self, payload: bytes) -> None:
        """Stream one event to the caller, once it can take one."""
        if not self._credit.acquire(blocking=False):
            with self._plugin.turn.aside(self):
                self._credit.acquire()
        if self.cancelled:
            raise Cancelled
        self._plugin._write(protocol.stream_event(self._invocation_id or "", payload))


class _Place:
    """A thread's place in the queue for the turn."""

    def __init__(self, call: Call | None) -> None:
        self.thread = threading.get_ident()
        #: The invocation that did not begin yet, which may give the place up.
        self.call = call
        self.reached = threading.Event()
        self.abandoned = False


class Turn:
    """One handler runs at a time, in the order they queued; two requests that
    arrive almost together may swap. The thread whose turn it is may take it
    again.

    The host holds an invocation to its time while it runs. It is told of one
    that queues for the turn or waits without it."""

    def __init__(self) -> None:
        self._state = threading.Lock()
        self._owner: int | None = None
        self._depth = 0
        self._queue: collections.deque[_Place] = collections.deque()

    def __enter__(self) -> None:
        if self._owner != threading.get_ident():
            self._take(None)
        self._depth += 1

    def __exit__(self, *_: Any) -> None:
        self._depth -= 1
        if self._depth == 0:
            self._give()

    @contextlib.contextmanager
    def begin(self, call: Call) -> Iterator[None]:
        """The turn for a whole invocation. Raises :class:`Cancelled` when that
        is over before it began."""
        self._take(call, begins=True)
        self._depth = 1
        try:
            yield
        finally:
            self._depth = 0
            self._give()

    @contextlib.contextmanager
    def aside(self, call: Call | None = None, *, waits: bool = False) -> Iterator[None]:
        """Lets other handlers run while this one waits, so that a call which
        comes back to this plugin is answered. `waits`: for something the host
        does not know of."""
        if self._owner != threading.get_ident():
            yield
            return
        depth = self._depth
        if waits and call is not None:
            call._tell("Waits")
        self._give()
        try:
            yield
        finally:
            told = self._take(call)
            self._depth = depth
            if waits and not told and call is not None:
                call._tell("Runs")

    def pass_on(self, call: Call) -> None:
        """Let those run that wait for the turn now."""
        if self._queue:
            with self.aside(call):
                pass

    def abandon(self, call: Call) -> None:
        """Take `call` out of the queue if it did not begin yet."""
        with self._state:
            for place in self._queue:
                if place.call is call:
                    self._queue.remove(place)
                    place.abandoned = True
                    place.reached.set()
                    return

    def _take(self, call: Call | None, *, begins: bool = False) -> bool:
        """Returns whether the host was told that `call` runs now."""
        with self._state:
            if begins and call is not None and call.cancelled:
                raise Cancelled
            if self._owner is None:
                self._owner = threading.get_ident()
                return False
            place = _Place(call if begins else None)
            self._queue.append(place)
        if call is not None:
            call._tell("Queued")
        place.reached.wait()
        if place.abandoned:
            raise Cancelled
        if call is not None:
            call._tell("Runs")
        return True

    def _give(self) -> None:
        self._depth = 0
        with self._state:
            if self._queue:
                place = self._queue.popleft()
                self._owner = place.thread
                place.reached.set()
            else:
                self._owner = None


class _Panel(Runtime):
    """The plugin's attach UI, published through this protocol."""

    def __init__(self, plugin: Plugin, app: Any, layout: dict | None, surface: str) -> None:
        super().__init__(app, layout, surface=surface)
        self.plugin = plugin
        # Not a lock of its own: `update` may wait for the host, and what comes
        # back to the plugin meanwhile may show the app too.
        self._lock = plugin.turn

    def _publish(self, kind: str, frame: bytes | None) -> None:
        if frame is not None:
            self.plugin._write(protocol.publish(kind, frame, False))


Handler = Callable[..., Any]


class Plugin:
    """A process plugin. Say what it does, then :meth:`run` it::

        plugin = Plugin()
        plugin.provide(Counter())
        plugin.run()

    Handlers run on threads of their own, one at a time: another one starts, or
    goes on, only when the running one ends, yields an event of a stream, waits
    for the host, or waits with :meth:`Call.sleep` or :meth:`Call.aside`. So
    state they share needs no lock, but may have changed after each of these.
    """

    def __init__(self) -> None:
        self.plugin_id = os.environ.get("BMUX_PLUGIN_ID", "")
        #: Whose turn it is to run. A thread of the plugin's own takes it with
        #: ``with plugin.turn:`` before it touches what handlers use.
        self.turn = Turn()
        #: Calls the plugin makes on its own, such as from a thread of its own,
        #: while it is active. Only what the manifest declares limits them.
        self.background = Call(self, None)
        self._services: dict[str, Any] = {}
        self._commands: dict[str, Handler] = {}
        self._events: list[tuple[str | None, Handler]] = []
        self._activate: list[Handler] = []
        self._deactivate: list[Handler] = []
        self._panel: _Panel | None = None
        self._local = threading.local()
        self._writing = threading.Lock()
        self._state = threading.Lock()
        self._serving: dict[str, Call] = {}
        self._asked: dict[int, _HostCall] = {}
        self._calls = 0
        self._stdout: Any = None

    # ── What it does ──

    def provide(self, service: Any) -> None:
        """Serve an interface: `service` is an instance of a class derived
        from a generated module's ``Service``."""
        self._services[service.INTERFACE.id] = service

    def show(self, app: Any, *, layout: dict | None = None, surface: str = "main") -> None:
        """Show `app` as this plugin's attach UI, as ``bmux_ui.run`` does. Its
        ``update`` reaches the host through :attr:`call`."""
        self._panel = _Panel(self, app, layout, surface)

    def update(self, change: Callable[[Any], None]) -> None:
        """Change the app shown from a thread of the plugin's own."""
        if self._panel is not None:
            self._panel.update(change)

    @property
    def call(self) -> Call:
        """The invocation this thread serves, or :attr:`background`."""
        return getattr(self._local, "call", self.background)

    def command(self, name: str) -> Callable[[Handler], Handler]:
        """Run ``handler(call, arguments)`` for the manifest's command `name`.
        It may return an exit status."""
        return lambda handler: self._commands.setdefault(name, handler)

    def on_event(self, kind: str | None = None) -> Callable[[Handler], Handler]:
        """Run ``handler(call, event)`` for events of `kind`, or for all."""

        def register(handler: Handler) -> Handler:
            self._events.append((kind, handler))
            return handler

        return register

    def on_activate(self, handler: Handler) -> Handler:
        """Run ``handler(call)`` when the plugin starts, before anything else."""
        self._activate.append(handler)
        return handler

    def on_deactivate(self, handler: Handler) -> Handler:
        self._deactivate.append(handler)
        return handler

    # ── Running it ──

    def run(self) -> None:
        """Serve the host until it stops the plugin."""
        if os.environ.get("BMUX_PLUGIN_RUNTIME_PROTOCOL") != protocol.TRANSPORT:
            raise SystemExit("bmux_plugin needs `process_protocol = 2` in plugin.toml, and a bmux that has it")
        # The host's frames are only for this process: duplicates are not
        # inherited, so a child finds an empty stdin. What it or the plugin
        # prints goes to stderr, which the host logs.
        frames = os.fdopen(os.dup(0), "rb")
        nothing = os.open(os.devnull, os.O_RDONLY)
        os.dup2(nothing, 0)
        os.close(nothing)
        self._stdout = os.fdopen(os.dup(1), "wb")
        os.dup2(2, 1)
        sys.stdout = sys.stderr
        while (payload := protocol.read_frame(frames)) is not None:
            frame = codec.decode(payload)
            self._take(frame.name, frame.fields or {})
        self._stdout.flush()
        # Threads that still wait for the host would keep the process.
        os._exit(0)

    def _take(self, name: str, fields: dict) -> None:
        if name == "Invoke":
            request = fields["request"]
            about = request.fields
            call = Call(self, about["invocation_id"], about.get("context"))
            call._streaming = fields["streaming"]
            with self._state:
                self._serving[about["invocation_id"]] = call
            threading.Thread(target=self._serve, args=(call, request.name, about), daemon=True).start()
        elif name in ("HostAnswer", "HostEvent"):
            with self._state:
                pending = self._asked.get(fields["call"])
            if pending is not None:
                event = name == "HostEvent"
                pending.arrived.put(("event", bytes(fields["payload"])) if event else ("answer", fields["response"]))
        elif name == "Cancel":
            with self._state:
                call = self._serving.get(fields["invocation_id"])
                asked = [pending for pending in self._asked.values() if pending.call is call]
            if call is not None:
                call._cancelled.set()
                call._credit.release()
                for pending in asked:
                    pending.arrived.put(("cancelled", None))
                self.turn.abandon(call)
        elif name == "Credit":
            with self._state:
                call = self._serving.get(fields["invocation_id"])
            if call is not None:
                call._credit.release(fields["frames"])

    def _serve(self, call: Call, name: str, about: dict) -> None:
        invocation_id = about["invocation_id"]
        self._local.call = call
        try:
            with self.turn.begin(call):
                answer = self._handle(call, name, about)
        except Cancelled:
            answer = protocol.error(invocation_id, "cancelled")
        except (HostError, ContractError, Failed) as error:
            answer = protocol.error(invocation_id, str(error))
        except SystemExit as error:
            answer = protocol.error(invocation_id, f"the handler left with sys.exit({error.code!r})")
        except BaseException as error:  # noqa: BLE001 - every failure is reported to the host
            traceback.print_exc()
            answer = protocol.error(invocation_id, f"{type(error).__name__}: {error}")
        with self._state:
            self._serving.pop(invocation_id, None)
        try:
            self._write(answer)
        except Exception as error:  # noqa: BLE001 - such as one over the size limit
            self._write(protocol.error(invocation_id, f"its answer cannot be sent: {error}"))

    def _handle(self, call: Call, name: str, about: dict) -> codec.Variant:
        invocation_id = about["invocation_id"]
        if name == "Service":
            return protocol.service(invocation_id, self._answer(call, call.context["request"]))
        if name == "Command":
            handler = self._commands.get(about["command_name"])
            if handler is None:
                raise HostError("failed", f"no handler for the command `{about['command_name']}`")
            try:
                status = handler(call, about["arguments"])
            except (HostError, Failed) as error:
                return protocol.command(invocation_id, 1, str(error))
            except SystemExit as error:
                if error.code is None or isinstance(error.code, int):
                    return protocol.command(invocation_id, I32.decode(int(error.code or 0)))
                return protocol.command(invocation_id, 1, str(error.code))
            return protocol.command(invocation_id, I32.decode(int(status or 0)))
        if name == "Lifecycle":
            starts = about["symbol"] == ACTIVATE
            for handler in self._activate if starts else self._deactivate:
                handler(call)
            if self._panel is not None and starts:
                self._panel.activated()
            return protocol.lifecycle(invocation_id)
        event = about["event"]
        if self._panel is not None:
            self._panel.received(event["kind"], event.get("payload"))
        for kind, handler in self._events:
            if kind in (None, event["kind"]):
                handler(call, event)
        return protocol.event(invocation_id)

    def _answer(self, call: Call, request: dict) -> bytes:
        service = self._services.get(request["service"]["interface_id"])
        operation = request["operation"]
        spec = None if service is None else service.INTERFACE.operations.get(operation)
        if spec is None:
            raise HostError("failed", f"no handler for `{request['service']['interface_id']}` `{operation}`")
        arguments = spec.decode_request(service.INTERFACE.unframe(bytes(request["payload"])))
        if call._streaming != (spec.emits is not None):
            raise ContractError(f"`{operation}` is {'' if spec.emits else 'not '}a streaming operation")
        handler = getattr(service, attribute(operation))
        try:
            result = handler(call, **arguments)
            if spec.emits is not None:
                result = self._follow(call, spec, result)
        except Failed as failed:
            if not isinstance(spec.result, Result):
                raise
            result = failed
        return service.INTERFACE.accept(codec.encode(of(spec.result).encode(result)))

    def _follow(self, call: Call, spec: Operation, events: Any) -> Any:
        """Stream what a handler yields, and take what it returns."""
        if not inspect.isgenerator(events):
            raise TypeError("a streaming operation's handler yields its events")
        try:
            while True:
                if call.cancelled:
                    raise Cancelled
                try:
                    event = next(events)
                except StopIteration as end:
                    return end.value
                call._emit(codec.encode(of(spec.emits).encode(event)))
                self.turn.pass_on(call)
        finally:
            events.close()

    # ── The wire ──

    def _write(self, value: codec.Variant) -> None:
        data = protocol.frame(value)
        with self._writing:
            self._stdout.write(data)
            self._stdout.flush()

    def _call(self, call: Call, request: dict, streaming: bool, timeout: float | None) -> _HostCall:
        if len(request["payload"]) > protocol.MAX_PAYLOAD_BYTES:
            raise HostError("not_dispatched", "the request is over the size limit")
        with self._state:
            if call.cancelled:
                raise Cancelled
            self._calls += 1
            pending = _HostCall(call, self._calls)
            self._asked[pending.number] = pending
        self._write(protocol.host_call(pending.number, call._invocation_id, request, streaming, timeout))
        return pending

    def _finished(self, pending: _HostCall) -> None:
        with self._state:
            self._asked.pop(pending.number, None)
