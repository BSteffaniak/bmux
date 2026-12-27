"""BPDL types in Python: what generated modules describe their contracts with.

A generated module declares plain classes (dataclasses, ``enum.Enum``,
``enum.IntFlag``) and, beside them, how each one crosses the wire. A type here
turns a Python value into a codec value and back, and refuses one that does not
fit: a contract is checked on both sides.

============================  ==========================================
BPDL                          Python
============================  ==========================================
``bool``, ``string``          ``bool``, ``str``
integers, floats              ``int`` (the range is checked), ``float``
``bytes``, ``uuid``           ``bytes``, ``uuid.UUID``
``json``                      what ``json.loads`` gives
``T?``                        ``T | None``
``list``, ``map``, tuple      ``list``, ``dict``, ``tuple``
``unit``                      ``None``
``record``, ``enum``          a dataclass, an ``enum.Enum``
``variant``                   a base class and a dataclass for each case
``result<T, E>``              ``T``; ``E`` is raised as :class:`Failed`
============================  ==========================================
"""

from __future__ import annotations

import dataclasses
import keyword
import math
import struct
import uuid
from typing import Any, Callable

from bmux_ui import codec


class ContractError(ValueError):
    """A value the contract refuses."""


class Failed(Exception):
    """The error of an operation that returns ``result<T, E>``: a client
    raises it for the ``E`` it was answered with, and a service handler raises
    it to answer with one."""

    def __init__(self, error: Any) -> None:
        super().__init__(error)
        self.error = error


class Type:
    """How one BPDL type crosses the wire."""

    def encode(self, value: Any) -> Any:
        raise NotImplementedError

    def decode(self, wire: Any) -> Any:
        raise NotImplementedError

    def absent(self) -> Any:
        """What a field of this type is when a lenient record leaves it out."""
        raise ContractError("missing field")


def of(ty: Any) -> Type:
    """The type of a generated class, or `ty` when it is one already."""
    return ty.__bmux__ if isinstance(ty, type) else ty


def _refuse(expected: str, value: Any) -> ContractError:
    return ContractError(f"expected {expected}, found {type(value).__name__}")


class _Plain(Type):
    def __init__(self, name: str, kind: type, wrap: Callable[[Any], Any], absent: Any) -> None:
        self.name, self.kind, self.wrap, self._absent = name, kind, wrap, absent

    def encode(self, value: Any) -> Any:
        return self.wrap(self.decode(value))

    def decode(self, wire: Any) -> Any:
        # `bool` is an `int` in Python, and never one in a contract.
        if not isinstance(wire, self.kind) or (isinstance(wire, bool) and self.kind is not bool):
            raise _refuse(self.name, wire)
        return wire

    def absent(self) -> Any:
        return self._absent


class _Integer(_Plain):
    def __init__(self, name: str, wrap: Callable[[int], Any], low: int, high: int) -> None:
        super().__init__(name, int, wrap, 0)
        self.low, self.high = low, high

    def decode(self, wire: Any) -> int:
        value = super().decode(wire)
        if not self.low <= value <= self.high:
            raise ContractError(f"{value} is out of range for {self.name}")
        return value


class _Float(Type):
    def __init__(self, name: str, wrap: Callable[[float], Any], layout: str) -> None:
        self.name, self.wrap, self.layout = name, wrap, layout

    def encode(self, value: Any) -> Any:
        number = self.decode(value)
        try:
            struct.pack(self.layout, number)
        except OverflowError:
            raise ContractError(f"{value} is out of range for {self.name}") from None
        return self.wrap(number)

    def decode(self, wire: Any) -> float:
        if isinstance(wire, bool) or not isinstance(wire, (int, float)):
            raise _refuse(self.name, wire)
        try:
            return float(wire)
        except OverflowError:
            raise ContractError(f"an integer is out of range for {self.name}") from None

    def absent(self) -> float:
        return 0.0


