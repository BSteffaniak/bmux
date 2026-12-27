"""The bmux service codec (typed-stable mode), in Python.

Every value starts with a type tag. Integers are LEB128 varints (signed ones
zigzag-encoded first), strings and bytes are length-prefixed, structs are a
field count then (field name, value) pairs, and enum values are the variant
name then how many values follow. The tag says which: a unit variant is
``ENUM`` with none, a struct variant ``NAMED_VARIANT`` with (field name,
value) pairs, a newtype or tuple variant ``POSITIONAL_VARIANT`` with values. Field names and variant names make the format tolerant: a decoder
fills fields the encoder left out with their defaults.

Python values map to codec values like this:

- ``bool``, ``str``, ``bytes``, ``list`` (a sequence), ``None`` (``Option::None``)
- ``Some(value)`` for ``Option::Some``
- ``U8``/``U16``/``U32``/``U64``/``I8``/``I16``/``I32``/``I64`` for integers
  (Rust types are fixed; the wrapper says which), ``F64`` and ``F32`` for floats
- ``Char(text)`` for one character, ``UNIT_VALUE`` for Rust's ``()``
- ``dict`` for a struct (field name to value)
- ``Variant(name)``, ``Variant(name, value)`` or ``Variant(name, fields={...})``
  for an enum value
- ``Map({...})`` for a map
- ``Uuid(bytes16)`` for a UUID (sixteen raw bytes)

Decoding returns the same shapes, with plain ``int`` for every integer.
"""

from __future__ import annotations

import struct
from dataclasses import dataclass, field
from typing import Any

UNIT, BOOL, I8_TAG, I16_TAG, I32_TAG, I64_TAG = 0, 1, 2, 3, 4, 5
U8_TAG, U16_TAG, U32_TAG, U64_TAG, F32_TAG, F64_TAG = 6, 7, 8, 9, 10, 11
CHAR, STRING, BYTES, NONE, SOME, SEQ, MAP, STRUCT, ENUM = 12, 13, 14, 15, 16, 17, 18, 19, 20
NAMED_VARIANT, POSITIONAL_VARIANT = 21, 22


class _Int(int):
    TAG = 0
    SIGNED = False


class U8(_Int):
    TAG = U8_TAG


class U16(_Int):
    TAG = U16_TAG


class U32(_Int):
    TAG = U32_TAG


class U64(_Int):
    TAG = U64_TAG


class I8(_Int):
    TAG = I8_TAG
    SIGNED = True


class I16(_Int):
    TAG = I16_TAG
    SIGNED = True


class I32(_Int):
    TAG = I32_TAG
    SIGNED = True


class I64(_Int):
    TAG = I64_TAG
    SIGNED = True


class F64(float):
    pass


class F32(float):
    pass


class Char(str):
    pass


@dataclass(frozen=True)
class Some:
    value: Any


@dataclass(frozen=True)
class Uuid:
    """A UUID: sixteen raw bytes (how a UUID is serialized in binary form)."""

    raw: bytes


@dataclass(frozen=True)
class Map:
    entries: dict


_NO_VALUE = object()


@dataclass(frozen=True)
class Variant:
    """An enum value: a unit variant, a newtype variant (``value``) or a
    struct variant (``fields``)."""

    name: str
    value: Any = _NO_VALUE
    fields: dict | None = field(default=None)


# Rust's `()`, which is no enum value but decodes to one.
UNIT_VALUE = Variant("()")


def _varint(value: int) -> bytes:
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def _zigzag(value: int) -> int:
    return (value << 1) ^ (value >> 63)


def _raw_str(value: str) -> bytes:
    data = value.encode("utf-8")
    return _varint(len(data)) + data


def encode(value: Any) -> bytes:
    """Encode `value` in the typed-stable service codec."""
    out = bytearray()
    _encode_into(out, value)
    return bytes(out)


