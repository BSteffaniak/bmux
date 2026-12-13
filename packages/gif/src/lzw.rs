//! GIF's variable-width LZW (least significant bit first, codes of up to 12 bits).
//!
//! The decoder is resumable: it stops when its output slice is full and keeps the
//! word it was writing for the next call. Where it stops reading codes, and so
//! which trailing codes of a stream it ever looks at, is part of what a GIF
//! decoder accepts; it reads a burst of up to [`BURST`] codes from its 64-bit bit
//! buffer at a time and examines the code after a burst that fills the output.

const MAX_CODE_SIZE: u8 = 12;
const MAX_ENTRIES: usize = 1 << MAX_CODE_SIZE;
/// Codes decoded together when none of them changes the decoder's state.
const BURST: usize = 6;

/// Why a decode step stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    /// Input was consumed or output produced; call again.
    Ok,
    /// The end code was read; nothing more will be decoded.
    Done,
    /// Nothing could be decoded from the input given.
    NoProgress,
}

/// A code that refers to no table entry yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InvalidCode;

/// The outcome of one [`Decoder::decode`] call.
pub(super) struct Step {
    pub consumed_in: usize,
    pub consumed_out: usize,
    pub status: Result<Status, InvalidCode>,
}

/// One table entry: its last byte, its prefix code and its first byte.
#[derive(Clone, Copy)]
struct Link {
    prev: u16,
    byte: u8,
    first: u8,
}

impl Link {
    const fn base(byte: u8) -> Self {
        Self {
            prev: 0,
            byte,
            first: byte,
        }
    }
}

/// The previously decoded code, from which the next entry is derived.
#[derive(Clone, Copy)]
struct Derivation {
    code: u16,
    first: u8,
}

impl Derivation {
    const fn derive(self, byte: u8) -> Link {
        Link {
            prev: self.code,
            byte,
            first: self.first,
        }
    }
}

/// Codes packed least significant bit first.
struct Bits {
    code_size: u8,
    code_mask: u16,
    buffer: u64,
    bits: u8,
}

impl Bits {
    const fn new(min_size: u8) -> Self {
        Self {
            code_size: min_size + 1,
            code_mask: (1 << (min_size + 1)) - 1,
            buffer: 0,
            bits: 0,
        }
    }

    /// Restart the code width; buffered bits are kept.
    const fn reset(&mut self, min_size: u8) {
        self.code_size = min_size + 1;
        self.code_mask = (1 << self.code_size) - 1;
    }

    fn next_symbol(&mut self, input: &mut &[u8]) -> Option<u16> {
        if self.bits < self.code_size {
            self.refill(input);
        }
        if self.bits < self.code_size {
            return None;
        }
        let code = self.buffer & u64::from(self.code_mask);
        self.buffer >>= self.code_size;
        self.bits -= self.code_size;
        u16::try_from(code).ok()
    }

    const fn bump_code_size(&mut self) {
        self.code_size += 1;
        self.code_mask = (self.code_mask << 1) | 1;
    }

    /// Take whole bytes from `input` until the 64-bit buffer is full.
    fn refill(&mut self, input: &mut &[u8]) {
        let wish = usize::from((64 - self.bits) / 8);
        let take = wish.min(input.len());
        let mut bytes = [0; 8];
        bytes[..take].copy_from_slice(&input[..take]);
        *input = &input[take..];
        self.buffer |= u64::from_le_bytes(bytes)
            .checked_shl(u32::from(self.bits))
            .unwrap_or(0);
        // At most 64 bits: `take` is bounded by the free whole bytes.
        self.bits += u8::try_from(take * 8).unwrap_or(0);
    }

    /// The codes available in the buffer, without consuming them.
    fn peek(&self, codes: &mut [u16; BURST]) -> usize {
        let mut buffer = self.buffer;
        let mask = u64::from(self.code_mask);
        let mut consumed = 0;
        let mut count = 0;
        for code in codes {
            let after = consumed + self.code_size;
            if after > self.bits {
                break;
            }
            count += 1;
            consumed = after;
            *code = u16::try_from(buffer & mask).unwrap_or(0);
            buffer >>= self.code_size;
        }
        count
    }