class _U128(Type):
    """Written as a decimal string."""

    def encode(self, value: Any) -> str:
        if isinstance(value, bool) or not isinstance(value, int) or not 0 <= value < 1 << 128:
            raise _refuse("u128", value)
        return str(value)

    def decode(self, wire: Any) -> int:
        if not isinstance(wire, str) or not (wire.isascii() and wire.isdigit()):
            raise _refuse("u128", wire)
        return int(wire)

    def absent(self) -> int:
        return 0


class _Char(Type):
    def encode(self, value: Any) -> Any:
        return codec.Char(self.decode(value))

    def decode(self, wire: Any) -> str:
        if not isinstance(wire, str) or len(wire) != 1:
            raise _refuse("char", wire)
        return wire

    def absent(self) -> str:
        return "\0"


class _Bytes(Type):
    """Bytes in one buffer (a field), or as a sequence of ``u8`` (elsewhere)."""

    def __init__(self, buffer: bool) -> None:
        self.buffer = buffer

    def encode(self, value: Any) -> Any:
        if not isinstance(value, (bytes, bytearray)):
            raise _refuse("bytes", value)
        return bytes(value) if self.buffer else [codec.U8(byte) for byte in value]

    def decode(self, wire: Any) -> bytes:
        if not isinstance(wire, (bytes, list)):
            raise _refuse("bytes", wire)
        try:
            return bytes(wire)
        except (TypeError, ValueError) as error:
            raise ContractError("expected bytes") from error

    def absent(self) -> bytes:
        return b""


class _Uuid(Type):
    def encode(self, value: Any) -> Any:
        if not isinstance(value, uuid.UUID):
            raise _refuse("uuid", value)
        return codec.Uuid(value.bytes)

    def decode(self, wire: Any) -> uuid.UUID:
        if not isinstance(wire, bytes) or len(wire) != 16:
            raise _refuse("uuid", wire)
        return uuid.UUID(bytes=wire)

    def absent(self) -> uuid.UUID:
        return uuid.UUID(int=0)


class _Unit(Type):
    def encode(self, value: Any) -> Any:
        if value is not None:
            raise _refuse("unit (None)", value)
        return codec.UNIT_VALUE

    def decode(self, wire: Any) -> None:
        if wire != codec.UNIT_VALUE:
            raise _refuse("unit", wire)


class _Json(Type):
    def encode(self, value: Any) -> Any:
        if value is None:
            return codec.UNIT_VALUE
        if isinstance(value, (bool, str)):
            return value
        if isinstance(value, int):
            wide = U64 if value >= 0 else I64
            return wide.encode(value)
        if isinstance(value, float):
            if not math.isfinite(value):
                raise ContractError("JSON has no infinity and no NaN")
            return codec.F64(value)
        if isinstance(value, (list, tuple)):
            return [self.encode(item) for item in value]
        if isinstance(value, dict):
            return codec.Map({STRING.encode(key): self.encode(item) for key, item in value.items()})
        raise _refuse("JSON", value)

    def decode(self, wire: Any) -> Any:
        if wire is None or wire == codec.UNIT_VALUE:
            return None
        if isinstance(wire, list):
            return [self.decode(item) for item in wire]
        if isinstance(wire, dict):
            return {key: self.decode(item) for key, item in wire.items()}
        if isinstance(wire, (bool, int, float, str)):
            return wire
        raise _refuse("JSON", wire)

    def absent(self) -> None:
        return None


BOOL = _Plain("bool", bool, bool, False)
STRING = _Plain("string", str, str, "")
U8 = _Integer("u8", codec.U8, 0, (1 << 8) - 1)
U16 = _Integer("u16", codec.U16, 0, (1 << 16) - 1)
U32 = _Integer("u32", codec.U32, 0, (1 << 32) - 1)
U64 = _Integer("u64", codec.U64, 0, (1 << 64) - 1)
I8 = _Integer("i8", codec.I8, -(1 << 7), (1 << 7) - 1)
I16 = _Integer("i16", codec.I16, -(1 << 15), (1 << 15) - 1)
I32 = _Integer("i32", codec.I32, -(1 << 31), (1 << 31) - 1)
I64 = _Integer("i64", codec.I64, -(1 << 63), (1 << 63) - 1)
U128 = _U128()
F32 = _Float("f32", codec.F32, "<f")
F64 = _Float("f64", codec.F64, "<d")
CHAR = _Char()
BYTES = _Bytes(buffer=True)
BYTE_LIST = _Bytes(buffer=False)
UUID = _Uuid()
UNIT = _Unit()
JSON = _Json()


