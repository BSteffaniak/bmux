//! Bounds-checked big-endian reading of font data. Every read returns `None` past the end,
//! so corrupted fonts degrade to missing data instead of panics.

/// A four-byte OpenType table or feature tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Tag(pub [u8; 4]);

impl Tag {
    /// A tag from its four ASCII bytes.
    #[must_use]
    pub const fn new(bytes: &[u8; 4]) -> Self {
        Self(*bytes)
    }

    /// A tag from a string, padded with spaces (`"kern"`, `"cv1"` becomes `"cv1 "`).
    #[must_use]
    pub fn from_str_padded(text: &str) -> Self {
        let mut bytes = [b' '; 4];
        for (slot, byte) in bytes.iter_mut().zip(text.bytes()) {
            *slot = byte;
        }
        Self(bytes)
    }

    /// The tag as a big-endian integer.
    #[must_use]
    pub const fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }
}

impl std::fmt::Display for Tag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for &b in &self.0 {
            let c = if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '?'
            };
            write!(f, "{c}")?;
        }
        Ok(())
    }
}

/// A cursor over a byte slice.
#[derive(Debug, Clone, Copy)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `data`.
    #[must_use]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// A reader at `offset` into `data` (empty when out of range).
    #[must_use]
    pub fn at(data: &'a [u8], offset: usize) -> Self {
        Self {
            data: data.get(offset..).unwrap_or(&[]),
            pos: 0,
        }
    }

    /// Current position.
    #[must_use]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// Move to an absolute position.
    pub const fn seek(&mut self, pos: usize) {
        self.pos = pos;
    }

    /// Skip `n` bytes.
    pub const fn skip(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n);
    }

    /// The remaining bytes.
    #[must_use]
    pub fn rest(&self) -> &'a [u8] {
        self.data.get(self.pos..).unwrap_or(&[])
    }

    /// The underlying data.
    #[must_use]
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Read `n` bytes.
    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let out = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(out)
    }

    /// Read a byte.
    pub fn u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    /// Read a signed byte.
    pub fn i8(&mut self) -> Option<i8> {
        self.u8().map(u8::cast_signed)
    }

    /// Read a big-endian `u16`.
    pub fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    /// Read a big-endian `i16`.
    pub fn i16(&mut self) -> Option<i16> {
        self.u16().map(u16::cast_signed)
    }

    /// Read a big-endian 24-bit value.
    pub fn u24(&mut self) -> Option<u32> {
        self.bytes(3)
            .map(|b| (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]))
    }

    /// Read a big-endian `u32`.
    pub fn u32(&mut self) -> Option<u32> {
        self.bytes(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Read a big-endian `i32`.
    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(u32::cast_signed)
    }

    /// Read a 16.16 fixed-point number.
    pub fn fixed(&mut self) -> Option<f32> {
        #[allow(clippy::cast_precision_loss)] // 16.16 fixed fits f32's range; low bits are noise.
        self.i32().map(|v| v as f32 / 65536.0)
    }

    /// Read a 2.14 fixed-point number.
    pub fn f2dot14(&mut self) -> Option<f32> {
        self.i16().map(|v| f32::from(v) / 16384.0)
    }

    /// Read a tag.
    pub fn tag(&mut self) -> Option<Tag> {
        self.bytes(4).map(|b| Tag([b[0], b[1], b[2], b[3]]))
    }
}

/// Read a big-endian `u16` at `offset`.
#[must_use]
pub fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    let b = data.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

/// Read a big-endian `i16` at `offset`.
#[must_use]
pub fn i16_at(data: &[u8], offset: usize) -> Option<i16> {
    u16_at(data, offset).map(u16::cast_signed)
}

/// Read a big-endian `u32` at `offset`.
#[must_use]
pub fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let b = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// The sub-slice `data[offset..offset + len]`, if in range.
#[must_use]
pub fn slice(data: &[u8], offset: usize, len: usize) -> Option<&[u8]> {
    data.get(offset..offset.checked_add(len)?)
}

/// The sub-slice from `offset` to the end, if in range.
#[must_use]
pub fn tail(data: &[u8], offset: usize) -> Option<&[u8]> {
    data.get(offset..)
}