    fn consume(&mut self, count: u8) {
        let bits = self.code_size.saturating_mul(count);
        if bits >= self.bits {
            self.buffer = 0;
        } else {
            self.buffer >>= bits;
        }
        self.bits = self.bits.saturating_sub(bits);
    }
}

/// The decoded words: entry links and their lengths.
struct Table {
    links: Vec<Link>,
    depths: Vec<u16>,
}

impl Table {
    fn new() -> Self {
        Self {
            links: Vec::with_capacity(MAX_ENTRIES),
            depths: Vec::with_capacity(MAX_ENTRIES),
        }
    }

    /// Drop every derived entry.
    fn clear(&mut self, min_size: u8) {
        let base = (1 << min_size) + 2;
        self.links.truncate(base);
        self.depths.truncate(base);
    }

    /// The literals, then the clear and end codes.
    fn init(&mut self, min_size: u8) {
        self.links.clear();
        self.depths.clear();
        for literal in 0..(1_u16 << min_size) {
            // Literals beyond 255 (a minimum code size of 9 or more) keep their low byte.
            self.links.push(Link::base(literal.to_le_bytes()[0]));
            self.depths.push(1);
        }
        for _special in 0..2 {
            self.links.push(Link::base(0));
            self.depths.push(0);
        }
    }

    const fn is_full(&self) -> bool {
        self.links.len() >= MAX_ENTRIES
    }

    fn depth(&self, code: u16) -> u16 {
        self.depths[usize::from(code)]
    }

    fn derive(&mut self, from: Derivation, byte: u8) {
        let depth = self.depth(from.code) + 1;
        self.links.push(from.derive(byte));
        self.depths.push(depth);
    }

    /// Derive one entry per code of a burst, each from the code before it.
    fn derive_burst(&mut self, from: &mut Derivation, burst: &[u16], first: &[u8]) {
        let mut depth_of = from.code;
        for &code in burst {
            let depth = self.depth(depth_of) + 1;
            self.depths.push(depth);
            depth_of = code;
        }
        for (&code, &first) in burst.iter().zip(first) {
            self.links.push(from.derive(first));
            from.code = code;
            from.first = first;
        }
    }

    /// Write the word for `code` (exactly its depth in bytes) and return its first byte.
    fn reconstruct(&self, code: u16, out: &mut [u8]) -> u8 {
        let table = &self.links[..=usize::from(code)];
        let first = table[usize::from(code)].first;
        let mut at = code;
        for byte in out.iter_mut().rev() {
            let entry = table[usize::from(at)];
            at = code.min(entry.prev);
            *byte = entry.byte;
        }
        first
    }
}

/// A word that did not fit the output, written out by the next call.
struct Pending {
    bytes: Box<[u8]>,
    read: usize,
    write: usize,
}

impl Pending {
    fn new() -> Self {
        Self {
            bytes: vec![0; MAX_ENTRIES].into_boxed_slice(),
            read: 0,
            write: 0,
        }
    }

    /// The word `cSc` for a held word `cS`.
    fn fill_repeat(&mut self) -> u8 {
        self.bytes[self.write] = self.bytes[0];
        self.write += 1;
        self.read = 0;
        self.bytes[0]
    }

    fn fill(&mut self, table: &Table, code: u16) -> u8 {
        let depth = usize::from(table.depth(code));
        let first = table.reconstruct(code, &mut self.bytes[..depth]);
        self.read = 0;
        self.write = depth;
        first
    }

    fn hold(&mut self, word: &[u8]) {
        self.bytes[..word.len()].copy_from_slice(word);
        self.write = word.len();
        self.read = word.len();
    }

    fn remaining(&self) -> &[u8] {
        &self.bytes[self.read..self.write]
    }
}

