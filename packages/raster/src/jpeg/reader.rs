//! A byte cursor over the whole file. Like a seekable stream, its position may
//! move past the end: reads there return nothing (or zero), never panic.

pub(super) struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub(super) const fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    pub(super) const fn is_eof(&self) -> bool {
        self.position >= self.data.len()
    }

    /// The bytes from the position on (empty past the end).
    fn rest(&self) -> &'a [u8] {
        self.data.get(self.position..).unwrap_or(&[])
    }

    pub(super) const fn skip(&mut self, count: usize) {
        self.position = self.position.saturating_add(count);
    }

    pub(super) const fn rewind(&mut self, count: usize) {
        self.position = self.position.saturating_sub(count);
    }

    /// The next byte, or zero (without advancing) at the end.
    pub(super) fn byte_or_zero(&mut self) -> u8 {
        match self.rest().first() {
            Some(&byte) => {
                self.position += 1;
                byte
            }
            None => 0,
        }
    }

    pub(super) fn byte(&mut self) -> Result<u8, &'static str> {
        let byte = *self.rest().first().ok_or(TRUNCATED)?;
        self.position += 1;
        Ok(byte)
    }

    pub(super) fn bytes<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let bytes = *self.rest().first_chunk::<N>().ok_or(TRUNCATED)?;
        self.position += N;
        Ok(bytes)
    }

    pub(super) fn u16(&mut self) -> Result<u16, &'static str> {
        self.bytes::<2>().map(u16::from_be_bytes)
    }

    /// A big-endian u16 from what remains: a lone last byte is the high byte.
    pub(super) fn u16_or_partial(&mut self) -> u16 {
        let rest = self.rest();
        let (value, used) = match rest {
            [high, low, ..] => (u16::from_be_bytes([*high, *low]), 2),
            [high] => (u16::from(*high) << 8, 1),
            [] => (0, 0),
        };
        self.position += used;
        value
    }

    pub(super) fn fill(&mut self, out: &mut [u8]) -> Result<(), &'static str> {
        let source = self.rest().get(..out.len()).ok_or(TRUNCATED)?;
        out.copy_from_slice(source);
        self.position += out.len();
        Ok(())
    }

    /// The next `count` bytes without consuming them.
    pub(super) fn peek(&self, count: usize) -> Result<&'a [u8], &'static str> {
        self.rest().get(..count).ok_or(TRUNCATED)
    }
}

const TRUNCATED: &str = "truncated JPEG";
