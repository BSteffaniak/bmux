# bmux_keyboard

Key types and keyboard protocol encoding/decoding for bmux.

## Overview

Defines canonical key types and provides encoders for multiple terminal keyboard
protocols. The `legacy` module handles traditional VT/xterm escape sequences,
while the `csi_u` module (behind the `csi-u` feature) implements the modern
Kitty keyboard protocol. The `encode` module selects the appropriate encoding
based on terminal capabilities.

## Features

- Canonical key types independent of any terminal protocol
- Legacy VT/xterm escape sequence encoding and decoding
- Kitty keyboard protocol (CSI u) encoding and decoding (`csi-u` feature)
- Unified encoding entry point that selects protocol automatically
- Modifier key support (Shift, Ctrl, Alt, Super, Hyper, Meta)

## Core Types

- **`KeyCode`**: Platform-neutral key identifier (`Char`, `Enter`, `Esc`, `Tab`, `F(n)`, arrows, etc.)
- **`Modifiers`**: Bitflag set of active modifier keys
- **`KeyStroke`**: A `KeyCode` combined with `Modifiers`

## Modules

- **`legacy`**: VT/xterm sequence encoding and decoding
- **`csi_u`**: Kitty keyboard protocol (CSI u) encoding and decoding
- **`encode`**: Unified entry point that picks the right encoder:
  `encode_key_event` encodes a press, repeat or release for the kitty keyboard
  flags a pane's program pushed (`csi_u::encode_progressive`: disambiguate,
  event types, alternate keys, all keys as escape codes, associated text), and
  exactly the legacy bytes, without releases, for a program that pushed none
- **`types`**: Core type definitions

## Usage

```rust
use bmux_keyboard::{KeyCode, KeyEventKind, KeyStroke};
use bmux_keyboard::encode;

let stroke = KeyStroke::simple(KeyCode::Char('w'));
let modes = encode::KeyEncodingModes::default();
// A program that never pushed kitty keyboard flags: legacy bytes, no release.
assert_eq!(
    encode::encode_key_event(&stroke, KeyEventKind::Press, false, modes, 0),
    Some(b"w".to_vec())
);
assert_eq!(encode::encode_key_event(&stroke, KeyEventKind::Release, false, modes, 0), None);
// One that pushed `CSI > 3 u` (disambiguate, event types) gets the release.
assert_eq!(
    encode::encode_key_event(&stroke, KeyEventKind::Release, false, modes, 3),
    Some(b"\x1b[119;1:3u".to_vec())
);
```