/// A resumable decoder for one image's code stream.
pub(super) struct Decoder {
    min_size: u8,
    table: Table,
    pending: Pending,
    last: Option<Derivation>,
    next_code: u16,
    clear_code: u16,
    end_code: u16,
    ended: bool,
    bits: Bits,
}

impl Decoder {
    /// `min_size` is GIF's minimum code size, 1 through 11.
    pub(super) fn new(min_size: u8) -> Self {
        Self {
            min_size,
            table: Table::new(),
            pending: Pending::new(),
            last: None,
            clear_code: 1 << min_size,
            end_code: (1 << min_size) + 1,
            next_code: (1 << min_size) + 2,
            ended: false,
            bits: Bits::new(min_size),
        }
    }

    pub(super) const fn min_size(&self) -> u8 {
        self.min_size
    }

    pub(super) const fn has_ended(&self) -> bool {
        self.ended
    }

    /// Start a new code stream with the same minimum code size.
    pub(super) fn reset(&mut self) {
        self.table.init(self.min_size);
        self.next_code = (1 << self.min_size) + 2;
        self.pending.read = 0;
        self.pending.write = 0;
        self.last = None;
        self.ended = false;
        self.bits = Bits::new(self.min_size);
    }

    fn init_tables(&mut self) {
        self.bits.reset(self.min_size);
        self.next_code = (1 << self.min_size) + 2;
        self.table.init(self.min_size);
    }

    fn reset_tables(&mut self) {
        self.bits.reset(self.min_size);
        self.next_code = (1 << self.min_size) + 2;
        self.table.clear(self.min_size);
    }