class Option(Type):
    def __init__(self, inner: Any) -> None:
        self.inner = inner

    def encode(self, value: Any) -> Any:
        return None if value is None else codec.Some(of(self.inner).encode(value))

    def decode(self, wire: Any) -> Any:
        return None if wire is None else of(self.inner).decode(wire)

    def absent(self) -> None:
        return None


class List(Type):
    def __init__(self, inner: Any) -> None:
        self.inner = inner

    def encode(self, value: Any) -> list:
        if not isinstance(value, (list, tuple)):
            raise _refuse("a list", value)
        return [of(self.inner).encode(item) for item in value]

    def decode(self, wire: Any) -> list:
        if not isinstance(wire, list):
            raise _refuse("a list", wire)
        return [of(self.inner).decode(item) for item in wire]

    def absent(self) -> list:
        return []


class Map(Type):
    def __init__(self, key: Any, value: Any) -> None:
        self.key, self.value = key, value

    def encode(self, value: Any) -> Any:
        if not isinstance(value, dict):
            raise _refuse("a map", value)
        key, inner = of(self.key), of(self.value)
        return codec.Map({key.encode(name): inner.encode(item) for name, item in value.items()})

    def decode(self, wire: Any) -> dict:
        if not isinstance(wire, dict):
            raise _refuse("a map", wire)
        key, inner = of(self.key), of(self.value)
        return {key.decode(name): inner.decode(item) for name, item in wire.items()}

    def absent(self) -> dict:
        return {}


class Tuple(Type):
    def __init__(self, *items: Any) -> None:
        self.items = items

    def _each(self, values: Any, step: str) -> list:
        if not isinstance(values, (list, tuple)) or len(values) != len(self.items):
            raise ContractError(f"expected {len(self.items)} values")
        return [getattr(of(item), step)(value) for item, value in zip(self.items, values)]

    def encode(self, value: Any) -> list:
        return self._each(value, "encode")

    def decode(self, wire: Any) -> tuple:
        return tuple(self._each(wire, "decode"))


class Result(Type):
    """``result<T, E>``: `encode` takes a ``T`` or a :class:`Failed`, and
    `decode` returns the one or raises the other."""

    def __init__(self, ok: Any, error: Any) -> None:
        self.ok, self.error = ok, error

    def encode(self, value: Any) -> Any:
        if isinstance(value, Failed):
            return codec.Variant("Err", of(self.error).encode(value.error))
        return codec.Variant("Ok", of(self.ok).encode(value))

    def decode(self, wire: Any) -> Any:
        if not isinstance(wire, codec.Variant) or wire.name not in ("Ok", "Err"):
            raise _refuse("a result", wire)
        if wire.name == "Err":
            raise Failed(of(self.error).decode(wire.value))
        return of(self.ok).decode(wire.value)


_REQUIRED = object()


@dataclasses.dataclass(frozen=True)
class Field:
    """A field of a record, a variant's case or an operation's parameters."""

    name: str
    type: Any
    # What an absent field is: `@default`.
    default: Any = _REQUIRED
    # Whether `None` is left out (every `T?` without a literal default).
    omit: bool = False