def _encode_into(out: bytearray, value: Any) -> None:
    if value is None:
        out.append(NONE)
    elif isinstance(value, bool):
        out += bytes([BOOL, 1 if value else 0])
    elif isinstance(value, U8):
        out += bytes([U8_TAG, int(value) & 0xFF])
    elif isinstance(value, _Int):
        out.append(value.TAG)
        out += _varint(_zigzag(int(value)) if value.SIGNED else int(value))
    elif isinstance(value, int):
        raise TypeError(f"say which integer type {value!r} is (U16, U32, I32, ...)")
    elif isinstance(value, F32):
        out.append(F32_TAG)
        out += struct.pack("<f", value)
    elif isinstance(value, float):
        out.append(F64_TAG)
        out += struct.pack("<d", value)
    elif isinstance(value, Char):
        out.append(CHAR)
        out += _varint(ord(value))
    elif isinstance(value, str):
        out.append(STRING)
        out += _raw_str(value)
    elif isinstance(value, Uuid):
        out.append(BYTES)
        out += _varint(len(value.raw)) + value.raw
    elif isinstance(value, (bytes, bytearray)):
        out.append(BYTES)
        out += _varint(len(value)) + bytes(value)
    elif isinstance(value, Some):
        out.append(SOME)
        _encode_into(out, value.value)
    elif isinstance(value, list):
        out.append(SEQ)
        out += _varint(len(value))
        for item in value:
            _encode_into(out, item)
    elif isinstance(value, Map):
        out.append(MAP)
        out += _varint(len(value.entries))
        for key, item in value.entries.items():
            _encode_into(out, key)
            _encode_into(out, item)
    elif value == UNIT_VALUE:
        out.append(UNIT)
    elif isinstance(value, Variant):
        if value.fields is not None:
            out.append(NAMED_VARIANT)
            out += _raw_str(value.name)
            out += _varint(len(value.fields))
            for name, item in value.fields.items():
                out += _raw_str(name)
                _encode_into(out, item)
        elif value.value is _NO_VALUE:
            out.append(ENUM)
            out += _raw_str(value.name)
            out += _varint(0)
        else:
            out.append(POSITIONAL_VARIANT)
            out += _raw_str(value.name)
            out += _varint(1)
            _encode_into(out, value.value)
    elif isinstance(value, dict):
        out.append(STRUCT)
        out += _varint(len(value))
        for name, item in value.items():
            out += _raw_str(name)
            _encode_into(out, item)
    else:
        raise TypeError(f"cannot encode {type(value).__name__}")


class _Reader:
    def __init__(self, data: bytes) -> None:
        self.data = data
        self.at = 0

    def byte(self) -> int:
        if self.at >= len(self.data):
            raise ValueError("truncated value")
        value = self.data[self.at]
        self.at += 1
        return value

    def take(self, count: int) -> bytes:
        if self.at + count > len(self.data):
            raise ValueError("truncated value")
        value = self.data[self.at : self.at + count]
        self.at += count
        return value

    def varint(self) -> int:
        result = 0
        shift = 0
        while True:
            byte = self.byte()
            result |= (byte & 0x7F) << shift
            if byte & 0x80 == 0:
                return result
            shift += 7

    def raw_str(self) -> str:
        return self.take(self.varint()).decode("utf-8")


def decode(data: bytes) -> Any:
    """Decode one typed-stable value."""
    reader = _Reader(data)
    value = _decode(reader)
    if reader.at != len(data):
        raise ValueError("trailing bytes after the value")
    return value


def _unzigzag(value: int) -> int:
    return (value >> 1) ^ -(value & 1)


def _decode(reader: _Reader) -> Any:
    tag = reader.byte()
    if tag == UNIT:
        return UNIT_VALUE
    if tag == BOOL:
        return reader.byte() != 0
    if tag == U8_TAG:
        return reader.byte()
    if tag in (U16_TAG, U32_TAG, U64_TAG):
        return reader.varint()
    if tag in (I8_TAG, I16_TAG, I32_TAG, I64_TAG):
        return _unzigzag(reader.varint())
    if tag == F32_TAG:
        return struct.unpack("<f", reader.take(4))[0]
    if tag == F64_TAG:
        return struct.unpack("<d", reader.take(8))[0]
    if tag == CHAR:
        return chr(reader.varint())
    if tag == STRING:
        return reader.raw_str()
    if tag == BYTES:
        return reader.take(reader.varint())
    if tag == NONE:
        return None
    if tag == SOME:
        return _decode(reader)
    if tag == SEQ:
        return [_decode(reader) for _ in range(reader.varint())]
    if tag == MAP:
        count = reader.varint()
        entries = {}
        for _ in range(count):
            key = _decode(reader)
            entries[key if not isinstance(key, list) else tuple(key)] = _decode(reader)
        return entries
    if tag == STRUCT:
        count = reader.varint()
        return {reader.raw_str(): _decode(reader) for _ in range(count)}
    if tag == ENUM:
        name = reader.raw_str()
        if reader.varint() != 0:
            # Only an older writer puts a payload here, without saying
            # whether it is named or positional.
            raise ValueError(f"variant {name!r} has a payload of unstated shape")
        return Variant(name)
    if tag == NAMED_VARIANT:
        name = reader.raw_str()
        count = reader.varint()
        return Variant(name, fields={reader.raw_str(): _decode(reader) for _ in range(count)})
    if tag == POSITIONAL_VARIANT:
        name = reader.raw_str()
        count = reader.varint()
        values = [_decode(reader) for _ in range(count)]
        return Variant(name, values[0] if count == 1 else values)
    raise ValueError(f"unknown type tag {tag}")