    /// Decode from `input` into `out` until either runs out or a special code stops it.
    #[allow(clippy::too_many_lines)] // One pass of the decoding state machine; splitting it would scatter its shared borrows.
    pub(super) fn decode(&mut self, mut input: &[u8], mut out: &mut [u8]) -> Step {
        if self.ended {
            return Step {
                consumed_in: 0,
                consumed_out: 0,
                status: Ok(Status::Done),
            };
        }
        let input_len = input.len();
        let out_len = out.len();
        let mut link = None;
        let mut status = Ok(Status::Ok);

        match self.last.take() {
            None => match self.bits.next_symbol(&mut input) {
                Some(code) if code >= self.next_code => status = Err(InvalidCode),
                None => status = Ok(Status::NoProgress),
                Some(code) if code == self.clear_code => self.init_tables(),
                Some(code) if code == self.end_code => {
                    self.ended = true;
                    status = Ok(Status::Done);
                }
                Some(code) => {
                    // Without an explicit clear code, the first code starts the table.
                    if self.table.links.is_empty() {
                        self.init_tables();
                    }
                    let first = self.pending.fill(&self.table, code);
                    link = Some(Derivation { code, first });
                }
            },
            Some(held) => link = Some(held),
        }

        let mut awaiting_data = false;
        if link.is_some() {
            let remain = self.pending.remaining();
            if remain.len() > out.len() {
                if out.is_empty() {
                    status = Ok(Status::NoProgress);
                } else {
                    let n = out.len();
                    out.copy_from_slice(&remain[..n]);
                    self.pending.read += n;
                    out = &mut [];
                }
            } else if remain.is_empty() {
                status = Ok(Status::NoProgress);
                awaiting_data = true;
            } else {
                let n = remain.len();
                out[..n].copy_from_slice(remain);
                self.pending.read += n;
                out = &mut out[n..];
            }
        }

        // The word last written to `out`, needed if the next code repeats it.
        let mut last_decoded: Option<&[u8]> = None;

        if self.pending.remaining().is_empty() {
            let mut burst = [0_u16; BURST];
            let mut burst_len = [0_u16; BURST];
            let mut burst_first = [0_u8; BURST];
            let mut targets: [&mut [u8]; BURST] = Default::default();

            while let Some(mut derivation) = link.take() {
                self.bits.refill(&mut input);
                let count = self.bits.peek(&mut burst);
                if count == 0 {
                    if awaiting_data {
                        status = Ok(Status::NoProgress);
                    }
                    link = Some(derivation);
                    break;
                }

                // Codes decoded together must all be table entries, fit the output and
                // not reach the next code width.
                let mut burst_size = 0;
                let before_size_switch = self.bits.code_mask.saturating_sub(self.next_code);
                for &code in &burst[..count] {
                    if burst_size > 0 {
                        let len = usize::from(burst_len[burst_size - 1]);
                        let (into, tail) = core::mem::take(&mut out).split_at_mut(len);
                        targets[burst_size - 1] = into;
                        out = tail;
                    }
                    burst_size += 1;
                    if burst_size > usize::from(before_size_switch) {
                        break;
                    }
                    if code == self.clear_code || code == self.end_code || code >= self.next_code {
                        break;
                    }
                    let len = self.table.depth(code);
                    if out.len() < usize::from(len) {
                        break;
                    }
                    burst_len[burst_size - 1] = len;
                }

                // `burst_size` is at most BURST.
                self.bits.consume(u8::try_from(burst_size).unwrap_or(0));
                awaiting_data = false;

                let Some((&new_code, burst_codes)) = burst[..burst_size].split_last() else {
                    break;
                };
                let burst_targets = &mut targets[..burst_size - 1];
                if !self.table.is_full() {
                    // At most BURST - 1 codes.
                    self.next_code += u16::try_from(burst_targets.len()).unwrap_or(0);
                }
                for ((&code, target), first) in burst_codes
                    .iter()
                    .zip(burst_targets.iter_mut())
                    .zip(&mut burst_first)
                {
                    *first = self.table.reconstruct(code, target);
                }
                self.table
                    .derive_burst(&mut derivation, burst_codes, &burst_first);

                if new_code == self.clear_code {
                    self.reset_tables();
                    last_decoded = None;
                    break;
                }
                if new_code == self.end_code {
                    self.ended = true;
                    status = Ok(Status::Done);
                    last_decoded = None;
                    break;
                }
                if new_code > self.next_code {
                    status = Err(InvalidCode);
                    last_decoded = None;
                    break;
                }

                let repeats = new_code == self.next_code;
                let required = if repeats {
                    self.table.depth(derivation.code) + 1
                } else {
                    self.table.depth(new_code)
                };
                if repeats && let Some(last) = targets[..burst_size - 1].last_mut() {
                    last_decoded = Some(&*core::mem::take(last));
                }

                let first;
                let held = usize::from(required) > out.len();
                if held {
                    if repeats {
                        if let Some(last) = last_decoded.take() {
                            self.pending.hold(last);
                        }
                        first = self.pending.fill_repeat();
                    } else {
                        last_decoded = None;
                        first = self.pending.fill(&self.table, new_code);
                    }
                } else {
                    let (target, tail) =
                        core::mem::take(&mut out).split_at_mut(usize::from(required));
                    out = tail;
                    if repeats {
                        let source = match last_decoded.take() {
                            Some(last) => last,
                            None => &self.pending.bytes[..self.pending.write],
                        };
                        first = source.first().copied().unwrap_or(0);
                        target[..source.len()].copy_from_slice(source);
                        target[source.len()] = first;
                    } else {
                        first = self.table.reconstruct(new_code, target);
                    }
                    last_decoded = Some(target);
                }

                if !self.table.is_full() {
                    self.table.derive(derivation, first);
                    if self.next_code >= self.bits.code_mask && self.bits.code_size < MAX_CODE_SIZE
                    {
                        self.bits.bump_code_size();
                    }
                    self.next_code += 1;
                }
                link = Some(Derivation {
                    code: new_code,
                    first,
                });
                if held || out.is_empty() {
                    break;
                }
            }
        }

        if let Some(tail) = last_decoded {
            self.pending.hold(tail);
        }
        if input_len > input.len() && status == Ok(Status::NoProgress) {
            status = Ok(Status::Ok);
        }
        self.last = link;
        Step {
            consumed_in: input_len - input.len(),
            consumed_out: out_len - out.len(),
            status,
        }
    }
}