class Fields:
    """The fields of one struct, and what may be absent from it."""

    def __init__(self, fields: tuple[Field, ...], *, strict: bool = False, lenient: bool = False) -> None:
        self.fields, self.strict, self.lenient = fields, strict, lenient

    def encode(self, value: Callable[[str], Any]) -> dict:
        wire = {}
        for field in self.fields:
            item = value(field.name)
            if item is None and field.omit:
                continue
            try:
                wire[field.name] = of(field.type).encode(item)
            except ContractError as error:
                raise ContractError(f"{field.name}: {error}") from None
        return wire

    def decode(self, wire: Any, besides: tuple[str, ...] = ()) -> dict:
        if not isinstance(wire, dict):
            raise _refuse("a record", wire)
        if self.strict:
            known = {field.name for field in self.fields}.union(besides)
            for name in wire:
                if name not in known:
                    raise ContractError(f"unknown field `{name}`")
        values = {}
        for field in self.fields:
            try:
                if field.name in wire:
                    values[field.name] = of(field.type).decode(wire[field.name])
                elif field.default is not _REQUIRED:
                    values[field.name] = _fresh(field.default)
                elif field.omit:
                    values[field.name] = None
                elif self.lenient:
                    values[field.name] = of(field.type).absent()
                else:
                    raise ContractError("missing field")
            except ContractError as error:
                raise ContractError(f"{field.name}: {error}") from None
        return values


def _fresh(default: Any) -> Any:
    return default() if callable(default) else default


def _named(values: dict) -> dict:
    """Wire names to the attributes of a generated class."""
    return {attribute(name): value for name, value in values.items()}


def attribute(name: str) -> str:
    """The Python name of a wire name: a keyword gets a trailing ``_``."""
    name = name.replace("-", "_")
    return f"{name}_" if keyword.iskeyword(name) or name == "self" else name


def _attributes(value: Any) -> Callable[[str], Any]:
    return lambda name: getattr(value, attribute(name))


class Record(Type):
    def __init__(self, cls: type, *fields: Field, strict: bool = False) -> None:
        self.cls = cls
        self.fields = Fields(fields, strict=strict, lenient=not strict)

    def encode(self, value: Any) -> dict:
        if not isinstance(value, self.cls):
            raise _refuse(self.cls.__name__, value)
        return self.fields.encode(_attributes(value))

    def decode(self, wire: Any) -> Any:
        return self.cls(**_named(self.fields.decode(wire)))


class Enum(Type):
    def __init__(self, cls: type) -> None:
        self.cls = cls

    def encode(self, value: Any) -> Any:
        if not isinstance(value, self.cls):
            raise _refuse(self.cls.__name__, value)
        return codec.Variant(value.value)

    def decode(self, wire: Any) -> Any:
        try:
            return self.cls(wire.name if isinstance(wire, codec.Variant) else wire)
        except ValueError:
            raise ContractError(f"not a case of {self.cls.__name__}: {wire!r}") from None


class Flags(Type):
    def __init__(self, cls: type) -> None:
        self.cls = cls

    def encode(self, value: Any) -> Any:
        return U64.encode(int(value))

    def decode(self, wire: Any) -> Any:
        return self.cls(U64.decode(wire))


class Case:
    """One case of a variant: its class, and the fields or the value it has."""

    def __init__(self, name: str, cls: type, *fields: Field, value: Any = None) -> None:
        self.name, self.cls, self.plain, self.value = name, cls, fields, value