/// Compress `indices` (each below `1 << min_size`) into `out`: a clear code, the
/// codes, the end code, padded to a whole byte.
///
/// A full table (4096 entries) is cleared and restarted.
pub(super) fn encode(indices: &[u8], min_size: u8, out: &mut Vec<u8>) {
    let mut writer = CodeWriter {
        out,
        buffer: 0,
        bits: 0,
        code_size: min_size + 1,
    };
    let clear_code = 1_u16 << min_size;
    let end_code = clear_code + 1;
    let mut dictionary = Dictionary::new();
    // `next` is the code the next new entry gets, which is also the table length.
    let mut next = clear_code + 2;
    writer.put(clear_code);

    let mut bytes = indices.iter();
    let Some(&first) = bytes.next() else {
        writer.put(end_code);
        writer.finish();
        return;
    };
    let mut current = u16::from(first);
    for &byte in bytes {
        if let Some(code) = dictionary.find(current, byte) {
            current = code;
            continue;
        }
        dictionary.insert(current, byte, next);
        next += 1;
        writer.put(current);
        current = u16::from(byte);
        // Widen once the decoder's table needs the next width.
        if usize::from(next) > usize::from(writer.max_code()) + 1
            && writer.code_size < MAX_CODE_SIZE
        {
            writer.code_size += 1;
        }
        if usize::from(next) > MAX_ENTRIES {
            writer.put(clear_code);
            dictionary.clear();
            next = clear_code + 2;
            writer.code_size = min_size + 1;
        }
    }
    writer.put(current);
    // The decoder adds one more entry when it reads the last code.
    if next > writer.max_code() && writer.code_size < MAX_CODE_SIZE {
        writer.code_size += 1;
    }
    writer.put(end_code);
    writer.finish();
}

/// A GIF LZW encoder that remembers every string until its table fills
/// (4096 codes), then emits a clear code and starts again. Its dictionary is
/// indexed directly by (prefix code, byte), with entries tagged by generation
/// so clearing costs nothing; it is kept between frames.
pub(super) struct FullEncoder {
    children: Vec<u16>,
    tags: Vec<u16>,
    generation: u16,
}

impl Default for FullEncoder {
    fn default() -> Self {
        Self {
            children: vec![0; MAX_ENTRIES * 256],
            tags: vec![0; MAX_ENTRIES * 256],
            generation: 0,
        }
    }
}

impl FullEncoder {
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.tags.fill(0);
            self.generation = 1;
        }
    }

    /// Compress `indices` (each below `1 << min_size`, 2 to 8) into `out`: a
    /// clear code, the codes, the end code, padded to a whole byte.
    pub(super) fn encode(&mut self, indices: &[u8], min_size: u8, out: &mut Vec<u8>) {
        let mut writer = CodeWriter {
            out,
            buffer: 0,
            bits: 0,
            code_size: min_size + 1,
        };
        let clear_code = 1_u16 << min_size;
        let end_code = clear_code + 1;
        // `next` is the code the next new entry gets (the decoder is one behind).
        let mut next = clear_code + 2;
        self.clear();
        writer.put(clear_code);
        let mut bytes = indices.iter();
        let Some(&first) = bytes.next() else {
            writer.put(end_code);
            writer.finish();
            return;
        };
        let mut current = u16::from(first);
        for &byte in bytes {
            let slot = usize::from(current) * 256 + usize::from(byte);
            if self.tags[slot] == self.generation {
                current = self.children[slot];
                continue;
            }
            writer.put(current);
            if usize::from(next) < MAX_ENTRIES {
                self.tags[slot] = self.generation;
                self.children[slot] = next;
                next += 1;
                if usize::from(next) > usize::from(writer.max_code()) + 1
                    && writer.code_size < MAX_CODE_SIZE
                {
                    writer.code_size += 1;
                }
            } else {
                // The table is full: start again.
                writer.put(clear_code);
                self.clear();
                next = clear_code + 2;
                writer.code_size = min_size + 1;
            }
            current = u16::from(byte);
        }
        writer.put(current);
        // The decoder adds one more entry when it reads the last code.
        if usize::from(next) < MAX_ENTRIES {
            next += 1;
            if usize::from(next) > usize::from(writer.max_code()) + 1
                && writer.code_size < MAX_CODE_SIZE
            {
                writer.code_size += 1;
            }
        }
        writer.put(end_code);
        writer.finish();
    }
}

struct CodeWriter<'a> {
    out: &'a mut Vec<u8>,
    buffer: u64,
    bits: u8,
    code_size: u8,
}

impl CodeWriter<'_> {
    const fn max_code(&self) -> u16 {
        (1 << self.code_size) - 1
    }

    fn put(&mut self, code: u16) {
        self.buffer |= u64::from(code) << self.bits;
        self.bits += self.code_size;
        if self.bits >= 32 {
            self.out.extend_from_slice(&self.buffer.to_le_bytes()[..4]);
            self.buffer >>= 32;
            self.bits -= 32;
        }
    }

    fn finish(&mut self) {
        let bytes = usize::from(self.bits.div_ceil(8));
        self.out
            .extend_from_slice(&self.buffer.to_le_bytes()[..bytes]);
        self.buffer = 0;
        self.bits = 0;
    }
}

/// `(prefix code, byte) -> code`, open addressing over twice the table size.
/// Entries are tagged with a generation, so clearing is O(1).
///
/// A prefix's 17th extension gets its code but is not remembered (the next
/// occurrence of that string is a miss that defines it again); the widely
/// deployed encoder GIF files are compared against behaves this way, and the
/// output must match it byte for byte.
struct Dictionary {
    keys: Vec<u32>,
    codes: Vec<u16>,
    generations: Vec<u16>,
    generation: u16,
    /// Extensions defined per prefix code since the last clear.
    extensions: Vec<u8>,
}

/// Extensions of a prefix remembered before the one that is forgotten.
const REMEMBERED_BEFORE_GAP: u8 = 16;

const DICTIONARY_SLOTS: usize = MAX_ENTRIES * 2;

impl Dictionary {
    fn new() -> Self {
        Self {
            keys: vec![0; DICTIONARY_SLOTS],
            codes: vec![0; DICTIONARY_SLOTS],
            generations: vec![0; DICTIONARY_SLOTS],
            generation: 1,
            extensions: vec![0; MAX_ENTRIES + 1],
        }
    }

    fn clear(&mut self) {
        self.extensions.fill(0);
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generations.fill(0);
            self.generation = 1;
        }
    }

    const fn slot(key: u32) -> usize {
        // Fibonacci hashing onto the 13-bit slot index.
        (key.wrapping_mul(0x9e37_79b1) >> 19) as usize
    }

    fn find(&self, prefix: u16, byte: u8) -> Option<u16> {
        let key = (u32::from(prefix) << 8) | u32::from(byte);
        let mut slot = Self::slot(key);
        loop {
            if self.generations[slot] != self.generation {
                return None;
            }
            if self.keys[slot] == key {
                return Some(self.codes[slot]);
            }
            slot = (slot + 1) % DICTIONARY_SLOTS;
        }
    }

    fn insert(&mut self, prefix: u16, byte: u8, code: u16) {
        let extensions = &mut self.extensions[usize::from(prefix)];
        let forgotten = *extensions == REMEMBERED_BEFORE_GAP;
        *extensions = extensions.saturating_add(1);
        if forgotten {
            return;
        }
        let key = (u32::from(prefix) << 8) | u32::from(byte);
        let mut slot = Self::slot(key);
        while self.generations[slot] == self.generation {
            slot = (slot + 1) % DICTIONARY_SLOTS;
        }
        self.generations[slot] = self.generation;
        self.keys[slot] = key;
        self.codes[slot] = code;
    }
}