class Variant(Type):
    """A variant, tagged externally unless `tag` (and `content`) say how."""

    def __init__(
        self,
        cls: type,
        *cases: Case,
        strict: bool = False,
        tag: str | None = None,
        content: str | None = None,
    ) -> None:
        self.cls, self.tag, self.content, self.strict = cls, tag, content, strict
        self.cases = cases
        self.by_name = {case.name: case for case in cases}

    def _fields(self, case: Case) -> Fields:
        return Fields(case.plain, strict=self.strict)

    def _case_of(self, value: Any) -> Case:
        for case in self.cases:
            if type(value) is case.cls:
                return case
        raise _refuse(f"a case of {self.cls.__name__}", value)

    def encode(self, value: Any) -> Any:
        case = self._case_of(value)
        if case.value is not None:
            payload = of(case.value).encode(value.value)
        else:
            payload = self._fields(case).encode(_attributes(value))
        bare = case.value is None and not case.plain
        if self.tag is None:
            if bare:
                return codec.Variant(case.name)
            if case.value is not None:
                return codec.Variant(case.name, payload)
            return codec.Variant(case.name, fields=payload)
        if self.content is None:
            return {self.tag: case.name, **payload}
        tagged = {self.tag: codec.Variant(case.name)}
        return tagged if bare else {**tagged, self.content: payload}

    def _find(self, name: Any) -> Case:
        name = name.name if isinstance(name, codec.Variant) else name
        case = self.by_name.get(name)
        if case is None:
            raise ContractError(f"not a case of {self.cls.__name__}: {name!r}")
        return case

    def decode(self, wire: Any) -> Any:
        if self.tag is None:
            if not isinstance(wire, codec.Variant):
                raise _refuse(f"a case of {self.cls.__name__}", wire)
            case = self._find(wire)
            payload = wire.fields if case.value is None else wire.value
            return self._build(case, {} if payload is None else payload)
        if not isinstance(wire, dict) or self.tag not in wire:
            raise ContractError(f"expected a record tagged by `{self.tag}`")
        case = self._find(wire[self.tag])
        if self.content is None:
            if case.value is None:
                return self._build(case, wire, (self.tag,))
            # The value's own fields lie beside the tag.
            return self._build(case, {name: item for name, item in wire.items() if name != self.tag})
        if self.strict and set(wire) - {self.tag, self.content}:
            raise ContractError("unknown field")
        if case.value is not None and self.content not in wire:
            return case.cls(of(case.value).absent())
        return self._build(case, wire.get(self.content, {}))

    def _build(self, case: Case, payload: Any, besides: tuple[str, ...] = ()) -> Any:
        if case.value is not None:
            return case.cls(of(case.value).decode(payload))
        fields = self._fields(case)
        return case.cls(**_named(fields.decode(payload, besides)))


@dataclasses.dataclass(frozen=True)
class Operation:
    """One operation: its parameters, what it returns, what it streams."""

    params: tuple[Field, ...]
    result: Any
    emits: Any = None

    def encode_request(self, arguments: dict) -> bytes:
        if not self.params:
            return codec.encode(codec.UNIT_VALUE)
        return codec.encode(Fields(self.params).encode(arguments.__getitem__))

    def decode_request(self, payload: bytes) -> dict:
        wire = codec.decode(payload)
        if not self.params:
            UNIT.decode(wire)
            return {}
        fields = Fields(self.params)
        return _named(fields.decode(wire))


CONTRACT_REQUEST = b"BMUX-BPDL-CHECKED-2\0"
CONTRACT_ACCEPTED = b"BMUX-BPDL-ACCEPTED-2\0"


@dataclasses.dataclass(frozen=True)
class Interface:
    """An interface and the identity of its contract. Both sides of a call
    name that identity, and one with another is refused."""

    id: str
    kind: str
    contract: bytes
    operations: dict[str, Operation]
    capability: str | None = None

    def frame(self, payload: bytes) -> bytes:
        name = self.id.encode("utf-8")
        return CONTRACT_REQUEST + len(name).to_bytes(2, "little") + name + self.contract + payload

    def unframe(self, frame: bytes) -> bytes:
        if not frame.startswith(CONTRACT_REQUEST):
            raise ContractError(f"`{self.id}` takes calls checked against its contract only")
        at = len(CONTRACT_REQUEST)
        size = int.from_bytes(frame[at : at + 2], "little")
        name, rest = frame[at + 2 : at + 2 + size], frame[at + 2 + size :]
        if name != self.id.encode("utf-8") or rest[:32] != self.contract:
            raise ContractError(f"the caller has another contract of `{self.id}`")
        return rest[32:]

    def accept(self, payload: bytes) -> bytes:
        return CONTRACT_ACCEPTED + payload

    def accepted(self, frame: bytes) -> bytes:
        if not frame.startswith(CONTRACT_ACCEPTED):
            raise ContractError(f"the provider of `{self.id}` did not accept its contract")
        return frame[len(CONTRACT_ACCEPTED) :]
